//! What the cache holds for one dataset of one cluster, and what it knows about whether
//! the cluster can be reached at all.
//!
//! Unknown is not zero. An entry that has never been fetched says `never` and carries no
//! data rather than an empty list; one whose last fetch failed says `error` and keeps the
//! last body that was good, with the time *that* body was fetched — never the time of
//! the failure, which would pass an old answer off as a new one.

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::value::RawValue;
use serde_json::{json, Map, Value};
use std::sync::Arc;

/// A dataset's answers, held as the JSON text they serialise to rather than as a parsed
/// `serde_json::Value`.
///
/// Why: a parsed body costs several times its JSON size on the heap — measured against
/// production-shaped fixtures, 2.3× for the verbose snapshot listing, 3.3× for
/// `_cat/indices`, 4.7× for `_cat/shards` and 28× for the ILM settings map, where every
/// index is four one-key objects and each one-key `BTreeMap` is a ~640-byte node. A cache
/// budget compared against the JSON length while the heap held the parsed form was off by
/// that factor, and 0.3.21 crash-looped under a 1 GiB limit on it. As text, what the
/// budget counts is what memory holds, and that is the one definition of an entry's size
/// (`Entry::cost`).
///
/// Nothing is lost by it: the core never looks inside a body except for the repository
/// names (`fleet_known_repos`), which parse just that part. A reply serialises the text
/// as it is (see `fleet::reply`), the disk and Redis copies are the same text, and an
/// `Arc` makes the copies the poller takes for them free.
#[derive(Clone, Debug)]
pub struct Body(Arc<RawValue>);

impl Body {
    pub fn from_value(v: &Value) -> Body {
        // A Value always serialises; the fallback is unreachable but must not panic.
        let raw = serde_json::value::to_raw_value(v)
            .unwrap_or_else(|_| RawValue::from_string("null".into()).expect("null is JSON"));
        Body(Arc::from(raw))
    }

    /// The JSON text's length: what this body holds on the heap, give or take one
    /// allocation.
    pub fn len(&self) -> usize {
        self.0.get().len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn raw(&self) -> &RawValue {
        &self.0
    }

    /// The body parsed. Costs what the comment on `Body` says; for tests and for the few
    /// callers that need one field, which should prefer `field`.
    pub fn parse(&self) -> Value {
        serde_json::from_str(self.0.get()).unwrap_or(Value::Null)
    }

    /// One top-level field, parsed on its own: the rest of the body is skipped over as
    /// text, not built.
    pub fn field(&self, name: &str) -> Option<Value> {
        let m: std::collections::HashMap<&str, &RawValue> = serde_json::from_str(self.0.get()).ok()?;
        serde_json::from_str(m.get(name)?.get()).ok()
    }
}

impl Serialize for Body {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        self.0.serialize(s)
    }
}

impl<'de> Deserialize<'de> for Body {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Body, D::Error> {
        Box::<RawValue>::deserialize(d).map(|b| Body(Arc::from(b)))
    }
}

/// What an entry costs beyond its body: the struct, its key, the map slot, the error.
pub const ENTRY_OVERHEAD: usize = 512;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Status {
    Ok,
    Error,
    Never,
    /// Read back from the disk cache at start-up, not yet re-fetched by this process.
    Restored,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Entry {
    pub status: Status,
    /// When `data` was fetched (ms since the epoch). Not when the last attempt was.
    pub fetched_at: Option<u64>,
    /// When the last attempt finished, whatever its outcome.
    pub attempted_at: Option<u64>,
    pub next_due: Option<u64>,
    pub took_ms: Option<u64>,
    pub stale_after_ms: u64,
    pub seq: u64,
    /// `{kind, message, query, ...}` from the last failed attempt; null once one succeeds.
    pub error: Option<Value>,
    /// `{key: answer}` — the raw Elasticsearch body of each request under `json`, with
    /// its own `ok`/`status`, because one request can fail while the others answer (an
    /// SLM call on a basic licence) and the page shows that per figure.
    pub data: Option<Body>,
    /// Consecutive failed attempts, for the back-off.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub failures: u32,
    /// Last time somebody read this entry, for the LRU.
    #[serde(skip)]
    pub last_read: u64,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

impl Entry {
    pub fn never(stale_after_ms: u64, next_due: Option<u64>) -> Entry {
        Entry {
            status: Status::Never, fetched_at: None, attempted_at: None, next_due, took_ms: None,
            stale_after_ms, seq: 0, error: None, data: None, failures: 0, last_read: 0,
        }
    }

    /// What this entry costs the cache, in bytes: the one definition the budget, the
    /// eviction and the start-up restore all count with.
    pub fn cost(&self) -> usize {
        ENTRY_OVERHEAD + self.data.as_ref().map_or(0, Body::len)
    }
}

/// What one fetch produced.
pub enum Outcome {
    /// Every request got an HTTP answer — some may be errors, and are recorded as such.
    Answered(Map<String, Value>),
    /// A request never reached Elasticsearch: the error, as `{kind, message, query, ...}`.
    Failed(Value),
}

/// The fields of an ES passthrough answer worth keeping. The URL is dropped: it is the
/// cluster's address, which the page already has and a guest does not need.
pub fn answer(mut v: Value) -> Value {
    // The trust details (`cert`, `pinned`, `hostKey`, `tunnel`) stay: they are what the
    // page's "Trust this certificate" and host-key buttons act on.
    let keep = ["ok", "status", "statusText", "kind", "message", "json", "tookMs", "help", "detail",
                "tunnelKind", "hostKey", "tunnel", "cert", "pinned"];
    if let Some(m) = v.as_object_mut() {
        if m.get("json").is_some_and(Value::is_null) {
            if let Some(Value::String(t)) = m.get("text") {
                // A non-JSON body is kept only as far as it explains itself.
                let short: String = t.chars().take(2000).collect();
                m.insert("text".into(), Value::String(short));
            }
        } else {
            m.remove("text");
        }
        m.retain(|k, _| keep.contains(&k.as_str()) || k == "text" || k == "source");
        if !m.contains_key("status") {
            m.insert("status".into(), json!(0));
        }
    }
    v
}

/// Was there an HTTP answer? An error answer is kept under its request, as it came.
pub fn answered(a: &Value) -> bool {
    a.get("status").and_then(Value::as_u64).unwrap_or(0) != 0
}

/// Did this answer come back from Elasticsearch at all? A 401 or a 500 did; a refused
/// connection, a timeout or a tunnel that is down did not, and neither did a 502, 503 or 504
/// that is not Elasticsearch's own (`{"error": …}`): that is the proxy in front of it speaking.
pub fn reached(a: &Value) -> bool {
    match a.get("status").and_then(Value::as_u64).unwrap_or(0) {
        502..=504 => a.pointer("/json/error").is_some_and(|e| !e.is_null()),
        _ => answered(a),
    }
}

/// The error to show for an attempt, from the answer that failed.
pub fn error_of(key: &str, a: &Value) -> Value {
    let mut e = json!({
        "kind": a.get("kind").and_then(Value::as_str).unwrap_or("unknown"),
        "message": a.get("message").and_then(Value::as_str).unwrap_or(""),
        "query": key,
    });
    // Everything the direct passthrough says about a failure, in its shape, so a page acts
    // on a cached error exactly as on a live one.
    for k in ["help", "detail", "status", "tunnelKind", "tunnel", "hostKey", "cert", "pinned"] {
        if let Some(v) = a.get(k) {
            e[k] = v.clone();
        }
    }
    e
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ReachState {
    Reachable,
    Unreachable,
    Unknown,
}

/// Whether a cluster answers, decided by the health dataset alone: the only one sent to
/// every cluster whatever its state, so the only one whose failure means the cluster
/// rather than an endpoint.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Reach {
    pub state: ReachState,
    pub since: Option<u64>,
    pub last_error: Option<Value>,
    pub next_probe_at: Option<u64>,
    pub failures: u32,
    pub seq: u64,
    /// When the health check last failed (epoch ms); `None` once it answers.
    #[serde(default)]
    pub last_failed_at: Option<u64>,
}

impl Default for Reach {
    fn default() -> Self {
        Reach { state: ReachState::Unknown, since: None, last_error: None, next_probe_at: None, failures: 0, seq: 0, last_failed_at: None }
    }
}

/// Health-check failures in a row before a timer treats a cluster as down (docs/JOBS.md
/// "Unreachable clusters"): one lost answer is not enough.
pub const CONFIRMED_FAILURES: u32 = 2;
/// How fresh the last of them must be: an older one says nothing about now — the cluster is tried.
pub const CONFIRMED_FRESH_MS: u64 = 10 * 60_000;

impl Reach {
    /// Since when the cluster has been down (epoch ms), only when that is confirmed at `now`:
    /// unreachable, `CONFIRMED_FAILURES` failures in a row, the last within `CONFIRMED_FRESH_MS`.
    /// Otherwise `None` — the timers try it (owner's decision 2026-12-04). The one rule the volume,
    /// hosts and log delay timers, the worker's `busy.json` and JOBS_LIST all read.
    pub fn confirmed_down(&self, now: u64) -> Option<u64> {
        let fresh = self.last_failed_at.is_some_and(|t| now.saturating_sub(t) <= CONFIRMED_FRESH_MS);
        (self.state == ReachState::Unreachable && self.failures >= CONFIRMED_FAILURES && fresh).then(|| self.since.unwrap_or(now))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Down only when confirmed (review finding, owner's decision 2026-12-04): two failures in a
    /// row, the last within ten minutes.
    #[test]
    fn a_cluster_is_down_only_when_two_fresh_failures_say_so() {
        let now = 100 * 60_000;
        let down = |failures, last: Option<u64>| Reach { state: ReachState::Unreachable, since: Some(7), failures, last_failed_at: last, ..Reach::default() };
        assert_eq!(down(2, Some(now - 60_000)).confirmed_down(now), Some(7));
        assert_eq!(down(1, Some(now - 60_000)).confirmed_down(now), None, "one failure: tried");
        assert_eq!(down(3, Some(now - 11 * 60_000)).confirmed_down(now), None, "a stale probe: tried");
        assert_eq!(down(3, None).confirmed_down(now), None, "from a file without the field: tried");
        assert_eq!(down(2, Some(now - CONFIRMED_FRESH_MS)).confirmed_down(now), Some(7), "ten minutes is still fresh");
        let up = Reach { state: ReachState::Reachable, failures: 0, ..Reach::default() };
        assert_eq!(up.confirmed_down(now), None);
    }

    #[test]
    fn a_proxy_error_is_not_the_cluster_answering() {
        for status in [502, 503, 504] {
            assert!(!reached(&answer(json!({ "ok": false, "status": status, "kind": "http_error", "text": "<html>Bad Gateway</html>" }))), "{status}");
            assert!(!reached(&answer(json!({ "ok": false, "status": status, "json": { "message": "no upstream" } }))), "a gateway's own JSON");
        }
        let own = json!({ "ok": false, "status": 503, "json": { "error": { "type": "cluster_block_exception" }, "status": 503 } });
        assert!(reached(&answer(own)), "Elasticsearch said it");
        assert!(reached(&json!({ "status": 401 })) && reached(&json!({ "status": 500 })) && !reached(&json!({ "status": 0 })));
    }
}
