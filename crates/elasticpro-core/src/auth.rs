//! Accounts, roles and sessions — for the installed builds only.
//!
//! The portable edition is deliberately untouched by all of this. Someone running the
//! portable build has the executable, the config file and the data folder in their hand
//! already; a login screen in front of files they can read with Notepad would be theatre,
//! and it would break the one property that makes the portable build worth having — copy
//! it to a machine, run it, no setup. `Edition::Portable` short-circuits every check here
//! to "allowed", and no accounts file is ever created.
//!
//! Where accounts do exist, three roles, and the difference between them is what they can
//! reach rather than how much they are trusted to be careful:
//!
//! * **admin** — everything, and the only role that can write to Elasticsearch at all.
//! * **user** — read-only across every page. Sees index names, snapshots, the volume
//!   report; cannot unlock writes, read the config, or touch a credential.
//! * **guest** — the dashboard and nothing else. No index names, because index names in
//!   this product routinely carry customer and project names, and a guest account is the
//!   one you hand to somebody outside the team.
//!
//! A password is stored as PBKDF2-HMAC-SHA512 over a random per-account salt, at the same
//! 600 000 rounds `crypto.rs` uses to seal config secrets. Unlike a cluster credential, a
//! login password never has to be replayed to anything, so hashing it is enough and
//! nothing here can be decrypted back.

use rand::RngCore;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256, Sha512};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use parking_lot::{Mutex, RwLock};

/// Matches `crypto.rs`. Login is not a hot path; the cost is the point.
pub const ROUNDS: u32 = 600_000;


pub(crate) fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0)
}

/// Compare without letting the time taken reveal how much of the hash matched.
pub(crate) fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

pub(crate) fn random_hex(bytes: usize) -> String {
    let mut buf = vec![0u8; bytes];
    rand::thread_rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

/* ---------------------------------- edition ---------------------------------- */

/// Which build this is, which decides whether accounts exist at all.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Edition {
    /// Everything beside the exe, no install, no accounts. Unchanged by this module.
    Portable,
    /// Installed per-user or per-machine. Accounts apply.
    Installed,
    /// `elasticpro-bridge` serving many people over HTTP. Accounts and API tokens apply.
    Hosted,
}

impl Edition {
    /// Portable is the only edition with no accounts. Keeping this one predicate means
    /// the answer cannot drift between the places that ask.
    pub fn uses_accounts(self) -> bool {
        !matches!(self, Edition::Portable)
    }
    /// API tokens need something listening. The desktop app is Tauri IPC and has no
    /// socket to offer, so tokens exist only where a bridge is actually serving.
    pub fn uses_api_tokens(self) -> bool {
        matches!(self, Edition::Hosted)
    }
    /// Whether this build may run work on a timer. Only the hosted bridge is a daemon;
    /// the desktop editions exist while somebody has the app open, so a schedule there
    /// would be a promise kept only by accident. Separate from `uses_api_tokens` even
    /// though both are currently Hosted-only: one is about a socket, this is about
    /// still being alive at three in the morning.
    pub fn schedules(self) -> bool {
        matches!(self, Edition::Hosted)
    }
}

/* ----------------------------------- roles ----------------------------------- */

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    Guest,
    User,
    /// Reads everything and may write to a cluster, behind the same write unlock an admin
    /// uses — but never touches accounts, secrets or the config. What a Zabbix Admin
    /// becomes here: somebody who runs the clusters without administering this app.
    Operator,
    Admin,
}

impl Role {
    pub fn as_str(self) -> &'static str {
        match self {
            Role::Guest => "guest",
            Role::User => "user",
            Role::Operator => "operator",
            Role::Admin => "admin",
        }
    }
    pub fn parse(s: &str) -> Option<Role> {
        match s.trim().to_ascii_lowercase().as_str() {
            "admin" => Some(Role::Admin),
            // "viewer" and "operator" are the names an early plan (a PostgreSQL schema that
            // was never wired up) used. Accepted on the way in so an early row still resolves.
            "user" | "viewer" => Some(Role::User),
            "guest" => Some(Role::Guest),
            // It meant admin while it was only a name in a plan; it is its own role now.
            "operator" => Some(Role::Operator),
            _ => None,
        }
    }
    /// Operators and admins may write to a cluster. Stated once, here, so no call site
    /// invents it. Writing still needs the guard unlocked and a person acting — this is
    /// only whether the role may ask.
    /// Only an admin writes to a cluster. An operator (a Zabbix Admin) administers alerts
    /// and silences but sends nothing but reads to Elasticsearch: GET, HEAD and the
    /// search-family POSTs (`guard::is_read`).
    pub fn may_write(self) -> bool {
        matches!(self, Role::Admin)
    }
}

/// Whether an account limited to `scope` may see a cluster tagged with `cluster_groups`.
///
/// `None` is an unscoped account — every local account, and every Zabbix Admin and Super
/// admin — and sees everything. `Some` is a list of Zabbix user groups: the cluster is
/// visible when it names at least one of them. A scoped account in no mapped group sees
/// nothing, which is the point: the default for someone Zabbix has not placed is no
/// clusters, not all of them.
///
/// The one definition. The request gate, the cluster list and every per-cluster fact the
/// core hands back all ask this, so what a person can see and what they can query cannot
/// drift apart.
pub fn scope_allows(scope: Option<&[String]>, cluster_groups: &[String]) -> bool {
    match scope {
        None => true,
        Some(mine) => cluster_groups
            .iter()
            .any(|g| mine.iter().any(|m| m.trim().eq_ignore_ascii_case(g.trim()) && !m.trim().is_empty())),
    }
}

/* ------------------------------- what a role may do ------------------------------ */

/// The ES paths a guest may read: cluster and node health, never an index or snapshot name.
///
/// What a guest CAN read through these, and is meant to: the cluster's name and uuid and its
/// Elasticsearch version (`/`), node names, ids, IPs, roles and versions (`_cat/nodes`,
/// `_cat/allocation`, `_cat/master`, and the node objects of `_nodes/stats`, which carry each
/// node's transport address, host and attributes), the plugin list and JVM / OS versions in
/// `/_cluster/stats`, and the figures. What is refused: index and snapshot names, per-index
/// and per-shard output, node settings, process info and hot threads.
///
/// An allowlist rather than a blocklist: a new Elasticsearch endpoint, or one nobody
/// thought of, must default to refused. Matched exactly — no sub-path of these is a guest's
/// (`/_cluster/health/<index>` names the index it asks about) — except `_nodes`, below.
const GUEST_READS: &[&str] = &[
    "/",
    "/_cluster/health",
    "/_cluster/stats",
    "/_cat/health",
    "/_cat/nodes",
    "/_cat/allocation",
    "/_cat/master",
];

/// `/_nodes/stats/<metrics>[/<index metrics>]`, metrics required: per-node figures, summed
/// over the node's indices at the default level (no index is named). The metrics a page asks
/// for, and no more — a bare `/_nodes/stats` answers every metric (transport, http with client
/// addresses, discovery, ingest, script, process …) — and not `/_nodes` itself (node settings,
/// process, plugins, http) nor `hot_threads`. Each node object still carries its name, host,
/// transport address and attributes: a guest sees node addresses, as `_cat/nodes` gives them.
const GUEST_NODE_STATS: &[&str] = &["indices", "thread_pool", "breaker", "jvm", "fs", "os"];
/// The index metrics under `/_nodes/stats/indices/…`, still per node.
const GUEST_NODE_INDEX_METRICS: &[&str] = &[
    "docs", "store", "indexing", "get", "search", "merge", "refresh", "flush",
    "fielddata", "query_cache", "request_cache", "segments",
];
/// `/_nodes/_all/<metrics>`: the node info the Nodes page reads (processor count, pool sizes).
const GUEST_NODE_INFO: &[&str] = &["os", "thread_pool"];

/// The query parameters a guest may send: output format and trimming only. Nothing that
/// turns on per-index or per-shard output (`level=indices|shards`, `fields`, `groups`, …)
/// or waits on the cluster; `level` only as `cluster`; `h` only on a `_cat` list, with that
/// list's own columns (`guest_columns`).
const GUEST_PARAMS: &[&str] = &[
    "format", "h", "v", "s", "bytes", "time", "filter_path", "human", "pretty", "local",
    "master_timeout", "timeout", "level",
];

/// The `_cat/nodes` columns a guest may ask for by `h=`: what the Nodes dataset itself asks
/// (fleet/catalogue.rs `NODE_COLS`, and ui/js/core/es.js `nodes()`: `id`, `ip`, `version` and
/// `jdk` among them, an existing design) and plain figures. Never `*`, `port`, `http_address`,
/// `pid`, `build` or any other address or process column.
const GUEST_CAT_NODES_COLS: &[&str] = &[
    "id", "name", "ip", "version", "jdk", "node.role", "master",
    "heap.percent", "heap.current", "heap.max", "ram.percent", "ram.current", "ram.max", "cpu",
    "load_1m", "load_5m", "load_15m", "disk.used", "disk.avail", "disk.total", "disk.used_percent", "uptime",
];
/// `_cat/allocation` by `h=`: the figures and the node's name.
const GUEST_CAT_ALLOCATION_COLS: &[&str] = &[
    "shards", "disk.indices", "disk.used", "disk.avail", "disk.total", "disk.percent", "node", "node.role",
];
/// `_cat/master` by `h=`: the master's id and name.
const GUEST_CAT_MASTER_COLS: &[&str] = &["id", "node"];
/// `_cat/health` by `h=`: the cluster's figures.
const GUEST_CAT_HEALTH_COLS: &[&str] = &[
    "epoch", "timestamp", "cluster", "status", "node.total", "node.data", "shards", "pri", "relo",
    "init", "unassign", "pending_tasks", "max_task_wait_time", "active_shards_percent",
];

/// The columns `h=` may name on this path; `None` where `h` is not a guest's at all.
fn guest_columns(bare: &str) -> Option<&'static [&'static str]> {
    match bare {
        "/_cat/nodes" => Some(GUEST_CAT_NODES_COLS),
        "/_cat/allocation" => Some(GUEST_CAT_ALLOCATION_COLS),
        "/_cat/master" => Some(GUEST_CAT_MASTER_COLS),
        "/_cat/health" => Some(GUEST_CAT_HEALTH_COLS),
        _ => None,
    }
}

/// The guest rule before 0.3.105: an allowlist entry exactly or as a path prefix, any query.
/// Kept only for the test that shows what it let through (index names under
/// `/_cluster/health/<index>`, `?level=indices`, the whole of `/_nodes`).
#[cfg(test)]
fn path_allowed(path: &str, allow: &[&str]) -> bool {
    let bare = path.split('?').next().unwrap_or("/").trim_end_matches('/');
    let bare = if bare.is_empty() { "/" } else { bare };
    // A proxy that resolves `..` could walk out of an allowed prefix. Nothing legitimate
    // needs it, so it is refused rather than normalised.
    if bare.contains("..") {
        return false;
    }
    allow.iter().any(|a| {
        let a = a.trim_end_matches('/');
        if a.is_empty() {
            return bare == "/";
        }
        bare == a || bare.starts_with(&format!("{a}/"))
    })
}

/// `%XX` decoded (and `+` as a space, as a query is read); `None` for a broken escape —
/// exactly two hex digits (`from_str_radix` alone would take `%+f`).
fn percent_decode(s: &str) -> Option<String> {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'%' => {
                let hex = s.get(i + 1..i + 3)?;
                if !hex.bytes().all(|c| c.is_ascii_hexdigit()) {
                    return None;
                }
                out.push(u8::from_str_radix(hex, 16).ok()?);
                i += 3;
            }
            b'+' => { out.push(b' '); i += 1; }
            c => { out.push(c); i += 1; }
        }
    }
    String::from_utf8(out).ok()
}

/// Every item of a comma list is one of `allowed` (and there is at least one).
fn all_in(list: &str, allowed: &[&str]) -> bool {
    !list.is_empty() && list.split(',').all(|m| allowed.contains(&m))
}

/// Whether a guest may send this ES read. Decided on what Elasticsearch will be asked: the
/// path is refused outright if it holds anything but plain name characters — no `%`
/// escape (a `%2F` or `%2e%2e` would read differently to the proxy's URL parser or to
/// Elasticsearch than to this check), no `..`, no empty segment (`//`) — and only then
/// matched, exactly, against the list. The query may hold no `;` or `#`, raw or escaped
/// (Elasticsearch 7 reads `;` as a separator too, so `pretty=true;level=indices` would carry a
/// second parameter past a split on `&`). Every parameter is decoded and must be one of
/// `GUEST_PARAMS`, its value only `[A-Za-z0-9_.,*:-]`, `level` only `cluster`, `h` only the
/// columns of that `_cat` list.
pub fn guest_may_read(path: &str) -> bool {
    let (raw, query) = match path.split_once('?') {
        Some((p, q)) => (p, Some(q)),
        None => (path, None),
    };
    if !raw.starts_with('/') || raw.contains("..")
        || !raw.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'/' | b'_' | b'-' | b',' | b'.'))
    {
        return false;
    }
    let bare = if raw == "/" { "/" } else { raw.strip_suffix('/').unwrap_or(raw) };
    if bare != "/" && bare[1..].split('/').any(str::is_empty) {
        return false;
    }
    let segs: Vec<&str> = bare.split('/').skip(1).collect();
    let path_ok = GUEST_READS.contains(&bare)
        || match segs.as_slice() {
            ["_nodes", "stats", m] => all_in(m, GUEST_NODE_STATS),
            // `/_nodes/stats/breaker,indices/fielddata`: the index metrics need `indices` among the metrics.
            ["_nodes", "stats", m, im] => all_in(m, GUEST_NODE_STATS) && m.split(',').any(|x| x == "indices")
                && all_in(im, GUEST_NODE_INDEX_METRICS),
            ["_nodes", "_all", m] => all_in(m, GUEST_NODE_INFO),
            _ => false,
        };
    if !path_ok {
        return false;
    }
    let query = query.unwrap_or("");
    if query.contains([';', '#']) {
        return false;
    }
    let value_ok = |v: &str| v.bytes().all(|c| c.is_ascii_alphanumeric() || matches!(c, b'_' | b'.' | b',' | b'*' | b':' | b'-'));
    query.split('&').filter(|kv| !kv.is_empty()).all(|kv| {
        let (k, v) = kv.split_once('=').unwrap_or((kv, ""));
        let (Some(k), Some(v)) = (percent_decode(k), percent_decode(v)) else { return false };
        if !GUEST_PARAMS.contains(&k.as_str()) || !value_ok(&v) {
            return false;
        }
        match k.as_str() {
            "level" => v == "cluster",
            "h" => guest_columns(bare).is_some_and(|cols| all_in(&v, cols)),
            _ => true,
        }
    })
}

/// What a display-link caller (`play_only`) may send: the reads the Play page is made of,
/// and nothing else. An allowlist, like `GUEST_READS`: a message added later is refused to a
/// TV until somebody decides it belongs here.
///
/// Besides docs/PLAY.md's list: WHOAMI and LOGOUT (the page asks who it is, and may leave),
/// the shell's startup no-ops (BADGE, OPEN_APP, ENABLE_NET_ERRORS), and ZABBIX_CLUSTERS — the
/// credential-free list of the clusters that are Zabbix hosts, without which a wall could
/// not name them; and CLUSTER_META_GET, each cluster's type and ULM, without which the wall
/// would raise "no snapshot" for a ULM cluster that takes none (docs/PLAY.md, Fleet and
/// Backups); LOGDELAY_BOARD, the late devices as counts per cluster (no device is named); and
/// REPO_SIZE_GET, a cluster's repository size as the core kept it — the figure only
/// (`sizeOnly`, checked in `repo_size_msg`), never the snapshots or a Measure.
pub const PLAY_READS: &[&str] = &[
    "FLEET_STATE", "CLUSTER_DATASET", "EVENTS_TICKET", "REFRESH",
    "VOLUME_DAILY", "VOLUME_MONTHLY", "VOLUME_MONTHLY_ALL", "LOGDELAY_BOARD", "REPO_SIZE_GET",
    "SILENCE_LIST", "ACK_LIST", "PLAY_STATE", "PLAY_ZOOM_SET", "PLAY_SHARE_GET", "PLAY_SHARE_PUT",
    "PING", "CONFIG_VIEW", "ES", "ZABBIX_CLUSTERS", "CLUSTER_META_GET",
    "WHOAMI", "LOGOUT", "BADGE", "OPEN_APP", "ENABLE_NET_ERRORS",
];

/// The refusal a display link gets for anything outside `PLAY_READS`.
pub const PLAY_REFUSED: &str = "a display link only shows Play";

/// Whether a display-link caller may send this message.
///
/// `ES` only as the log-delay measurement sends it: a `_search` or a `_field_caps`, read
/// (GET, or a POST search), with no scroll context left open on the cluster. Of the shared
/// cache, only `delay` measurements may be offered by a TV (the only kind there is).
pub fn play_may(msg_type: &str, method: &str, path: &str, kind: Option<&str>) -> Result<(), String> {
    if !PLAY_READS.contains(&msg_type) {
        return Err(PLAY_REFUSED.into());
    }
    match msg_type {
        "ES" => {
            let m = method.trim().to_ascii_uppercase();
            let (bare, query) = path.split_once('?').unwrap_or((path, ""));
            let last = bare.trim_end_matches('/').rsplit('/').next().unwrap_or("");
            let read = m.is_empty() || crate::guard::is_read(&m, path);
            let scroll = query.split('&').any(|kv| kv.split('=').next().is_some_and(|k| k.eq_ignore_ascii_case("scroll")));
            let shaped = matches!(last, "_search" | "_field_caps") && !bare.contains("..") && !scroll;
            if read && shaped && matches!(m.as_str(), "" | "GET" | "POST") {
                Ok(())
            } else {
                let shown = if m.is_empty() { "GET" } else { m.as_str() };
                Err(format!("{PLAY_REFUSED}: it may send only the log-delay searches (_search, _field_caps), not {shown} {bare}"))
            }
        }
        "PLAY_SHARE_PUT" if kind != Some("delay") => Err(format!("{PLAY_REFUSED}: it may share only delay measurements")),
        _ => Ok(()),
    }
}

/// The device-delay fields shipped in `ui/js/core/config.js` DEFAULTS (`delayFields`); a cluster
/// whose config names none uses these (tools/unit holds the two equal).
pub const DELAY_DEVICE_DEFAULT: &str = "src_hostname";
pub const DELAY_EVENT_TIME_DEFAULT: &[&str] = &["ingested_time", "event_created", "event.created"];
pub const DELAY_METADATA_DEFAULT: &[&str] = &["parser_tag", "fwdtag", "src_ip", "tag1", "ClientID", "branch", "log_type"];
/// The arrival timestamp when neither the cluster nor config.txt (`UI_TIME_FIELD`) names one.
pub const DELAY_ARRIVAL_DEFAULT: &str = "@timestamp";
/// The widest window the measurement asks about, in hours (`measureDelay(…, 24)`).
pub const DELAY_MAX_HOURS: u64 = 24;

/// A cluster's `delayFields` as its config gives them (what `PRIME` carries).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", default)]
pub struct DelayFields {
    pub device: Option<String>,
    #[serde(alias = "event_time")]
    pub event_time: Vec<String>,
    pub metadata: Vec<String>,
}

/// The name a terms aggregation runs against: `log-delay.js` `aggregatableName`, the same rule
/// (`.keyword` appended unless already there, IP-like, or `ClientID`).
pub fn aggregatable_name(field: &str) -> String {
    let f = field.trim();
    let ip_like = f.split(['.', '_']).any(|t| matches!(t.to_ascii_lowercase().as_str(), "ip" | "addr" | "address"));
    if f.is_empty() || f.ends_with(".keyword") || f == "ClientID" || ip_like {
        f.to_string()
    } else {
        format!("{f}.keyword")
    }
}

/// Everything a display link's log-delay request may name for one cluster: its index pattern,
/// the field devices are grouped by (as aggregated), the arrival timestamp, and the fields the
/// newest document may bring back — the cluster's own delay configuration, nothing else.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelayShape {
    pub pattern: Option<String>,
    pub device: String,
    pub arrivals: Vec<String>,
    pub source: Vec<String>,
}

/// The clusters file's `defaults:` as far as the log delay goes: what a cluster that names none
/// of its own takes — a Zabbix host's always, since Zabbix gives it no delay fields.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct DelayDefaults {
    pub pattern: Option<String>,
    pub time_field: Option<String>,
    pub fields: Option<DelayFields>,
}

impl DelayDefaults {
    /// From the parsed clusters file (`defaults.logIndexPattern`, `.timeField`, `.delayFields`).
    pub fn from_config(raw: &serde_json::Value) -> DelayDefaults {
        let d = &raw["defaults"];
        let text = |k: &str| d.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|v| !v.is_empty()).map(String::from);
        DelayDefaults {
            pattern: text("logIndexPattern"),
            time_field: text("timeField"),
            fields: d.get("delayFields").or_else(|| d.get("delay_fields")).filter(|v| v.is_object())
                .and_then(|v| serde_json::from_value(v.clone()).ok()),
        }
    }
}

impl DelayShape {
    /// The cluster's own settings over the shipped defaults (no clusters file, no config.txt).
    pub fn of(pattern: Option<String>, time_field: Option<&str>, managed_time: Option<&str>, fields: Option<&DelayFields>) -> DelayShape {
        DelayShape::resolve(pattern, time_field, fields, &DelayDefaults::default(), managed_time, None)
    }

    /// What the UI measures this cluster with, resolved the way it resolves it — config.js
    /// `normalize` (the cluster's own, else `defaults` = shipped, the clusters file's, then
    /// config.txt's over both) and log-delay.js `resolveFields` (`src_hostname`, the
    /// event-time list, `@timestamp` when nothing names one). One definition, so the gate and
    /// the measurer cannot disagree, for a config cluster and a Zabbix host alike.
    pub fn resolve(own_pattern: Option<String>, own_time: Option<&str>, own_fields: Option<&DelayFields>,
                   file: &DelayDefaults, managed_time: Option<&str>, managed_pattern: Option<&str>) -> DelayShape {
        let pick = |xs: [Option<&str>; 3], last: &str| -> String {
            xs.into_iter().flatten().map(str::trim).find(|x| !x.is_empty()).unwrap_or(last).to_string()
        };
        let pattern = Some(pick([own_pattern.as_deref(), managed_pattern, file.pattern.as_deref()], "logstash-*"));
        let arrival = pick([own_time, managed_time, file.time_field.as_deref()], DELAY_ARRIVAL_DEFAULT);
        let shipped = |l: &[&str]| l.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        let base = file.fields.clone().unwrap_or(DelayFields {
            device: Some(DELAY_DEVICE_DEFAULT.into()),
            event_time: shipped(DELAY_EVENT_TIME_DEFAULT),
            metadata: shipped(DELAY_METADATA_DEFAULT),
        });
        let own = own_fields.cloned().unwrap_or_default();
        let clean = |v: &Vec<String>| v.iter().map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect::<Vec<_>>();
        let device = [own.device.as_deref(), base.device.as_deref()].into_iter().flatten().map(str::trim)
            .find(|x| !x.is_empty()).unwrap_or(DELAY_DEVICE_DEFAULT).to_string();
        let mut event = clean(&own.event_time);
        if event.is_empty() {
            event = clean(&base.event_time);
        }
        let mut metadata = clean(&own.metadata);
        if metadata.is_empty() {
            metadata = clean(&base.metadata);
        }
        let mut source = vec![arrival.clone()];
        source.extend(event);
        // resolveFields falls back to these when a cluster's list is empty: always allowed.
        source.extend(shipped(DELAY_EVENT_TIME_DEFAULT));
        source.extend(metadata.into_iter().map(|m| m.trim_end_matches(".keyword").to_string()));
        source.sort();
        source.dedup();
        DelayShape { pattern, device: aggregatable_name(&device), arrivals: vec![arrival], source }
    }
}

/// The one Elasticsearch request a display link may send, in full: the log-delay
/// measurement (`ui/js/core/log-delay.js` `preflight` and `measureDelay`), and nothing that
/// merely ends in `_search`. `play_may` has already allowed the endpoint; this decides the
/// rest from the request itself:
///
/// * the target is the cluster's own `logIndexPattern` (`pattern`, from the primed spec).
///   A cluster with none (a Zabbix host) takes one plain pattern: no comma, not `*` or
///   `_all`, nothing starting with `.`;
/// * the query string holds only what those two calls send (`ignore_unavailable`,
///   `allow_no_indices`, and `fields` for `_field_caps`), so no `expand_wildcards`;
/// * `_field_caps` is a GET with no body; `_search` carries exactly the body
///   `buildSearchBody` builds: `size: 0`, one time range, a terms aggregation of at most
///   500 devices with one newest document each — and, for the late list's re-check
///   (ui/js/play/measure.js), that body with one more filter after the range naming only
///   those devices: `{"terms": {<the aggregation's own field>: [1–500 plain names]}}`;
/// * every field it names is the cluster's own delay configuration (`DelayShape`): the device
///   field, the arrival timestamp, the event-time and metadata fields; and the window is at
///   most the last 24 hours (`now-<N>h` to `now`).
pub fn play_es_shape(shape: &DelayShape, method: &str, path: &str, body: Option<&str>) -> Result<(), String> {
    let pattern = shape.pattern.as_deref();
    let refuse = |why: &str| Err(format!("{PLAY_REFUSED}: only the log-delay measurement may be sent ({why})"));
    let (bare, query) = path.split_once('?').unwrap_or((path, ""));
    let parts: Vec<&str> = bare.split('/').collect();
    let [lead, target, endpoint] = parts.as_slice() else { return refuse("one index pattern, then _search or _field_caps") };
    if !lead.is_empty() {
        return refuse("one index pattern, then _search or _field_caps");
    }
    let Some(target) = crate::guard::percent_decode(target) else { return refuse("the index pattern is not readable") };
    // Exactly the pattern the measurement uses, never a looser one: the caller passes the
    // cluster's own logIndexPattern, or the managed default for a cluster with none.
    let target_ok = pattern.map(str::trim).filter(|p| !p.is_empty()).is_some_and(|p| target == p);
    if !target_ok {
        return refuse("the cluster's log index pattern only");
    }
    let allowed: &[&str] = match *endpoint {
        "_field_caps" => &["ignore_unavailable", "allow_no_indices", "fields"],
        "_search" => &["ignore_unavailable", "allow_no_indices"],
        _ => return refuse("_search or _field_caps"),
    };
    for kv in query.split('&').filter(|kv| !kv.is_empty()) {
        let k = kv.split('=').next().unwrap_or("");
        if !allowed.contains(&k) {
            return refuse("no other query parameters");
        }
    }
    let m = method.trim().to_ascii_uppercase();
    let body = body.map(str::trim).filter(|b| !b.is_empty());
    if *endpoint == "_field_caps" {
        return if matches!(m.as_str(), "" | "GET") && body.is_none() { Ok(()) } else { refuse("_field_caps is a GET without a body") };
    }
    if !matches!(m.as_str(), "POST" | "GET") {
        return refuse("a search is a POST");
    }
    let Some(v) = body.and_then(|b| serde_json::from_str::<serde_json::Value>(b).ok()) else { return refuse("the measurement's body") };
    if delay_search_body(&v, shape) { Ok(()) } else { refuse("the measurement's body: size 0, the last 24 h, the cluster's own delay fields") }
}

/// `now-<N>h` with 1 ≤ N ≤ `DELAY_MAX_HOURS`: the measurement's window, never a wider one.
fn within_a_day(gte: &str) -> bool {
    gte.strip_prefix("now-").and_then(|r| r.strip_suffix('h')).and_then(|n| n.parse::<u64>().ok())
        .is_some_and(|n| (1..=DELAY_MAX_HOURS).contains(&n))
}

/// The most devices the late list's re-check may name (the measurement's own terms size).
pub const DELAY_LATE_MAX: usize = 500;

/// A device name as the late list's re-check may name it: what a terms aggregation returned
/// as a bucket key — any printable text up to 256 characters, but no wildcard (`*`, `?`) and
/// no control character, so it can only ever match that one device.
pub(crate) fn device_name(s: &str) -> bool {
    !s.trim().is_empty() && s.chars().count() <= 256 && !s.chars().any(|c| c.is_control() || c == '*' || c == '?')
}

/// `buildSearchBody`'s shape, key for key.
fn delay_search_body(v: &serde_json::Value, shape: &DelayShape) -> bool {
    use serde_json::Value;
    fn keys(v: &Value, want: &[&str], optional: &[&str]) -> bool {
        v.as_object().is_some_and(|m| want.iter().all(|k| m.contains_key(*k))
            && m.keys().all(|k| want.contains(&k.as_str()) || optional.contains(&k.as_str())))
    }
    fn one_field(v: &Value) -> Option<&Value> {
        v.as_object().filter(|m| m.len() == 1).and_then(|m| m.values().next())
    }
    // A field the measurement names: plain, never a wildcard that could pull a whole document.
    fn plain(f: &str) -> bool {
        !f.is_empty() && f.len() <= 128 && f.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '@' | '-'))
    }
    let strings = |v: &Value| v.as_array().is_some_and(|a| !a.is_empty() && a.len() <= 16
        && a.iter().all(|x| x.as_str().is_some_and(plain)));
    if !keys(v, &["size", "query", "aggs"], &[]) || v["size"] != serde_json::json!(0) {
        return false;
    }
    // query: {bool: {filter: [{range: {<arrival>: {gte, lte, format}}}, {terms: …}?]}}
    let q = &v["query"];
    let filter = q["bool"]["filter"].as_array();
    let range_ok = keys(q, &["bool"], &[]) && keys(&q["bool"], &["filter"], &[])
        && filter.is_some_and(|f| matches!(f.len(), 1 | 2) && keys(&f[0], &["range"], &[])
            && f[0]["range"].as_object().is_some_and(|m| m.len() == 1 && m.keys().all(|k| shape.arrivals.contains(k)))
            && one_field(&f[0]["range"]).is_some_and(|r| keys(r, &["gte", "lte"], &["format"])
                && r["gte"].as_str().is_some_and(within_a_day) && r["lte"] == serde_json::json!("now")
                && r.get("format").is_none_or(|x| *x == serde_json::json!("strict_date_optional_time"))));
    if !range_ok {
        return false;
    }
    // The late list's re-check: one terms filter on the aggregation's own field, naming only
    // plain device names — never a pattern, never another field, never anything beside it.
    if let Some(narrow) = filter.and_then(|f| f.get(1)) {
        let field = v["aggs"]["devices"]["terms"]["field"].as_str();
        let ok = keys(narrow, &["terms"], &[])
            && narrow["terms"].as_object().is_some_and(|m| m.len() == 1)
            && field.is_some_and(|f| narrow["terms"].get(f).is_some_and(|names| names.as_array().is_some_and(|a|
                (1..=DELAY_LATE_MAX).contains(&a.len()) && a.iter().all(|x| x.as_str().is_some_and(device_name)))));
        if !ok {
            return false;
        }
    }
    // aggs: {devices: {terms: {field, size ≤ 500, order?}, aggs: {latest: {top_hits: {size: 1, sort, _source}}}}}
    let d = &v["aggs"];
    if !keys(d, &["devices"], &[]) || !keys(&d["devices"], &["terms", "aggs"], &[]) {
        return false;
    }
    let t = &d["devices"]["terms"];
    let terms_ok = keys(t, &["field", "size"], &["order"]) && t["field"].as_str() == Some(shape.device.as_str())
        && t["size"].as_u64().is_some_and(|n| (1..=500).contains(&n))
        && t.get("order").is_none_or(|o| *o == serde_json::json!({ "_count": "desc" }));
    let inner = &d["devices"]["aggs"];
    let hits_ok = keys(inner, &["latest"], &[]) && keys(&inner["latest"], &["top_hits"], &[])
        && keys(&inner["latest"]["top_hits"], &["size", "_source"], &["sort"])
        && inner["latest"]["top_hits"]["size"] == serde_json::json!(1)
        && strings(&inner["latest"]["top_hits"]["_source"])
        && inner["latest"]["top_hits"]["_source"].as_array().is_some_and(|a| a.iter().all(|x| x.as_str().is_some_and(|f| shape.source.iter().any(|s| s == f))))
        && inner["latest"]["top_hits"].get("sort").is_none_or(|s| s.as_array().is_some_and(|a| a.len() <= 2
            && a.iter().all(|x| x.as_object().is_some_and(|m| m.len() == 1 && m.keys().all(|k| shape.arrivals.contains(k)))
                && one_field(x).is_some_and(|o| keys(o, &["order"], &[]) && o["order"].is_string()))));
    terms_ok && hits_ok
}

/// The minimum role a message type needs, or `None` when no session is required.
///
/// `None` is deliberately tiny: PING is how the UI discovers that a login is needed in
/// the first place, so it has to answer before anyone has one.
pub fn required_role(msg_type: &str) -> Option<Role> {
    match msg_type {
        // Answers "who am I and do I need to log in" — must work unauthenticated.
        "PING" => None,
        // Harmless no-ops the shell calls on startup.
        "BADGE" | "OPEN_APP" | "ENABLE_NET_ERRORS" => None,
        // Authentication itself.
        "LOGIN" | "LOGOUT" | "WHOAMI" => None,

        // Reading a cluster. The method and path decide the rest; see authorize().
        "ES" => Some(Role::Guest),
        // The cluster list with every credential taken out, and only the clusters this
        // caller may see. How anybody who is not an admin gets a config at all.
        "CONFIG_VIEW" => Some(Role::Guest),
        // Exchanging a one-time Zabbix sign-in code is how a session starts, so it cannot
        // need one.
        "SSO_EXCHANGE" => None,
        // Clusters that are Zabbix hosts, credentials removed and filtered by scope.
        "ZABBIX_CLUSTERS" => Some(Role::Guest),
        // What Zabbix last measured on a cluster's host — health and counts, no index names.
        "ZABBIX_METRICS" => Some(Role::Guest),
        // Asking Zabbix and Vault again, now. It changes which clusters exist.
        "ZABBIX_SYNC" => Some(Role::Admin),
        // The Zabbix connection itself: its address, its token, pairing. Changes where a
        // secret is sent and who can sign in, so nothing below admin reads or touches it.
        "ZABBIX_LINK_GET" | "ZABBIX_LINK_SET" | "ZABBIX_LINK_TEST" | "ZABBIX_PAIR_BEGIN" | "ZABBIX_UNPAIR" => Some(Role::Admin),

        // The fleet cache: what the core's poller last read from each cluster. The same
        // facts ES reads return, so the same floor; which datasets a guest gets and which
        // clusters anybody gets are decided per cluster in the handler and the gate.
        "FLEET_STATE" | "CLUSTER_DATASET" | "EVENTS_TICKET" => Some(Role::Guest),
        // Asking the poller to go to the clusters now. Load on every cluster named, so not
        // for a guest's dashboard to trigger.
        "REFRESH" => Some(Role::User),
        // The request policy: how and whether the poller goes to the clusters. Reading it is
        // how a page says "paused"; changing it changes the load on every cluster.
        "POLICY_GET" => Some(Role::User),
        // Letting go of one's own in-flight page requests. Keyed by the caller, so it reaches
        // nobody else's; it sends nothing to a cluster.
        "ABORT_REQUESTS" => Some(Role::User),
        "POLICY_SET" => Some(Role::Admin),
        // The emergency stop alone, begun (15, 30 or 60 min) or ended: day-to-day fleet work,
        // an operator's — and nothing else in the policy (fleet/mod.rs policy_pause_msg). It
        // holds every cluster, so not for an operator limited to some (policy::may_stop).
        "POLICY_PAUSE" | "POLICY_RESUME" => Some(Role::Operator),

        // Fleet facts with no index names, but they name hosts and jump hosts.
        "TUNNELS" | "PINS" | "REQUEST_STATS" => Some(Role::User),
        // Every request on the clusters the caller may see, whoever asked: an administrator's view.
        "REQUEST_LOG" => Some(Role::Admin),
        // ElasticPro's own health (docs/HEALTH.md): memory, CPU, the gate, the worker. Nothing of a
        // cluster but per-cluster gate figures, narrowed to the caller's clusters in the handler.
        "SYSTEM_HEALTH" => Some(Role::Admin),
        // Jobs (docs/JOBS.md): what runs, when it ran, how it ended. A user's — not a guest's,
        // whose page is cluster health only: runs name clusters and carry their errors. A
        // caller limited to some clusters reads only the runs about theirs (the handler).
        "JOBS_LIST" => Some(Role::User),
        // One run's per-cluster parts and its own log lines, read when its row is opened: the
        // same as JOBS_LIST, narrowed to the caller's clusters in the handler.
        "JOB_RUN_DETAIL" => Some(Role::User),
        // Searches running long on the clusters the caller sees (`GET _tasks`, read only while
        // the Jobs page is open): a user's, like JOBS_LIST; narrowed to their clusters in the
        // handler. Index names and query bodies are the same shape of fact a user reads on REST.
        "SLOW_SEARCHES" => Some(Role::User),
        // What ElasticPro's requests cost each cluster, per kind, and the slowest of them
        // (Jobs › Requests › Cost): the request log's figures, so an administrator's like
        // REQUEST_LOG; narrowed to the caller's clusters in the handler.
        "REQUEST_COST" => Some(Role::Admin),
        // The Jobs page's health lines (docs/HEALTH.md "History"): a user's, as the strip it draws
        // from; the ElasticPro health figures and the fleet-wide counts are narrowed in the handler.
        "HEALTH_HISTORY" => Some(Role::User),
        // The job controls: starting, pausing, cancelling and retrying fleet-wide work, and the
        // limits it runs under. An administrator's; the handler refuses one limited to some
        // clusters (every change but JOB_SETTINGS_GET).
        "JOB_RUN" | "JOB_PAUSE" | "JOB_RESUME" | "JOB_CANCEL" | "JOB_RETRY" | "JOB_CREATE" | "JOB_DELETE"
        | "JOB_SETTINGS_GET" | "JOB_SETTINGS_SET" => Some(Role::Admin),
        // Listing the archive names object keys, which carry client and branch names —
        // the same shape of fact as an index name, and gated the same way.

        // Everything below either writes, or hands back something secret.
        // CONFIG_READ returns the raw config, which carries cluster credentials.
        "CONFIG_READ" | "CONFIG_WRITE" | "FILE_WRITE" => Some(Role::Admin),
        // One cluster added, changed or switched off in the config file — and nothing
        // else: no removal, no credential, nothing outside clusters[] (cluster_save.rs
        // holds the rule). An operator runs the fleet day to day; this is the part of the
        // config that is day-to-day work. The file itself stays an admin's to read.
        "CLUSTER_SAVE" => Some(Role::Operator),
        // The same, for a cluster that comes from Zabbix: an overlay kept in ElasticPro
        // (zbx_overlay.rs), never a write to Zabbix — no address, no credential.
        "ZABBIX_CLUSTER_SAVE" => Some(Role::Operator),
        // A Zabbix host at an existing cluster's address, held for review (zbx_conflicts.rs):
        // whether it takes that cluster over, is skipped, or both stay — which clusters exist, so
        // an administrator's, like ZABBIX_SYNC. The preview reads Zabbix and writes nothing, but
        // names every host and address: an administrator's too.
        "ZABBIX_CONFLICT_DECIDE" | "ZABBIX_SYNC_PREVIEW" => Some(Role::Admin),
        // The automations list, likewise: rules an operator writes that propose what an
        // admin then runs. Plain data, bounded, no credential (cluster_save.rs).
        "AUTOMATIONS_SAVE" => Some(Role::Operator),
        // Which Zabbix user group (or role) becomes which ElasticPro role at sign-in: who gets
        // in, and as what. An administrator's, like the accounts themselves — the preview and
        // the Zabbix users table too, which name every person and their groups.
        "ZABBIX_ROLEMAP_GET" | "ZABBIX_ROLEMAP_SET" | "ZABBIX_ROLEMAP_PREVIEW" | "ZABBIX_USERS" => Some(Role::Admin),
        // The credentials the hosted server keeps for its clusters (cluster_secrets): an admin's.
        "CREDENTIAL_STATUS" | "CREDENTIAL_SET" | "CREDENTIAL_CLEAR" | "CREDENTIAL_PROMOTE" => Some(Role::Admin),
        "PRIME" | "FORGET" => Some(Role::Admin),
        // Operators write to clusters, so they unlock the guard to do it. The guard is
        // still one switch for the whole process, and still resets on restart.
        // Writing to a cluster is an admin's alone, so is unlocking the guard to do it.
        "WRITE_UNLOCK" => Some(Role::Admin),
        "SEAL" | "OPEN" => Some(Role::Admin),
        "VAULT_GET" | "VAULT_SET" | "VAULT_DEL" => Some(Role::Admin),
        "TRUST_CERT" | "UNTRUST_CERT" | "TRUST_HOSTKEY" | "UNTRUST_HOSTKEY" => Some(Role::Admin),
        "TUNNEL_SECRET" | "TUNNEL_RECONNECT" => Some(Role::Admin),
        "USER_LIST" | "USER_ADD" | "USER_REMOVE" | "USER_SET_ROLE" | "USER_SET_BREAK_GLASS" => Some(Role::Admin),
        // Anybody signed in, for their OWN password while it must be changed (the shipped one,
        // or one past ELASTICPRO_PASSWORD_MAX_DAYS); everything else about it is an admin's,
        // which the handler checks (`Core::users_msg`).
        "USER_SET_PASSWORD" => Some(Role::Guest),
        // Handing a Zabbix account's role back to Zabbix is changing its role.
        "USER_UNPIN_ROLE" => Some(Role::Admin),
        // Locking, blocking and the sign-in log: who may get in is an administrator's call.
        "USER_SET_LOCKED" | "USER_SET_BLOCKED" | "USER_LOGINS" => Some(Role::Admin),
        // Everyone's activity, with source addresses: an administrator's to read.
        "ACTIVITY_LIST" | "ACTIVITY_VERIFY" => Some(Role::Admin),
        // Re-sealing every secret under a new key (cluster_secrets.rs "Key rotation").
        "SECRET_KEY_ROTATE" | "SECRET_KEY_STATUS" => Some(Role::Admin),
        // Uploading a private key, and every version of a config that has held
        // credentials. Nothing below admin goes near either.
        "KEY_UPLOAD" | "KEY_LIST" | "KEY_DELETE" => Some(Role::Admin),
        "CONFIG_HISTORY" | "CONFIG_RESTORE" => Some(Role::Admin),
        "TOKEN_LIST" | "TOKEN_CREATE" | "TOKEN_REVOKE" => Some(Role::Admin),
        // Arming the scheduled measurement decides that this process will write
        // to a cluster unattended. Nothing below admin goes near it.
        "DELAY_SINK_GET" | "DELAY_SINK_SET" | "DELAY_SINK_RUN" => Some(Role::Admin),
        // The log delay report (docs/LOGDELAY.md): the figures are the same facts as the delay
        // measurement a user runs by hand, read back from the store on the clusters they see, so a
        // user's; the levels, fields and silence limit decide what "late" means fleet-wide, so an
        // admin's (a limited admin may read them; SET is refused in the handler).
        "LOGDELAY_SUMMARY" | "LOGDELAY_CLUSTER" | "LOGDELAY_DEVICE" | "LOGDELAY_LOGTYPE" | "LOGDELAY_SEARCH" | "LOGDELAY_FIXES" | "LOGDELAY_BOARD" => Some(Role::User),
        "LOGDELAY_SETTINGS_GET" | "LOGDELAY_SETTINGS_SET" => Some(Role::Admin),
        // Log Delay › Reports: the reads a user's, on the clusters they see; a kept file only when
        // they see every cluster in it. Building one to keep is an operator's.
        "LOGDELAY_REPORT_DAY" | "LOGDELAY_REPORT_WEEK" | "LOGDELAY_REPORT_LIST" | "LOGDELAY_REPORT_XLSX" | "LOGDELAY_REPORT_FILE"
        | "LOGDELAY_TREND" => Some(Role::User),
        "LOGDELAY_REPORT_GENERATE" => Some(Role::Operator),
        // Rebuilding the reports list from the kept files, when it cannot be read: an admin's
        // (a limited admin is refused in the handler: the entries' clusters are not known).
        "LOGDELAY_REPORT_REINDEX" => Some(Role::Admin),
        // The history store: where the core writes unattended, with a credential it keeps.
        // Reading its settings, testing, arming and copying are an admin's (a limited admin may
        // read them, nothing more: history_store_msg). Its documents are the same facts as the
        // volume record, so reading them back is a user's, on the clusters they see.
        "HISTORY_STORE_GET" | "HISTORY_STORE_SET" | "HISTORY_STORE_TEST" | "HISTORY_STORE_ARM" | "HISTORY_STORE_BACKFILL" => Some(Role::Admin),
        "HISTORY_QUERY" => Some(Role::User),
        // Backend routing (data_routing.rs): where the core keeps what it records — reading it,
        // its sizes and whether the store is reached, and changing it, are an admin's (a limited
        // admin may read; SET is refused in the handler).
        "DATA_ROUTING_GET" | "DATA_ROUTING_SET" | "DATA_ROUTING_STATUS" => Some(Role::Admin),
        // A page reporting the alerts it saw raised and cleared, for the alerts record: a
        // user's, on the clusters they see (the handler refuses a key naming another).
        "ALERT_EVENTS_PUT" => Some(Role::User),
        // Housekeeping deletes files, sessions and cache entries: an administrator's to read
        // the state of and to run.
        "HOUSEKEEPING_GET" | "HOUSEKEEPING_RUN" => Some(Role::Admin),
        // Backup and restore (docs/HANDBOOK.md "Backup and restore — the message contract"): a
        // backup holds every cluster, the credentials sealed, and the server's own settings; a
        // restore rewrites them. An administrator's, and the handler refuses one limited to
        // some clusters. A display link reaches none of it: not in PLAY_READS.
        "BACKUP_STATUS" | "BACKUP_CREATE" | "BACKUP_DOWNLOAD" | "BACKUP_DELETE" | "BACKUP_SCHEDULE_SET"
        | "BACKUP_PREVIEW" | "BACKUP_RESTORE" => Some(Role::Admin),

        // The caller's own notification history. Not a write to any cluster, so no write
        // unlock; anybody signed in, and the handler only ever uses the caller's own name.
        "NOTIFY_PUT" | "NOTIFY_LIST" | "NOTIFY_CLEAR" => Some(Role::Guest),
        // "Your settings" (user_prefs.rs): menu position, theme, what opens first — the
        // caller's own, by the same rule; the handler never takes a user from the message.
        "PREFS_GET" | "PREFS_SET" => Some(Role::Guest),
        // Which snapshots are running now, from the `snapshot_status` dataset the poller
        // holds: it names repositories and snapshots, the same facts as the Snapshots page,
        // so a user's; narrowed to the caller's clusters in the handler. Never a fetch.
        "SNAPSHOT_RUNNING" => Some(Role::User),
        // Silences: everyone who sees alerts may see why some are quiet; setting or removing
        // one changes what the whole team is shown, so an operator's (it is audited).
        "SILENCE_LIST" => Some(Role::User),
        // Saved console queries: the console is a user's page; each person manages their own
        // (the handler checks ownership), and sees what others chose to share.
        "QUERY_LIST" | "QUERY_SAVE" | "QUERY_DELETE" => Some(Role::User),
        "SILENCE_SET" | "SILENCE_CLEAR" => Some(Role::Operator),
        // Comments on log availability periods (logmap_notes): read by everyone who sees the
        // map; writing or clearing one is what the whole team is shown, so an operator's like
        // a silence (audited; a cleared one is kept in the file). The cluster is checked in the
        // handler. A display link reaches none of it: not in PLAY_READS.
        "LOGMAP_NOTE_LIST" => Some(Role::User),
        "LOGMAP_NOTE_SET" | "LOGMAP_NOTE_CLEAR" => Some(Role::Operator),
        // Each snapshot's size (repo_size): the same facts as the Snapshots page, so a user's, on
        // the clusters they see (checked in the handler). Measure now sends only reads, one at a
        // time, and is limited to once a minute per cluster in the handler — like VOLUME_RUN.
        // A display link reads the kept figure only (REPO_SIZE_GET sizeOnly, in PLAY_READS and
        // checked in the handler) and never starts a Measure.
        "REPO_SIZE_GET" | "REPO_SIZE_RUN" => Some(Role::User),
        // A cluster's type, ULM bucket and whether SLM is expected (cluster_meta): read by every
        // page that decides whether "no snapshot" is a problem, so a user's; setting it changes
        // which alerts the whole team is shown, so an administrator's (audited).
        "CLUSTER_META_GET" => Some(Role::User),
        "CLUSTER_META_SET" => Some(Role::Admin),
        // The daily index-volume record: sizes per day by source name, top field values —
        // the same kind of fact as an index listing, so not a guest's. Refresh now sends
        // searches to the cluster, rate-limited per cluster in the handler.
        "VOLUME_SETTINGS" | "VOLUME_FIELDS_CHECK" | "VOLUME_DAILY" | "VOLUME_MONTHLY" | "VOLUME_BREAKDOWN"
        | "VOLUME_MONTHLY_ALL" | "VOLUME_RUN" => Some(Role::User),
        // Which columns the volume tables show names no cluster; changing it changes what
        // everybody sees, so an operator's (audited).
        // Plan templates (Reports › Planning): everyone who plans reads them; replacing them
        // changes every plan, so an administrator's (audited; one limited to some clusters is
        // refused in the handler). A display link reaches neither: not in PLAY_READS.
        "PLAN_TEMPLATES_GET" => Some(Role::User),
        "PLAN_TEMPLATES_SET" => Some(Role::Admin),
        "VOLUME_LAYOUT_GET" => Some(Role::Guest),
        "VOLUME_LAYOUT_SET" => Some(Role::Operator),
        // The Config card's preview of an index pattern before anybody saves it: an index
        // listing of a pattern the caller types, so the settings' owner's — an admin's (a
        // limited admin only on the clusters they see: bridge `gate_cluster`).
        "VOLUME_PATTERN_CHECK" => Some(Role::Admin),
        // Volume reports: generating one is reading the record (a user's), and the queue is
        // shown to everyone who sees the clusters it covers. Stopping somebody's job, the
        // number of slots, the mail server and the mailed schedule are an administrator's:
        // they spend the server's capacity, hold a credential, or send cluster figures out of
        // the building. Clear and download check ownership in the handler.
        "REPORT_RUN" | "REPORT_JOBS" | "REPORT_CLEAR" | "REPORT_DOWNLOAD" => Some(Role::User),
        // Volume by host in ElasticPro (docs/REPORT-TYPES.md "View"): the same kind of fact as the
        // volume record's per-cluster reads, held to the caller's clusters by `gate_cluster`.
        "HOSTS_QUERY" => Some(Role::User),
        "REPORT_STOP" | "REPORT_CONCURRENCY_SET" => Some(Role::Admin),
        "MAIL_SETTINGS_GET" | "MAIL_SETTINGS_SET" | "MAIL_TEST" => Some(Role::Admin),
        "REPORT_SCHEDULE_GET" | "REPORT_SCHEDULE_SET" | "REPORT_SEND_NOW" => Some(Role::Admin),

        // Play, the NOC wall display (docs/PLAY.md). Trading a display link's secret for a
        // session is how a TV signs in, so it cannot need one; the link itself is the proof.
        "PLAY_EXCHANGE" => None,
        // Display links hand read access to whoever holds the URL: an administrator's.
        "PLAY_LINK_CREATE" | "PLAY_LINK_LIST" | "PLAY_LINK_REVOKE" | "PLAY_LINK_SET" => Some(Role::Admin),
        // The Play settings: anybody who can open Play reads them; changing them changes every
        // wall in the building, so an administrator's.
        "PLAY_CONFIG_GET" | "PLAY_STATE" => Some(Role::User),
        // A display link's TV saving its own zoom (the handler refuses anybody else).
        "PLAY_ZOOM_SET" => Some(Role::User),
        "PLAY_CONFIG_SET" => Some(Role::Admin),
        // A node removed on purpose stops blinking: day-to-day fleet work, an operator's.
        "PLAY_NODE_FORGET" => Some(Role::Operator),
        // The shared measurement cache: a measurement somebody already made, kept so the next
        // display does not make it again. Reading and offering one are a user's.
        "PLAY_SHARE_GET" | "PLAY_SHARE_PUT" => Some(Role::User),
        // Shared acknowledgements (hosted): the same as acknowledging on the Alerts page,
        // which any user may do; every set and clear is audited.
        "ACK_LIST" | "ACK_SET" | "ACK_CLEAR" => Some(Role::User),

        // Anything new is refused until somebody decides where it belongs.
        _ => Some(Role::Admin),
    }
}

/// Whether `role` may send this message, and why not when it may not.
///
/// `method` and `path` matter only for ES: the role decides whether a write is possible
/// at all, and for a guest the path decides whether the read is.
pub fn authorize(role: Role, msg_type: &str, method: &str, path: &str) -> Result<(), String> {
    let needed = match required_role(msg_type) {
        None => return Ok(()),
        Some(r) => r,
    };
    if role < needed {
        return Err(format!(
            "{} is not available to the {} role",
            msg_type,
            role.as_str()
        ));
    }
    if msg_type != "ES" {
        return Ok(());
    }

    let m = method.trim().to_ascii_uppercase();
    // A search sent as POST is still a read: the same list the write guard uses.
    let is_read = m.is_empty() || crate::guard::is_read(&m, path);
    if !is_read && !role.may_write() {
        return Err(format!(
            "{m} {} is not available to the {} role — only an ElasticPro admin can change a cluster; reads (GET and searches) are allowed",
            path.split('?').next().unwrap_or(path),
            role.as_str()
        ));
    }
    if role == Role::Guest && !guest_may_read(path) {
        return Err(format!(
            "the guest role can see cluster health only, not {}",
            path.split('?').next().unwrap_or(path)
        ));
    }
    Ok(())
}

/// Who is asking, once their session token or API token has been resolved.
///
/// Built by whoever knows the transport — the Tauri shell from the message's `session`
/// field, the hosted bridge from an `Authorization: Bearer` header — so the message
/// handler itself never has to care which one it was.
#[derive(Clone, Debug)]
pub struct Caller {
    pub name: String,
    pub role: Role,
    /// True while this account is still on the password it shipped with.
    pub must_change: bool,
    /// The Zabbix user groups this caller is limited to, or `None` for every cluster.
    /// See `scope_allows`.
    pub scope: Option<Vec<String>>,
    /// Set for a caller that came in through a display link (Play): `play_only`, with the
    /// link's own limits. `None` for everybody else.
    pub play: Option<PlayCaller>,
}

/// A display link's limits, carried by the caller its session resolves to. Read from the
/// link at every request (play/links.rs), so a change to the link applies at once.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PlayCaller {
    /// The link's id.
    pub link: String,
    /// The clusters the link names by id, or `None` when it names all of them or a group
    /// (a group is the caller's `scope`).
    pub clusters: Option<Vec<String>>,
    /// The addresses the link may be used from (CIDR); empty: anywhere.
    pub allow_from: Vec<String>,
}

impl Caller {
    pub fn public(&self) -> serde_json::Value {
        let mut v = serde_json::json!({
            "name": self.name, "role": self.role.as_str(), "mustChange": self.must_change,
            "scoped": self.limited(),
        });
        if let Some(p) = &self.play {
            v["playOnly"] = serde_json::json!(true);
            v["display"] = serde_json::json!(p.link);
        }
        v
    }
    /// May this caller see a cluster tagged with these Zabbix groups? Groups only: a call
    /// site that knows the cluster's id asks `sees_cluster`, which adds a display link's list.
    pub fn sees(&self, cluster_groups: &[String]) -> bool {
        scope_allows(self.scope.as_deref(), cluster_groups)
    }
    /// May this caller see this cluster: its Zabbix groups, and for a display link that
    /// names clusters by id, its id. The one definition the gate and every reply use.
    pub fn sees_cluster(&self, id: &str, cluster_groups: &[String]) -> bool {
        self.sees(cluster_groups)
            && self.play.as_ref().and_then(|p| p.clusters.as_ref()).is_none_or(|ids| ids.iter().any(|i| i == id))
    }
    /// Limited to some clusters, by Zabbix group or by a display link's list.
    pub fn limited(&self) -> bool {
        self.scope.is_some() || self.play.as_ref().is_some_and(|p| p.clusters.is_some())
    }
    /// Came in through a display link: may send only `PLAY_READS`.
    pub fn play_only(&self) -> bool {
        self.play.is_some()
    }
}

/* ---------------------------------- accounts ---------------------------------- */

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Account {
    pub name: String,
    pub role: Role,
    /// hex, per account.
    salt: String,
    /// hex PBKDF2-HMAC-SHA512 output.
    hash: String,
    rounds: u32,
    #[serde(default)]
    pub created_at: u64,
    /// When the password was last set (unix seconds); 0 for an account written before this
    /// field existed, which counts from `created_at`. What `ELASTICPRO_PASSWORD_MAX_DAYS`
    /// measures.
    #[serde(default, skip_serializing_if = "is_zero_u64")]
    pub password_set_at: u64,
    /// The previous passwords' hashes, newest first, at most `PasswordPolicy::history` of them
    /// (none while the history rule is off). Same derivation as `hash`; never a password.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    previous: Vec<OldPassword>,
    /// May sign in with a password while `LOCAL_LOGIN=break-glass-only` (docs/OIDC.md): the
    /// emergency account kept for when the identity provider is down. Local accounts only.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub break_glass: bool,
    #[serde(default)]
    pub disabled: bool,
    /// Set on the seeded account. Until it is cleared the session may only change this
    /// password, which is what makes shipping a known one acceptable.
    #[serde(default)]
    pub must_change: bool,
    /// Where this account comes from. `None` is a local account with a password here;
    /// `Some("zabbix")` was created by a Zabbix sign-in and has no usable password — its
    /// scope is rewritten from Zabbix every time that person signs in, and so is its role
    /// unless an admin pinned it here (`role_pinned`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    /// An admin set this external account's role on the Accounts page, so a sign-in from
    /// its source no longer rewrites it. Only ever set on an account with a `source`; a
    /// local account's role is always the one set here anyway. `USER_UNPIN_ROLE` clears it.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub role_pinned: bool,
    /// This external account has no access: not signed in, and every request from a session it
    /// still holds is refused. Two ways here. **By hand**, with `role_pinned` set too: an admin
    /// chose No access, and it stays — whatever Zabbix and the role map say — until
    /// `USER_UNPIN_ROLE` or a real role set by hand. **By a sync**, with `role_pinned` false: a
    /// Zabbix sync found the person's live groups give them nothing under the map
    /// (`UserStore::lower_at_sync`); their next *signed* sign-in decides again. `role` keeps
    /// its last value underneath, so Reset shows what they were.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub no_access: bool,
    /// What Zabbix last said about this account at a sign-in — its user type, role name and
    /// user groups — so the role map can be previewed and the last-admin rule checked against
    /// what each person would become, without a Zabbix round trip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub zabbix: Option<ZabbixFacts>,
    /// The last time a Zabbix sync lowered this account's role (`UserStore::lower_at_sync`):
    /// what it was, what it became and why — shown in the Zabbix users table.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_sync_change: Option<SyncChange>,
    /// Consecutive Zabbix syncs whose user list — a *partial* one, from a token that is not of
    /// the Super admin type — did not name this account. Nothing is known about such a person's
    /// groups, so the role is kept, but they are *unverified*: not counted as an administrator
    /// able to sign in, and at `ABSENT_SYNCS_BEFORE_SIGN_OUT` their sessions end so the next
    /// request needs a fresh signed sign-in. Reset when a sync lists them or they sign in.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub absent_syncs: u32,
    /// A *complete* Zabbix user list (a Super admin sync token) did not name this account: the
    /// user is gone from Zabbix. Counts as no administrator (`active`) — pinned or not — so a
    /// deleted pinned admin cannot be the one the last-admin guards rely on. Cleared when a list
    /// names them again or they sign in (a recreated user), and by Reset.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub gone: bool,
    /// Zabbix user groups this account is limited to; `None` sees every cluster.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub scope: Option<Vec<String>>,
    /// Locked by an admin: no new sign-in until an admin unlocks it. Sessions already open
    /// carry on — blocking (`disabled`) is what stops those.
    #[serde(default)]
    pub locked: bool,
    /// Locked by itself after `LOCK_AFTER` wrong passwords in a row, until this time.
    ///
    /// This and the two below are kept in memory only, never written to the accounts file:
    /// a wrong password must cost the same as a name that does not exist, and a disk write
    /// on one and not the other would tell an attacker which names are real. A restart
    /// clears a self-lock, which an admin can do anyway.
    #[serde(skip)]
    pub locked_until: Option<u64>,
    /// Wrong passwords since the last good one.
    #[serde(skip)]
    pub failed_logins: u32,
    #[serde(skip)]
    pub last_failed: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last_login: Option<u64>,
}

/// What a Zabbix sign-in vouched for, kept with the account (`Account::zabbix`).
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct ZabbixFacts {
    #[serde(default)]
    pub user_type: i64,
    /// The Zabbix role's name, when the module sent one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role: Option<String>,
    /// The user groups, with ids when the module sent them.
    #[serde(default)]
    pub groups: Vec<crate::zbx_sso::GroupRef>,
    /// When these were said (unix seconds).
    #[serde(default)]
    pub at: u64,
}

impl ZabbixFacts {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "userType": self.user_type,
            "role": self.role,
            "groups": self.groups.iter().map(|g| serde_json::json!({ "id": g.id, "name": g.name })).collect::<Vec<_>>(),
            "at": self.at,
        })
    }
}

/// How many consecutive syncs a Zabbix account may be missing from a *partial* user list before
/// its sessions end (docs/ROLES.md, "At every sync"). Three: one missed sync is noise, three in a
/// row (fifteen minutes at the default interval) is somebody the core cannot vouch for any more.
/// The role itself is never changed on missing data; only the sessions end.
pub const ABSENT_SYNCS_BEFORE_SIGN_OUT: u32 = 3;

fn is_zero(n: &u32) -> bool {
    *n == 0
}

fn is_zero_u64(n: &u64) -> bool {
    *n == 0
}

/// A password an account used before, as its hash (`Account::previous`).
#[derive(Clone, Debug, Serialize, Deserialize)]
struct OldPassword {
    salt: String,
    hash: String,
    rounds: u32,
}

/// A role lowered at a Zabbix sync (docs/ROLES.md, "At every sync"): what it was, what it
/// became (`"none"` for no access), and why — the group that gave the lower role, or the rule
/// that gave none.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct SyncChange {
    pub at: u64,
    pub from: String,
    pub to: String,
    pub why: String,
}

impl SyncChange {
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({ "at": self.at, "from": self.from, "to": self.to, "why": self.why })
    }
}

/// What `UserStore::lower_at_sync` did and left: the change, if any, and the account's role,
/// scope and no-access state as they stand afterwards — what open sessions are told.
#[derive(Clone, Debug, PartialEq)]
pub struct SyncOutcome {
    pub change: Option<SyncChange>,
    pub role: Role,
    pub scope: Option<Vec<String>>,
    pub no_access: bool,
}

impl Account {
    /// What an admin is allowed to see about an account. Never the hash or the salt:
    /// they are of no use to the UI and every copy is one more place to leak from.
    pub fn public(&self) -> serde_json::Value {
        serde_json::json!({
            "name": self.name,
            "role": self.role.as_str(),
            "createdAt": self.created_at,
            "passwordSetAt": (self.source.is_none()).then(|| self.password_set()),
            "breakGlass": self.break_glass,
            "disabled": self.disabled,
            "mustChange": self.must_change,
            "source": self.source,
            "rolePinned": self.role_pinned,
            "noAccess": self.no_access,
            "roleInForce": self.role_in_force(),
            "syncChange": self.last_sync_change.as_ref().map(SyncChange::to_json),
            "unverifiable": self.zabbix_unverified(),
            "absentSyncs": self.absent_syncs,
            "gone": self.gone,
            "scope": self.scope,
            "locked": self.locked,
            "lockedUntil": self.locked_until.filter(|t| *t > now()),
            "failedLogins": self.failed_logins,
            "lastLogin": self.last_login,
            "lastFailed": self.last_failed,
        })
    }

    /// When the password was last set: `password_set_at`, or `created_at` for an account
    /// from before that was recorded.
    pub fn password_set(&self) -> u64 {
        if self.password_set_at > 0 { self.password_set_at } else { self.created_at }
    }

    /// Locked now, by an admin or by itself.
    pub fn is_locked(&self, at: u64) -> bool {
        self.locked || self.locked_until.is_some_and(|t| t > at)
    }

    /// The role this account acts with: its role, or `"none"` when an admin set it to No
    /// access. The one string the Accounts page, the Zabbix users table and the role lookup
    /// show for "role in force".
    pub fn role_in_force(&self) -> &'static str {
        if self.no_access { "none" } else { self.role.as_str() }
    }

    /// A Zabbix account the last syncs could not find in a partial user list (`absent_syncs`):
    /// nobody can say whether it still exists or what its groups are. Shown, never acted on by
    /// the guards: an unverified sole administrator still counts as one (`active`), so a sync
    /// token that sees only some users cannot make every change refusable for ever.
    pub fn zabbix_unverified(&self) -> bool {
        self.source.is_some() && self.absent_syncs > 0
    }

    /// Whether this account could sign in at all: not blocked, not locked by an admin, not set
    /// to No access, and not gone from Zabbix (`gone`: a complete user list no longer names it —
    /// a deleted user cannot sign in, pinned or not). A self-lock after wrong passwords is not
    /// counted — it passes in minutes. An *unverified* account (absent from a partial list)
    /// still counts: nobody knows, and the guards must not become refusable for ever.
    pub fn active(&self) -> bool {
        !self.disabled && !self.locked && !self.no_access && !self.gone
    }

    /// An administrator who can act: the one count behind every "last admin" refusal
    /// (remove, demote, block, lock, No access, hand back to Zabbix, the role map).
    pub fn active_admin(&self) -> bool {
        self.role == Role::Admin && self.active()
    }

    /// Whether this account would be an administrator under `map`: a local admin always; a
    /// pinned Zabbix account as pinned; an unpinned one as the map makes its last signed
    /// claim — and not at all when that claim was never recorded.
    pub fn administers_under(&self, map: &crate::zbx_sso::RoleMap) -> bool {
        if self.source.is_none() || self.role_pinned {
            return self.role == Role::Admin;
        }
        match &self.zabbix {
            Some(z) => map.resolve_claim(z.role.as_deref(), z.user_type, &z.groups).role == Some(Role::Admin),
            None => false,
        }
    }
}

/// Wrong passwords in a row that lock an account by itself, and for how long.
pub const LOCK_AFTER: u32 = 5;
pub const LOCK_SECS: u64 = 15 * 60;
/// The last admin is never locked out by wrong passwords — that would let anyone who knows
/// the name shut a whole installation out of its administration. Past `LOCK_AFTER` it is
/// slowed instead: one password checked per this many seconds, so guessing stays hopeless
/// (two tries a minute against a password of at least ten characters).
pub const ADMIN_THROTTLE_SECS: u64 = 30;
/// Sign-in attempts kept for the Accounts page, newest last.
pub const LOGIN_LOG_LEN: usize = 300;
/// Password sign-ins one client address may attempt per minute, checked before any password
/// is hashed — unknown names included, so guessing across many names is held to it too. The
/// same budget mechanism the Zabbix sign-in routes use (`ZbxLink::rate_ok`). An office behind
/// one NAT address shares it; twenty a minute is well above a team arriving at once.
pub const LOGIN_PER_MIN: usize = 20;

/* ------------------------------ identity sources ------------------------------ */

/// Who may sign in with a password here (`ELASTICPRO_LOCAL_LOGIN`, docs/OIDC.md).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LocalLogin {
    /// Every local account (the default).
    On,
    /// Only accounts flagged break-glass (`Account::break_glass`): people sign in through the
    /// identity provider, and the password is the emergency door.
    BreakGlassOnly,
}

impl LocalLogin {
    pub fn as_str(self) -> &'static str {
        match self {
            LocalLogin::On => "on",
            LocalLogin::BreakGlassOnly => "break-glass-only",
        }
    }
}

/// The source name of an account an authenticating proxy (an OIDC IdP) vouched for.
pub const PROXY_SOURCE: &str = "proxy";

/// `IdentityConfig::proxy_stream_secs` unset: 15 minutes.
pub const PROXY_STREAM_MINUTES_DEFAULT: u64 = 15;

/// The one value of an identity header the authenticating proxy sets, from all the values the
/// request carried. `Ok(None)`: absent. `Err`: sent more than once — a proxy sets each once
/// and overwrites what the client sent, so a second copy means something upstream let a
/// client's own header through, and the identity is refused rather than one copy guessed at.
pub fn one_header_value<'a>(values: &[&'a str]) -> Result<Option<&'a str>, &'static str> {
    match values {
        [] => Ok(None),
        [one] => Ok(Some(one)),
        _ => Err("identity header sent more than once"),
    }
}

/// The one header the groups are read from: `X-Auth-Groups`, which the shipped nginx always
/// sets (overwriting whatever a client sent) and fills only from the identity provider. A
/// configurable name could point at a header nginx passes through untouched, and then any
/// browser could name its own groups — so `ELASTICPRO_PROXY_AUTH_GROUPS_HEADER` only turns
/// identity-provider mode on; it does not choose the header.
pub const PROXY_GROUPS_HEADER: &str = "x-auth-groups";

/// The API token in the `Authorization` header values of one request. `Ok(None)`: no header,
/// or a scheme other than Bearer. The scheme is matched without regard to case (RFC 9110), so
/// `bearer x` is a bearer token like `Bearer x` — it once was not, and fell through to the
/// session as if no token had been sent. `Err`: a Bearer scheme with nothing after it, or more
/// than one `Authorization` header — both are refused, never read as "no token".
pub fn bearer_of(values: &[String]) -> Result<Option<&str>, &'static str> {
    let v = match values {
        [] => return Ok(None),
        [one] => one.trim(),
        _ => return Err("Authorization header sent more than once"),
    };
    let (scheme, rest) = v.split_once(|c: char| c.is_ascii_whitespace()).unwrap_or((v, ""));
    if !scheme.eq_ignore_ascii_case("bearer") {
        return Ok(None);
    }
    match rest.trim() {
        "" => Err("a Bearer scheme with no token"),
        t => Ok(Some(t)),
    }
}

/// The messages that begin a session (or swap a link or a Zabbix sign-in for one).
pub const SESSION_OPENERS: &[&str] = &["LOGIN", "BOOTSTRAP_ADMIN", "SSO_EXCHANGE", "PLAY_EXCHANGE"];

/// What a request may do when single sign-on is on (`ELASTICPRO_PROXY_AUTH`) — see [`proxy_gate`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProxyGate {
    /// Single sign-on is off, or the proxy vouched for a user: as before.
    Pass,
    /// No verified `X-Auth-User`: a session it carries is not looked at.
    IgnoreSession,
    /// No verified `X-Auth-User` and the message would begin a session: refused.
    Refuse,
}

/// With single sign-on on, every person comes through the identity provider: a request the
/// trusted proxy did not vouch for (no single, non-empty `X-Auth-User` from it) cannot sign in
/// and cannot use a session — whatever the edge in front does or fails to do. API tokens are
/// not asked (the caller checks them first): they are this core's own secrets.
pub fn proxy_gate(proxy_auth: bool, verified_user: bool, msg_type: &str) -> ProxyGate {
    if !proxy_auth || verified_user {
        ProxyGate::Pass
    } else if SESSION_OPENERS.contains(&msg_type) {
        ProxyGate::Refuse
    } else {
        ProxyGate::IgnoreSession
    }
}

/// How people other than password accounts come in: the authenticating proxy's group header
/// and role map, and whether a password still opens a local account (docs/OIDC.md).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct IdentityConfig {
    pub local_login: LocalLogin,
    /// The request header the person's IdP groups are read from: always [`PROXY_GROUPS_HEADER`]
    /// (`x-auth-groups`) once `ELASTICPRO_PROXY_AUTH_GROUPS_HEADER` is set. Set: IdP mode — a proxy name is an account of its own
    /// (`source: "proxy"`), made at first sight with the role its groups map to, never a local
    /// account of the same name. Unset: the older rule — the name signs in as the account
    /// that has it, and nothing is made.
    pub groups_header: Option<String>,
    /// `group=role` pairs (`ELASTICPRO_PROXY_AUTH_ROLE_MAP`, comma-separated); the highest role
    /// any of the person's groups maps to wins. Group names compare case-insensitively.
    pub role_map: Vec<(String, Role)>,
    /// How long an event stream opened on the proxy's word stays open without the proxy
    /// vouching for the name again (`ELASTICPRO_PROXY_AUTH_REVALIDATE_MINUTES`, 1-1440, default
    /// 15). The stream has no headers to re-read; past this it closes and the page reconnects
    /// through the proxy with a fresh identity.
    pub proxy_stream_secs: u64,
    /// The role for a person none of whose groups is mapped (`ELASTICPRO_PROXY_AUTH_DEFAULT_ROLE`):
    /// `user` (read-only, the default), `guest`, or `none` — not signed in.
    pub default_role: Option<Role>,
}

impl Default for IdentityConfig {
    fn default() -> Self {
        IdentityConfig { local_login: LocalLogin::On, groups_header: None, role_map: vec![], proxy_stream_secs: PROXY_STREAM_MINUTES_DEFAULT * 60,
                         default_role: Some(Role::User) }
    }
}

impl IdentityConfig {
    pub fn from_env() -> IdentityConfig {
        IdentityConfig::from_lookup(|k| std::env::var(k).ok())
    }

    /// Anything that does not parse is ignored with a warning and the default stands; a role
    /// map entry that names no role is dropped (never widened to a guess).
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> IdentityConfig {
        let d = IdentityConfig::default();
        let val = |k: &str| get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let local_login = match val("ELASTICPRO_LOCAL_LOGIN").map(|v| v.to_ascii_lowercase()) {
            None => d.local_login,
            Some(v) if v == "on" => LocalLogin::On,
            Some(v) if v == "break-glass-only" => LocalLogin::BreakGlassOnly,
            Some(v) => {
                tracing::warn!(setting = "ELASTICPRO_LOCAL_LOGIN", value = %v, "ignored: on or break-glass-only");
                d.local_login
            }
        };
        // Any value turns identity-provider mode on; the groups are read from X-Auth-Groups
        // whatever it names (PROXY_GROUPS_HEADER: the one header the shipped nginx owns).
        let groups_header = val("ELASTICPRO_PROXY_AUTH_GROUPS_HEADER").map(|h| {
            if !h.eq_ignore_ascii_case(PROXY_GROUPS_HEADER) {
                tracing::warn!(setting = "ELASTICPRO_PROXY_AUTH_GROUPS_HEADER", value = %h,
                               "the groups are read from X-Auth-Groups, the header nginx sets; this value only turns identity-provider mode on");
            }
            PROXY_GROUPS_HEADER.to_string()
        });
        let mut role_map = vec![];
        for pair in val("ELASTICPRO_PROXY_AUTH_ROLE_MAP").unwrap_or_default().split(',').map(str::trim).filter(|p| !p.is_empty()) {
            match pair.rsplit_once('=').map(|(g, r)| (g.trim(), Role::parse(r))) {
                Some((g, Some(r))) if !g.is_empty() => role_map.push((g.to_string(), r)),
                _ => tracing::warn!(setting = "ELASTICPRO_PROXY_AUTH_ROLE_MAP", entry = %pair, "ignored: not group=role (admin, operator, user or guest)"),
            }
        }
        let default_role = match val("ELASTICPRO_PROXY_AUTH_DEFAULT_ROLE").map(|v| v.to_ascii_lowercase()) {
            None => d.default_role,
            Some(v) if v == "none" => None,
            Some(v) => match Role::parse(&v) {
                // An unmapped person never defaults to writing to clusters or administering.
                Some(r @ (Role::User | Role::Guest)) => Some(r),
                _ => {
                    tracing::warn!(setting = "ELASTICPRO_PROXY_AUTH_DEFAULT_ROLE", value = %v, "ignored: user, guest or none");
                    d.default_role
                }
            },
        };
        let proxy_stream_secs = match val("ELASTICPRO_PROXY_AUTH_REVALIDATE_MINUTES").map(|v| v.parse::<u64>()) {
            None => d.proxy_stream_secs,
            Some(Ok(m)) if (1..=1440).contains(&m) => m * 60,
            Some(_) => {
                tracing::warn!(setting = "ELASTICPRO_PROXY_AUTH_REVALIDATE_MINUTES", "ignored: out of range (1-1440)");
                d.proxy_stream_secs
            }
        };
        IdentityConfig { local_login, groups_header, role_map, proxy_stream_secs, default_role }
    }

    /// The role these IdP groups give: the highest any of them maps to, else the default.
    /// `None`: not signed in at all.
    pub fn role_for_groups(&self, groups: &[String]) -> Option<Role> {
        self.role_map.iter()
            .filter(|(g, _)| groups.iter().any(|x| x.trim().eq_ignore_ascii_case(g)))
            .map(|(_, r)| *r)
            .max()
            .or(self.default_role)
    }

    /// The groups in a header value: comma-separated (oauth2-proxy's `X-Forwarded-Groups`),
    /// trimmed, at most 256 of at most 256 characters each.
    pub fn parse_groups(header: &str) -> Vec<String> {
        header.split(',').map(str::trim).filter(|g| !g.is_empty() && g.len() <= 256 && !g.chars().any(char::is_control))
            .take(256).map(String::from).collect()
    }

    /// What the Accounts page shows (never a secret: there is none here).
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "localLogin": self.local_login.as_str(),
            "groupsHeader": self.groups_header,
            "roleMap": self.role_map.iter().map(|(g, r)| serde_json::json!({ "group": g, "role": r.as_str() })).collect::<Vec<_>>(),
            "defaultRole": self.default_role.map_or("none", Role::as_str),
            "proxyStreamMinutes": self.proxy_stream_secs / 60,
        })
    }
}

/// One sign-in attempt, as the Accounts page lists it. Never the password.
#[derive(Clone, Debug, Serialize)]
pub struct LoginEvent {
    pub at: u64,
    /// The name as typed (trimmed, at most 64 characters): a mistyped name is worth seeing.
    pub name: String,
    pub ok: bool,
    /// The kind of failure, which errors.rs turns into a code; empty on success.
    pub kind: String,
    pub code: String,
    /// "password" or "zabbix".
    pub via: String,
}

fn derive(password: &str, salt_hex: &str, rounds: u32) -> String {
    let salt = hex::decode(salt_hex).unwrap_or_default();
    let mut out = [0u8; 32];
    pbkdf2::pbkdf2_hmac::<Sha512>(password.as_bytes(), &salt, rounds, &mut out);
    hex::encode(out)
}

#[derive(Debug, PartialEq)]
pub enum AuthError {
    /// Wrong name, wrong password, or a disabled account — one message for all three, so
    /// a failed login never confirms that a name exists.
    BadCredentials,
    Exists(String),
    NotFound(String),
    /// Refused rather than allowed: an accounts file with no admin cannot be administered.
    LastAdmin,
    Weak(String),
    Io(String),
    /// A locked account, whatever password was typed.
    Locked,
    /// A blocked account, whatever password was typed.
    Blocked,
    /// The last admin after too many wrong passwords: wait this many seconds between tries.
    Throttled(u64),
    /// An admin set this account's role to No access: not signed in, from anywhere.
    NoAccess,
}

impl AuthError {
    /// The bridge's `kind` for this refusal (errors.rs gives it its code).
    pub fn kind(&self) -> &'static str {
        match self {
            AuthError::BadCredentials => "bad_credentials",
            AuthError::Exists(_) => "name_taken",
            AuthError::NotFound(_) => "not_found",
            AuthError::LastAdmin => "forbidden",
            AuthError::Weak(_) => "bad_request",
            AuthError::Io(_) => "io_error",
            AuthError::Locked => "locked",
            AuthError::Blocked => "disabled",
            AuthError::Throttled(_) => "rate_limited",
            AuthError::NoAccess => "no_access",
        }
    }
}

impl std::fmt::Display for AuthError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            AuthError::BadCredentials => write!(f, "that username and password do not match an account (after {LOCK_AFTER} wrong passwords in a row an account is locked for {} minutes)", LOCK_SECS / 60),
            AuthError::Exists(n) => write!(f, "an account named {n} already exists"),
            AuthError::NotFound(n) => write!(f, "no account named {n}"),
            AuthError::LastAdmin => write!(f, "this is the only admin account — promote another before removing or demoting it"),
            AuthError::Weak(why) => write!(f, "{why}"),
            AuthError::Io(e) => write!(f, "{e}"),
            AuthError::Locked => write!(f, "this account is locked — an ElasticPro administrator can unlock it on the Accounts page"),
            AuthError::Blocked => write!(f, "this account is blocked — ask an ElasticPro administrator"),
            AuthError::Throttled(secs) => write!(f, "too many wrong passwords — wait {secs} seconds before the next try"),
            AuthError::NoAccess => write!(f, "this account's ElasticPro role is set to No access — an ElasticPro administrator can change that on the Accounts page"),
        }
    }
}

/// The shortest password a new or changed password may be, by default (CIS: 14). An
/// existing account's password is never re-checked: the rule applies when one is set.
/// `ELASTICPRO_PASSWORD_MIN_LENGTH` raises it; it cannot go lower.
pub const MIN_PASSWORD: usize = 14;
/// The most `ELASTICPRO_PASSWORD_MIN_LENGTH` may ask for.
pub const MAX_PASSWORD_MIN: usize = 128;
/// The most previous passwords `ELASTICPRO_PASSWORD_HISTORY` may keep.
pub const MAX_PASSWORD_HISTORY: usize = 24;

/// What a new or changed password must be (docs/SETTINGS.md "Passwords"). Read once at start.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PasswordPolicy {
    /// Shortest allowed, in characters. `ELASTICPRO_PASSWORD_MIN_LENGTH`, 14-128, default 14.
    pub min_len: usize,
    /// How many previous passwords may not be used again. `ELASTICPRO_PASSWORD_HISTORY`,
    /// 0-24, default 0 (off).
    pub history: usize,
    /// Days a password lasts before its owner must replace it at the next sign-in.
    /// `ELASTICPRO_PASSWORD_MAX_DAYS`, 0-3650, default 0 (off).
    pub max_age_days: u64,
}

impl Default for PasswordPolicy {
    fn default() -> Self {
        PasswordPolicy { min_len: MIN_PASSWORD, history: 0, max_age_days: 0 }
    }
}

impl PasswordPolicy {
    pub fn from_env() -> PasswordPolicy {
        PasswordPolicy::from_lookup(|k| std::env::var(k).ok())
    }

    /// `from_env` over any source of variables. A value out of its range is ignored (the
    /// default stands) with a warning: a typo must not weaken the rule.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> PasswordPolicy {
        let d = PasswordPolicy::default();
        let num = |k: &str, default: u64, lo: u64, hi: u64| -> u64 {
            match get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) {
                None => default,
                Some(v) => match v.parse::<u64>() {
                    Ok(n) if (lo..=hi).contains(&n) => n,
                    _ => {
                        tracing::warn!(setting = k, value = %v, "ignored: out of range ({lo}-{hi}); the default {default} applies");
                        default
                    }
                },
            }
        };
        PasswordPolicy {
            min_len: num("ELASTICPRO_PASSWORD_MIN_LENGTH", d.min_len as u64, MIN_PASSWORD as u64, MAX_PASSWORD_MIN as u64) as usize,
            history: num("ELASTICPRO_PASSWORD_HISTORY", d.history as u64, 0, MAX_PASSWORD_HISTORY as u64) as usize,
            max_age_days: num("ELASTICPRO_PASSWORD_MAX_DAYS", d.max_age_days, 0, 3650),
        }
    }

    /// The rule a password is held to when it is set: long enough and not a common one.
    /// The history rule needs the account and is `UserStore::set_password`'s.
    pub fn check(&self, p: &str) -> Result<(), AuthError> {
        if p.chars().count() < self.min_len {
            return Err(AuthError::Weak(format!("the password must be at least {} characters", self.min_len)));
        }
        if is_common_password(p) {
            return Err(AuthError::Weak(
                "that password is too common or too easy to guess (a well-known password, a word with digits \
                 or symbols added, a repeated pattern or a keyboard run) — choose another".into()));
        }
        Ok(())
    }

    /// What the Accounts page shows as the rule in force.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({
            "minLength": self.min_len, "history": self.history, "maxAgeDays": self.max_age_days,
            "denyList": common_passwords().len(),
        })
    }
}

/// The embedded deny list, normalised once.
fn common_passwords() -> &'static std::collections::HashSet<String> {
    static SET: std::sync::OnceLock<std::collections::HashSet<String>> = std::sync::OnceLock::new();
    SET.get_or_init(|| {
        include_str!("common_passwords.txt").lines()
            .map(str::trim).filter(|l| !l.is_empty() && !l.starts_with('#'))
            .map(str::to_lowercase).collect()
    })
}

/// Runs a password must not sit inside: digits, the alphabet, keyboard rows, either way.
const PASSWORD_RUNS: &[&str] = &[
    "012345678901234567890123456789", "987654321098765432109876543210",
    "abcdefghijklmnopqrstuvwxyzabcdefghijklmnopqrstuvwxyz", "zyxwvutsrqponmlkjihgfedcbazyxwvutsrqponmlkjihgfedcba",
    "qwertyuiopasdfghjklzxcvbnm", "mnbvcxzlkjhgfdsapoiuytrewq", "1qaz2wsx3edc4rfv5tgb6yhn7ujm8ik9ol0p",
    "qazwsxedcrfvtgbyhnujmikolp", "1q2w3e4r5t6y7u8i9o0p", "q1w2e3r4t5y6u7i8o9p0",
];

/// Digits and symbols people swap for letters, undone. `1` is tried as both `i` and `l`.
fn deleet(s: &str, one: char) -> String {
    s.chars().map(|c| match c {
        '0' => 'o', '1' => one, '3' => 'e', '4' => 'a', '5' => 's', '7' => 't', '8' => 'b', '9' => 'g',
        '@' => 'a', '$' => 's', '!' => 'i', '+' => 't',
        c => c,
    }).collect()
}

/// The word inside a password: digits and symbols at either end trimmed (`@` and `$` stay,
/// they stand for letters), then separators dropped.
fn password_core(s: &str) -> String {
    let keep = |c: char| c.is_alphabetic() || c == '@' || c == '$';
    let t = s.trim_matches(|c: char| !keep(c));
    t.chars().filter(|c| c.is_alphanumeric() || *c == '@' || *c == '$').collect()
}

/// The shortest unit the whole password repeats, when it is a repetition at all.
fn repeated_unit(s: &str) -> Option<String> {
    let c: Vec<char> = s.chars().collect();
    (1..=c.len() / 2).find(|&p| c.len().is_multiple_of(p) && c.chunks(p).all(|ch| ch == &c[..p])).map(|p| c[..p].iter().collect())
}

/// A well-known password, a word from the list dressed up with digits, symbols or letter
/// swaps, a repeated short pattern, a run along the keyboard, or too few different characters.
/// The one definition of "common" (`PasswordPolicy::check`).
pub fn is_common_password(p: &str) -> bool {
    let lower = p.trim().to_lowercase();
    let set = common_passwords();
    let listed = |s: &str| {
        let core = password_core(s);
        [s.to_string(), core.clone(), deleet(&core, 'i'), deleet(&core, 'l'),
         password_core(&deleet(s, 'i')), password_core(&deleet(s, 'l'))]
            .iter().any(|v| !v.is_empty() && set.contains(v))
    };
    if listed(&lower) {
        return true;
    }
    // A short pattern or a listed word said over and over, with or without separators.
    for whole in [lower.clone(), password_core(&lower)] {
        if let Some(unit) = repeated_unit(&whole) {
            if unit.chars().count() <= 4 || listed(&unit) {
                return true;
            }
        }
    }
    if lower.chars().collect::<std::collections::HashSet<_>>().len() < 5 {
        return true;
    }
    let alnum: String = lower.chars().filter(|c| c.is_alphanumeric()).collect();
    alnum.chars().count() >= 6 && PASSWORD_RUNS.iter().any(|r| r.contains(alnum.as_str()))
}

/// The name of the account a fresh install starts with.
///
/// Its password comes from the operator's [`INITIAL_PASSWORD_ENV`] file (`deploy.sh` makes a
/// random one on a fresh install, `deploy/initial-admin.sh`). A hosted core with no accounts
/// and no such file refuses to start (`FirstSeed::Refuse`) rather than open with a password
/// printed in its own source. The public default below survives only for a throwaway
/// instance that asks for it ([`INSECURE_DEFAULT_ADMIN_ENV`]), fenced: that session can do
/// nothing but replace it. An older install whose `Admin` still opens with it is fenced the
/// same way at every start, until it is changed.
pub const DEFAULT_USER: &str = "Admin";
/// The public default password. On the deny list (`is_common_password`) and shorter than
/// [`MIN_PASSWORD`], so it can never be *set*; it is only ever seeded, fenced, on an
/// instance that opted in.
pub const DEFAULT_PASSWORD: &str = "elastic";

/// Names a file to take the first password from instead of the shipped one. A file and
/// never the password itself: an environment variable shows up in `docker inspect`,
/// `/proc/<pid>/environ` and every child process.
pub const INITIAL_PASSWORD_ENV: &str = "ELASTICPRO_INITIAL_ADMIN_PASSWORD_FILE";

/// The password in an operator's override file: its first line, line ending dropped,
/// held to the same rule as any password change (`PasswordPolicy::check`).
pub fn read_initial_password_file(path: &std::path::Path) -> Result<String, AuthError> {
    read_initial_password_file_under(path, &PasswordPolicy::default())
}

fn read_initial_password_file_under(path: &std::path::Path, policy: &PasswordPolicy) -> Result<String, AuthError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| AuthError::Io(format!("cannot read {}: {e}", path.display())))?;
    let pw = raw.lines().next().unwrap_or("").to_string();
    policy.check(&pw)?;
    Ok(pw)
}

/// Opts a hosted core in to seeding the public default first account (`Admin` with
/// [`DEFAULT_PASSWORD`]) when it has no accounts and no [`INITIAL_PASSWORD_ENV`] file — for a
/// throwaway test or development instance only. The account is made `must_change`: it can do
/// nothing but replace that password. Never set on a real install.
pub const INSECURE_DEFAULT_ADMIN_ENV: &str = "ELASTICPRO_INSECURE_DEFAULT_ADMIN";

/// What a core with no accounts may do about the first one when no operator file is given.
/// Decided once, by whoever builds the core (`Core::new` for the hosted binary).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FirstSeed {
    /// Make no account and refuse to start (`Seeded::refusal`): a hosted install never opens
    /// with a password printed in its own source. What the hosted binary does by default.
    Refuse,
    /// The public default, fenced (`must_change`), with the loud warning on every start —
    /// [`INSECURE_DEFAULT_ADMIN_ENV`]. Development and throwaway test instances only.
    DefaultMustChange,
    /// The public default, unfenced: the in-process test cores only (`Core::new_with_rounds`
    /// and its siblings, `#[doc(hidden)]`), which no deployment can reach.
    DefaultForTests,
}

impl FirstSeed {
    /// The hosted binary's choice: [`FirstSeed::Refuse`] unless [`INSECURE_DEFAULT_ADMIN_ENV`]
    /// is `1`/`true`/`yes`.
    pub fn for_hosted_from_env() -> FirstSeed {
        let on = std::env::var(INSECURE_DEFAULT_ADMIN_ENV)
            .is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"));
        if on { FirstSeed::DefaultMustChange } else { FirstSeed::Refuse }
    }
    /// Whether an account still on the public default is fenced at start (must change it).
    pub fn fences_default(self) -> bool {
        !matches!(self, FirstSeed::DefaultForTests)
    }
}

/// What [`seed_first_account`] did, for the caller to log.
#[derive(Debug)]
pub struct Seeded {
    /// The password came from the operator's [`INITIAL_PASSWORD_ENV`] file, not the source.
    pub from_override: bool,
    /// Why the operator's override file could not be used. When this is set NO account was
    /// made: the core refuses to start (`Core::startup_refusal`) rather than open with the
    /// shipped password an operator who set the file believes is not there.
    pub override_error: Option<String>,
    /// No file was given and [`FirstSeed::Refuse`] applies: NO account was made and the core
    /// refuses to start, naming the file and `deploy/initial-admin.sh`.
    pub refused: bool,
    /// The public default was used, fenced (`FirstSeed::DefaultMustChange`).
    pub fenced: bool,
    /// Why the accounts file could not be saved (the account exists for this run only).
    pub save_error: Option<String>,
}

/// Create the first account when there are none; `None` when accounts already exist.
///
/// `override_file`: the operator's [`INITIAL_PASSWORD_ENV`] file, if set. One that cannot
/// be used (unreadable, empty, too short or too common) makes nothing at all and says why
/// in `override_error`: the caller refuses to start. Falling back to the shipped password
/// instead left an install that was set up never to have it opening with it, which is the
/// opposite of what the file was for. With no file set, `seed` decides: a hosted core refuses
/// to start (`refused`) unless it was told it is a throwaway instance.
pub fn seed_first_account(users: &UserStore, override_file: Option<&std::path::Path>, seed: FirstSeed) -> Option<Seeded> {
    if !users.is_empty() {
        return None;
    }
    let mut out = Seeded { from_override: false, override_error: None, refused: false, fenced: false, save_error: None };
    let policy = users.policy();
    let (password, must_change) = match override_file.map(|p| read_initial_password_file_under(p, &policy)) {
        Some(Ok(pw)) => {
            out.from_override = true;
            (pw, false)
        }
        Some(Err(e)) => {
            out.override_error = Some(e.to_string());
            return Some(out);
        }
        None => match seed {
            FirstSeed::Refuse => {
                out.refused = true;
                return Some(out);
            }
            FirstSeed::DefaultMustChange => {
                out.fenced = true;
                (DEFAULT_PASSWORD.to_string(), true)
            }
            FirstSeed::DefaultForTests => (DEFAULT_PASSWORD.to_string(), false),
        },
    };
    if let Err(e) = users.add_inner(DEFAULT_USER, &password, Role::Admin, must_change, false) {
        if users.is_empty() {
            return None;
        }
        out.save_error = Some(e.to_string());
    }
    Some(out)
}

/// Accounts on disk, as `users.json` in the data directory.
///
/// `None` for the path means memory only, which is what the tests and the portable
/// edition get.
pub struct UserStore {
    path: Option<PathBuf>,
    rounds: u32,
    accounts: RwLock<Vec<Account>>,
    logins: parking_lot::Mutex<std::collections::VecDeque<LoginEvent>>,
    /// What a new or changed password must be. The default until `set_policy`.
    policy: RwLock<PasswordPolicy>,
    /// The proxy / IdP and local-login rules. The default until `set_identity`.
    identity: RwLock<IdentityConfig>,
}

impl UserStore {
    pub fn open(path: Option<PathBuf>) -> UserStore {
        Self::open_with_rounds(path, ROUNDS)
    }

    /// Rounds are a parameter so a test suite does not spend a second per login, and so
    /// the cost can be raised later without rewriting stored accounts — each account
    /// records the rounds it was hashed with.
    pub fn open_with_rounds(path: Option<PathBuf>, rounds: u32) -> UserStore {
        let accounts = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<Vec<Account>>(&s).ok())
            .unwrap_or_default();
        UserStore { path, rounds, accounts: RwLock::new(accounts), logins: Default::default(),
                    policy: RwLock::new(PasswordPolicy::default()), identity: RwLock::new(IdentityConfig::default()) }
    }

    /// The proxy / IdP and local-login rules in force.
    pub fn identity(&self) -> IdentityConfig {
        self.identity.read().clone()
    }

    /// Set them (`IdentityConfig::from_env` at start).
    pub fn set_identity(&self, i: IdentityConfig) {
        *self.identity.write() = i;
    }

    /// The account an authenticating proxy (IdP mode, `IdentityConfig::groups_header` set)
    /// vouches for, made at first sight. `role`: what the person's groups map to now
    /// (`IdentityConfig::role_for_groups`); `None` when they map to nothing. Returns the
    /// account and whether it was made now.
    ///
    /// A pinned role (set by hand on the Accounts page) is kept, as for a Zabbix account;
    /// otherwise the role follows the groups at every request, and the file is written only
    /// when it changes. A local or Zabbix account with the same name is never taken over
    /// (`Exists`). Blocked, locked and No access are refused like anywhere else; a person
    /// whose groups map to nothing gets no account and no access; one who had an account is
    /// marked No access (unpinned: the next request that maps them clears it), so the name-only
    /// re-check of an open stream (`Core::caller_for_proxy_user`) refuses them too.
    pub fn proxy_account(&self, name: &str, role: Option<Role>) -> Result<(Account, bool), AuthError> {
        let name = name.trim();
        if name.is_empty() || name.len() > 256 || name.chars().any(char::is_control) {
            return Err(AuthError::BadCredentials);
        }
        // Set when the groups now map to nothing: the account is marked No access (written
        // below, with the lock released) and the request refused.
        let mut denied = false;
        let (out, write, made) = 'found: {
            let mut list = self.accounts.write();
            match list.iter_mut().find(|a| a.name.eq_ignore_ascii_case(name)) {
                Some(a) => {
                    if a.source.as_deref() != Some(PROXY_SOURCE) {
                        return Err(AuthError::Exists(a.name.clone()));
                    }
                    if a.no_access && a.role_pinned {
                        return Err(AuthError::NoAccess);
                    }
                    if a.disabled {
                        return Err(AuthError::Blocked);
                    }
                    if a.locked {
                        return Err(AuthError::Locked);
                    }
                    let mut changed = false;
                    if !a.role_pinned {
                        match role {
                            // Mapped to nothing now: the account keeps no access until a request
                            // maps it again, so a stream or a name-only re-check (which has no
                            // groups to read) cannot go on with the old role.
                            None => {
                                denied = true;
                                let newly = !a.no_access;
                                a.no_access = true;
                                break 'found (a.clone(), newly, false);
                            }
                            Some(r) => {
                                if a.no_access {
                                    a.no_access = false;
                                    changed = true;
                                }
                                if r != a.role {
                                    a.role = r;
                                    changed = true;
                                }
                            }
                        }
                    }
                    (a.clone(), changed, false)
                }
                None => {
                    let Some(role) = role else { return Err(AuthError::NoAccess) };
                    let salt = random_hex(16);
                    let a = Account {
                        name: name.to_string(),
                        role,
                        hash: derive(&random_hex(32), &salt, 1),
                        salt,
                        rounds: 1,
                        created_at: now(),
                        password_set_at: 0,
                        previous: vec![],
                        break_glass: false,
                        disabled: false,
                        must_change: false,
                        source: Some(PROXY_SOURCE.to_string()),
                        role_pinned: false,
                        no_access: false,
                        zabbix: None,
                        last_sync_change: None,
                        absent_syncs: 0,
                        gone: false,
                        scope: None,
                        locked: false,
                        locked_until: None,
                        failed_logins: 0,
                        last_login: Some(now()),
                        last_failed: None,
                    };
                    list.push(a.clone());
                    (a, true, true)
                }
            }
        };
        if made {
            // Made, but not kept: refuse rather than let in somebody the file does not know.
            self.save()?;
        } else if write {
            let _ = self.save();
        }
        if denied {
            return Err(AuthError::NoAccess);
        }
        Ok((out, made))
    }

    /// The account's own `must_change` now (false for a name with no account): a session
    /// carries the flag it was made with, and an account fenced since (`fence_default`, an
    /// expired password) must be fenced in every session it already holds.
    pub fn must_change_now(&self, name: &str) -> bool {
        self.accounts.read().iter().any(|a| a.name.eq_ignore_ascii_case(name) && a.must_change)
    }

    /// The password rule in force.
    pub fn policy(&self) -> PasswordPolicy {
        self.policy.read().clone()
    }

    /// Set the password rule (`PasswordPolicy::from_env` at start).
    pub fn set_policy(&self, p: PasswordPolicy) {
        *self.policy.write() = p;
    }

    /// True when nobody has been created yet, which is what puts the installed build
    /// into its first-run "create the first admin" screen.
    pub fn is_empty(&self) -> bool {
        self.accounts.read().is_empty()
    }

    pub fn list(&self) -> Vec<Account> {
        self.accounts.read().clone()
    }

    /// True while the shipped account still opens with the shipped password — the state
    /// every start warns about. One key derivation, and no sign-in is recorded.
    pub fn default_unchanged(&self) -> bool {
        self.password_matches(DEFAULT_USER, DEFAULT_PASSWORD)
    }

    /// Whether this local account opens with this password. Bookkeeping-free: no failure is
    /// counted and no sign-in recorded.
    fn password_matches(&self, name: &str, password: &str) -> bool {
        let found = self.accounts.read().iter()
            .find(|a| a.name.eq_ignore_ascii_case(name) && a.source.is_none())
            .map(|a| (a.salt.clone(), a.rounds, a.hash.clone()));
        found.is_some_and(|(salt, rounds, hash)| ct_eq(derive(password, &salt, rounds).as_bytes(), hash.as_bytes()))
    }

    /// An older install whose first account still opens with the public default: fence it
    /// (`must_change`), so whoever signs in with it can do nothing but replace it. True when
    /// it was fenced now.
    pub fn fence_default(&self) -> bool {
        if !self.password_matches(DEFAULT_USER, DEFAULT_PASSWORD) {
            return false;
        }
        {
            let mut list = self.accounts.write();
            let Some(a) = list.iter_mut().find(|a| a.name.eq_ignore_ascii_case(DEFAULT_USER) && a.source.is_none()) else {
                return false;
            };
            if a.must_change {
                return false;
            }
            a.must_change = true;
        }
        let _ = self.save();
        true
    }

    /// An account that must change its password before it can do anything else. Only
    /// tests reach this: nothing an operator does creates one any more, and the fence
    /// (`must_change_password`) still has to be proven through the message API.
    #[doc(hidden)]
    pub fn add_must_change(&self, name: &str, password: &str, role: Role) -> Result<(), AuthError> {
        self.add_inner(name, password, role, true, true)
    }

    pub fn count_admins(&self) -> usize {
        self.accounts.read().iter().filter(|a| a.active_admin()).count()
    }

    fn save(&self) -> Result<(), AuthError> {
        let Some(p) = &self.path else { return Ok(()) };
        let body = serde_json::to_string_pretty(&*self.accounts.read())
            .map_err(|e| AuthError::Io(e.to_string()))?;
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        // Written beside the target and renamed: a crash mid-write must not leave an
        // accounts file that locks everybody out. Private from its first byte.
        crate::cluster_secrets::write_private(p, body.as_bytes())
            .map_err(|e| AuthError::Io(format!("cannot write {}: {e}", p.display())))
    }

    pub fn add(&self, name: &str, password: &str, role: Role) -> Result<(), AuthError> {
        self.add_inner(name, password, role, false, true)
    }

    fn add_inner(&self, name: &str, password: &str, role: Role, must_change: bool, enforce_policy: bool)
        -> Result<(), AuthError>
    {
        let name = name.trim();
        if name.is_empty() {
            return Err(AuthError::Weak("the account needs a name".into()));
        }
        if enforce_policy {
            self.policy().check(password)?;
        }
        {
            let mut list = self.accounts.write();
            if list.iter().any(|a| a.name.eq_ignore_ascii_case(name)) {
                return Err(AuthError::Exists(name.to_string()));
            }
            let salt = random_hex(16);
            let hash = derive(password, &salt, self.rounds);
            list.push(Account {
                name: name.to_string(),
                role,
                salt,
                hash,
                rounds: self.rounds,
                created_at: now(),
                password_set_at: now(),
                previous: vec![],
                break_glass: false,
                disabled: false,
                must_change,
                source: None,
                role_pinned: false,
                no_access: false,
                zabbix: None,
                last_sync_change: None,
                absent_syncs: 0,
                gone: false,
                scope: None,
                locked: false,
                locked_until: None,
                failed_logins: 0,
                last_login: None,
                last_failed: None,
            });
        }
        self.save()
    }

    /// Create or refresh an account that another system vouches for.
    ///
    /// Zabbix is the authority for the scope: every sign-in rewrites it from what Zabbix
    /// says now, so moving someone between Zabbix groups takes effect at their next sign-in
    /// without anybody touching this app. The role follows Zabbix the same way until an
    /// admin changes it here: `set_role` pins it, and from then on a sign-in keeps the
    /// pinned role (the decision of 2026-10-22: ElasticPro's role is the authority for who
    /// may edit Cluster Management, so it has to stick). `unpin_role` hands it back.
    ///
    /// Two refusals, both deliberate:
    ///
    /// * A local account with the same name is never taken over. The external name is
    ///   namespaced by the caller (`alice@zabbix`), so this only fires if somebody made a
    ///   local account with that exact name — and then it is theirs, not Zabbix's.
    /// * An account an admin disabled here stays disabled. Zabbix decides the role; this
    ///   app still decides whether you get in at all.
    ///
    /// The password is random and never shown. `verify` refuses external accounts
    /// outright, so it is not a second way in even in principle.
    pub fn upsert_external(&self, name: &str, source: &str, role: Role, scope: Option<Vec<String>>)
        -> Result<Account, AuthError>
    {
        self.upsert_external_with(name, source, role, scope, None)
    }

    /// `upsert_external`, also recording what the source said (`Account::zabbix`) — kept even
    /// when the sign-in is refused for a pin, so the tables show the person as they are now.
    /// An account set to No access is refused (`AuthError::NoAccess`) whatever `role` says:
    /// that pin beats everything.
    pub fn upsert_external_with(&self, name: &str, source: &str, role: Role, scope: Option<Vec<String>>, facts: Option<ZabbixFacts>)
        -> Result<Account, AuthError>
    {
        let name = name.trim();
        if name.is_empty() {
            return Err(AuthError::Weak("the account needs a name".into()));
        }
        let out = {
            let mut list = self.accounts.write();
            match list.iter_mut().find(|a| a.name.eq_ignore_ascii_case(name)) {
                Some(a) => {
                    if a.source.as_deref() != Some(source) {
                        return Err(AuthError::Exists(name.to_string()));
                    }
                    if facts.is_some() {
                        a.zabbix = facts;
                    }
                    // A signed claim is Zabbix vouching for them: whatever a user list could
                    // not see, they exist (or exist again).
                    a.absent_syncs = 0;
                    a.gone = false;
                    if a.no_access && a.role_pinned {
                        drop(list);
                        let _ = self.save();
                        return Err(AuthError::NoAccess);
                    }
                    if a.disabled {
                        return Err(AuthError::Blocked);
                    }
                    if a.is_locked(now()) {
                        return Err(AuthError::Locked);
                    }
                    // No access a sync imposed is not a pin: the signed claim decides again
                    // (the caller resolved `role` from it — a claim with no role never gets here).
                    a.no_access = false;
                    a.last_login = Some(now());
                    if !a.role_pinned {
                        a.role = role;
                    }
                    a.scope = scope;
                    a.clone()
                }
                None => {
                    let salt = random_hex(16);
                    // A password nobody knows, hashed cheaply: it is never checked.
                    let hash = derive(&random_hex(32), &salt, 1);
                    let a = Account {
                        name: name.to_string(),
                        role,
                        salt,
                        hash,
                        rounds: 1,
                        created_at: now(),
                        password_set_at: 0,
                        previous: vec![],
                        break_glass: false,
                        disabled: false,
                        must_change: false,
                        source: Some(source.to_string()),
                        role_pinned: false,
                        no_access: false,
                        zabbix: facts,
                        last_sync_change: None,
                        absent_syncs: 0,
                        gone: false,
                        scope,
                        locked: false,
                        locked_until: None,
                        failed_logins: 0,
                        last_login: Some(now()),
                        last_failed: None,
                    };
                    list.push(a.clone());
                    a
                }
            }
        };
        self.save()?;
        Ok(out)
    }

    pub fn remove(&self, name: &str) -> Result<(), AuthError> {
        {
            let mut list = self.accounts.write();
            let Some(i) = list.iter().position(|a| a.name.eq_ignore_ascii_case(name)) else {
                return Err(AuthError::NotFound(name.to_string()));
            };
            let admins = list.iter().filter(|a| a.active_admin()).count();
            if list[i].active_admin() && admins <= 1 {
                return Err(AuthError::LastAdmin);
            }
            list.remove(i);
        }
        self.save()
    }

    pub fn set_role(&self, name: &str, role: Role) -> Result<(), AuthError> {
        {
            let mut list = self.accounts.write();
            let admins = list.iter().filter(|a| a.active_admin()).count();
            let Some(a) = list.iter_mut().find(|a| a.name.eq_ignore_ascii_case(name)) else {
                return Err(AuthError::NotFound(name.to_string()));
            };
            if a.active_admin() && role != Role::Admin && admins <= 1 {
                return Err(AuthError::LastAdmin);
            }
            a.role = role;
            // An admin chose this role for an account another system signs in: it sticks —
            // and replaces No access, when that was the choice before.
            if a.source.is_some() {
                a.role_pinned = true;
                a.no_access = false;
            }
        }
        self.save()
    }

    /// Set an external account's role by hand to **No access**: refused at sign-in and on every
    /// request until `unpin_role` or a real role set here. Only for an account another system
    /// signs in — a local account is blocked instead (`set_disabled`), one mechanism each.
    /// Never the last administrator able to sign in.
    pub fn set_no_access(&self, name: &str) -> Result<(), AuthError> {
        {
            let mut list = self.accounts.write();
            let admins = list.iter().filter(|a| a.active_admin()).count();
            let Some(a) = list.iter_mut().find(|a| a.name.eq_ignore_ascii_case(name)) else {
                return Err(AuthError::NotFound(name.to_string()));
            };
            if a.source.is_none() {
                return Err(AuthError::Weak(format!("{} is a local account: block it instead (No access is for accounts another system signs in)", a.name)));
            }
            if a.active_admin() && admins <= 1 {
                return Err(AuthError::LastAdmin);
            }
            a.no_access = true;
            a.role_pinned = true;
        }
        self.save()
    }

    /// Let the account's source set its role again, from its next sign-in. The role stays
    /// what it is until then (No access is lifted at once: there is nothing to keep). Refused
    /// for a local account (nothing to follow) and, while this is the only working admin, for
    /// an admin: the next sign-in could demote it and leave nobody able to administer.
    pub fn unpin_role(&self, name: &str) -> Result<(), AuthError> {
        {
            let mut list = self.accounts.write();
            let admins = list.iter().filter(|a| a.active_admin()).count();
            let Some(a) = list.iter_mut().find(|a| a.name.eq_ignore_ascii_case(name)) else {
                return Err(AuthError::NotFound(name.to_string()));
            };
            if a.source.is_none() {
                return Err(AuthError::Weak(format!("{} is a local account: its role is set here and follows nothing else", a.name)));
            }
            if a.active_admin() && admins <= 1 {
                return Err(AuthError::LastAdmin);
            }
            if !a.role_pinned && !a.no_access && !a.gone {
                return Ok(());
            }
            a.role_pinned = false;
            a.no_access = false;
            // Reset also forgets that a sync found them gone — the admin's way back when the
            // Zabbix link was pointed at another instance for a while.
            a.gone = false;
        }
        self.save()
    }

    pub fn set_disabled(&self, name: &str, disabled: bool) -> Result<(), AuthError> {
        {
            let mut list = self.accounts.write();
            let admins = list.iter().filter(|a| a.active_admin()).count();
            let Some(a) = list.iter_mut().find(|a| a.name.eq_ignore_ascii_case(name)) else {
                return Err(AuthError::NotFound(name.to_string()));
            };
            if a.active_admin() && disabled && admins <= 1 {
                return Err(AuthError::LastAdmin);
            }
            a.disabled = disabled;
        }
        self.save()
    }

    /// Lock (no new sign-in) or unlock. Unlocking also clears a lock the account put on
    /// itself and its count of wrong passwords.
    pub fn set_locked(&self, name: &str, locked: bool) -> Result<(), AuthError> {
        {
            let mut list = self.accounts.write();
            let admins = list.iter().filter(|a| a.active_admin()).count();
            let Some(a) = list.iter_mut().find(|a| a.name.eq_ignore_ascii_case(name)) else {
                return Err(AuthError::NotFound(name.to_string()));
            };
            if a.active_admin() && locked && admins <= 1 {
                return Err(AuthError::LastAdmin);
            }
            a.locked = locked;
            if !locked {
                a.locked_until = None;
                a.failed_logins = 0;
            }
        }
        self.save()
    }

    /// Blocked accounts are refused everything, signed in or not.
    pub fn is_blocked(&self, name: &str) -> bool {
        self.accounts.read().iter().any(|a| a.name.eq_ignore_ascii_case(name) && a.disabled)
    }

    /// A Zabbix sync found this unpinned account's live groups give `target` under the map
    /// (`None`: no access). Lower the role in force when `target` is lower — never raise it: a
    /// raise waits for the next signed sign-in — and record the change. `facts` (the live groups)
    /// are kept either way. Nothing happens to a pinned account, one already without access, or
    /// a blocked one; `LastAdmin` when the person is the only administrator able to sign in.
    /// `confirmed`: Zabbix listed this person (the facts are theirs now), which clears
    /// `absent_syncs` and `gone`; false for a person a complete list no longer names. `scope`:
    /// the cluster scope the live groups give (`zbx_sso::scope_for`), rewritten like a sign-in
    /// rewrites it so the proxy path, which reads `Account::scope`, sees the live groups; `None`
    /// leaves it. A pin covers the role only: a pinned account's scope follows the live groups
    /// like anybody's (the caller computes it for the pinned role, so a pinned admin's is None).
    /// The outcome carries the account's role and scope as they are *now*, read under the lock,
    /// for the caller to push into open sessions — never a snapshot from before.
    pub fn lower_at_sync(&self, name: &str, target: Option<Role>, facts: ZabbixFacts, why: String, confirmed: bool,
                         scope: Option<Option<Vec<String>>>) -> Result<SyncOutcome, AuthError> {
        let out = {
            let mut list = self.accounts.write();
            let admins = list.iter().filter(|a| a.active_admin()).count();
            let Some(a) = list.iter_mut().find(|a| a.name.eq_ignore_ascii_case(name) && a.source.is_some()) else {
                return Err(AuthError::NotFound(name.to_string()));
            };
            a.zabbix = Some(facts);
            if confirmed {
                a.absent_syncs = 0;
                a.gone = false;
            }
            if let Some(s) = scope {
                a.scope = s;
            }
            let change = if a.role_pinned || a.no_access || a.disabled || target.is_some_and(|t| t >= a.role) {
                None
            } else if a.active_admin() && admins <= 1 {
                drop(list);
                let _ = self.save();
                return Err(AuthError::LastAdmin);
            } else {
                let from = a.role.as_str().to_string();
                match target {
                    Some(t) => a.role = t,
                    None => a.no_access = true,
                }
                let change = SyncChange { at: now(), from, to: target.map(Role::as_str).unwrap_or("none").to_string(), why };
                a.last_sync_change = Some(change.clone());
                Some(change)
            };
            SyncOutcome { change, role: a.role, scope: a.scope.clone(), no_access: a.no_access }
        };
        self.save()?;
        Ok(out)
    }

    /// A complete Zabbix user list did not name this account: gone from Zabbix. Pinned or not,
    /// they count as no administrator from now on (`Account::gone`).
    pub fn note_gone(&self, name: &str) -> Result<(), AuthError> {
        {
            let mut list = self.accounts.write();
            let Some(a) = list.iter_mut().find(|a| a.name.eq_ignore_ascii_case(name) && a.source.is_some()) else {
                return Err(AuthError::NotFound(name.to_string()));
            };
            if a.gone {
                return Ok(());
            }
            a.gone = true;
        }
        self.save()
    }

    /// Record what a source said about an account that already exists for that source — a
    /// sign-in the map refused still tells the Zabbix users table who this person is now (and
    /// that they exist). Makes no account: a refused stranger leaves nothing behind.
    pub fn note_facts(&self, name: &str, source: &str, facts: ZabbixFacts) {
        let changed = {
            let mut list = self.accounts.write();
            match list.iter_mut().find(|a| a.name.eq_ignore_ascii_case(name.trim()) && a.source.as_deref() == Some(source)) {
                Some(a) => { a.zabbix = Some(facts); a.absent_syncs = 0; a.gone = false; true }
                None => false,
            }
        };
        if changed {
            let _ = self.save();
        }
    }

    /// A sync's user list named this Zabbix account: it exists, so it is verified again (and no
    /// longer gone, if a complete list had said so).
    pub fn note_seen(&self, name: &str) {
        let changed = {
            let mut list = self.accounts.write();
            match list.iter_mut().find(|a| a.name.eq_ignore_ascii_case(name) && a.source.is_some() && (a.absent_syncs > 0 || a.gone)) {
                Some(a) => { a.absent_syncs = 0; a.gone = false; true }
                None => false,
            }
        };
        if changed {
            let _ = self.save();
        }
    }

    /// A sync's *partial* user list did not name this Zabbix account: one more consecutive
    /// absence. Returns the count; the caller ends the sessions at `ABSENT_SYNCS_BEFORE_SIGN_OUT`.
    pub fn note_absent(&self, name: &str) -> Result<u32, AuthError> {
        let n = {
            let mut list = self.accounts.write();
            let Some(a) = list.iter_mut().find(|a| a.name.eq_ignore_ascii_case(name) && a.source.is_some()) else {
                return Err(AuthError::NotFound(name.to_string()));
            };
            a.absent_syncs = a.absent_syncs.saturating_add(1);
            a.absent_syncs
        };
        self.save()?;
        Ok(n)
    }

    /// Why an account's every request is refused, if it is: blocked, or set to No access. The
    /// gate asks this for every message from a session, so a pin takes effect on the tab the
    /// person already has open, not only at their next sign-in.
    pub fn refused(&self, name: &str) -> Option<AuthError> {
        let list = self.accounts.read();
        let a = list.iter().find(|a| a.name.eq_ignore_ascii_case(name))?;
        if a.no_access {
            Some(AuthError::NoAccess)
        } else if a.disabled {
            Some(AuthError::Blocked)
        } else {
            None
        }
    }

    /// Note a sign-in attempt for the Accounts page.
    pub fn record_login(&self, name: &str, via: &str, result: Result<(), &AuthError>) {
        let (ok, kind) = match result {
            Ok(()) => (true, String::new()),
            Err(e) => (false, e.kind().to_string()),
        };
        let code = if ok { String::new() } else { crate::errors::code_for(&kind).to_string() };
        let name: String = name.trim().chars().filter(|c| !c.is_control()).take(64).collect();
        let mut log = self.logins.lock();
        log.push_back(LoginEvent { at: now(), name, ok, kind, code, via: via.to_string() });
        while log.len() > LOGIN_LOG_LEN {
            log.pop_front();
        }
    }

    /// The sign-in attempts kept, newest first.
    pub fn logins(&self) -> Vec<LoginEvent> {
        self.logins.lock().iter().rev().cloned().collect()
    }

    /// Set a local account's password, held to the policy: long enough, not common, and —
    /// when `PasswordPolicy::history` is on — none of the last that many (the current one
    /// included). Clears the forced change and restarts the password's age.
    pub fn set_password(&self, name: &str, password: &str) -> Result<(), AuthError> {
        let policy = self.policy();
        policy.check(password)?;
        // The history is compared with no lock held: each one is a full key derivation.
        let old: Vec<(String, String, u32)> = {
            let list = self.accounts.read();
            let Some(a) = list.iter().find(|a| a.name.eq_ignore_ascii_case(name)) else {
                return Err(AuthError::NotFound(name.to_string()));
            };
            if let Some(src) = &a.source {
                return Err(AuthError::Weak(format!(
                    "{} signs in through {src}; its password is set there, not here", a.name
                )));
            }
            if policy.history == 0 {
                vec![]
            } else {
                std::iter::once((a.salt.clone(), a.hash.clone(), a.rounds))
                    .chain(a.previous.iter().map(|o| (o.salt.clone(), o.hash.clone(), o.rounds)))
                    .take(policy.history)
                    .collect()
            }
        };
        if old.iter().any(|(salt, hash, rounds)| ct_eq(derive(password, salt, *rounds).as_bytes(), hash.as_bytes())) {
            return Err(AuthError::Weak(format!(
                "that password was used recently — choose one that is not among the last {}", policy.history
            )));
        }
        {
            let mut list = self.accounts.write();
            let Some(a) = list.iter_mut().find(|a| a.name.eq_ignore_ascii_case(name)) else {
                return Err(AuthError::NotFound(name.to_string()));
            };
            if policy.history > 0 {
                let was = OldPassword { salt: a.salt.clone(), hash: a.hash.clone(), rounds: a.rounds };
                a.previous.insert(0, was);
                // The current password is one of the `history` remembered, so keep one fewer.
                a.previous.truncate(policy.history.saturating_sub(1));
            } else {
                a.previous.clear();
            }
            a.salt = random_hex(16);
            a.rounds = self.rounds;
            a.hash = derive(password, &a.salt, a.rounds);
            a.password_set_at = now();
            // The forced change is over the moment it happens.
            a.must_change = false;
        }
        self.save()
    }

    /// Flag a local account as the break-glass one (`LOCAL_LOGIN=break-glass-only`), or not.
    pub fn set_break_glass(&self, name: &str, on: bool) -> Result<(), AuthError> {
        {
            let mut list = self.accounts.write();
            let Some(a) = list.iter_mut().find(|a| a.name.eq_ignore_ascii_case(name)) else {
                return Err(AuthError::NotFound(name.to_string()));
            };
            if on && a.source.is_some() {
                return Err(AuthError::Weak(format!("{} signs in through {}; only a local account can be break-glass",
                    a.name, a.source.as_deref().unwrap_or("another system"))));
            }
            a.break_glass = on;
        }
        self.save()
    }

    /// Accounts able to sign in with a password under `LOCAL_LOGIN=break-glass-only`: local,
    /// flagged, active administrators. Zero is a lockout waiting for the IdP's next outage.
    pub fn break_glass_admins(&self) -> usize {
        self.accounts.read().iter().filter(|a| a.break_glass && a.source.is_none() && a.active_admin()).count()
    }

    /// The account this name and password belong to, if any.
    ///
    /// Every attempt costs one full key derivation — unknown name, account another system
    /// signs in, self-locked account or not — so the time taken tells nobody which names are
    /// real. A wrong password counts against the account, and `LOCK_AFTER` of them in a row
    /// lock it for `LOCK_SECS`; while it is self-locked nothing is compared and the answer is
    /// the ordinary "do not match" (whose text says a lock may be why), so the lock is no
    /// oracle. The last admin who can still get in is slowed instead of locked
    /// (`ADMIN_THROTTLE_SECS`). An admin's lock and a block are told only to whoever typed the
    /// right password: to anyone else the answer is the same "do not match", so neither
    /// confirms that a name exists. The per-address budget in front of this
    /// (`Core::login`, `LOGIN_PER_MIN`) is what stops guessing across many names.
    ///
    /// The hash is worked out with no lock held: it is the slow part, on purpose, and every
    /// request reads this list (`is_blocked`). Only the bookkeeping after it takes the
    /// write lock, briefly, and it re-checks that the password it compared against is still
    /// the account's. A failure touches memory only, the same as a name that does not
    /// exist; only a good sign-in is written down.
    pub fn verify(&self, name: &str, password: &str) -> Result<Account, AuthError> {
        let found = self.accounts.read().iter()
            .find(|a| a.name.eq_ignore_ascii_case(name.trim()))
            .map(|a| (a.name.clone(), a.salt.clone(), a.rounds, a.hash.clone(), a.source.is_some()));
        // The hash is still computed for a name that does not exist, and for an account
        // another system vouches for (stored with a 1-round hash nobody can use), at full
        // cost: the time taken must not tell an attacker which names are real.
        let Some((real, salt, rounds, hash, false)) = found else {
            let _ = derive(password, &random_hex(16), self.rounds);
            return Err(AuthError::BadCredentials);
        };
        let got = derive(password, &salt, rounds);
        let at = now();
        let max_age = self.policy().max_age_days;
        let out = {
            let mut list = self.accounts.write();
            let usable_admins = list.iter().filter(|a| a.role == Role::Admin && !a.disabled && !a.is_locked(at)).count();
            let Some(a) = list.iter_mut().find(|a| a.name == real) else {
                return Err(AuthError::BadCredentials);   // removed while we were hashing
            };
            // Changed while we were hashing: what was compared is no longer the password.
            if a.hash != hash || a.salt != salt {
                return Err(AuthError::BadCredentials);
            }
            // Self-locked after wrong passwords: nothing is compared, right or wrong.
            if a.locked_until.is_some_and(|t| t > at) {
                return Err(AuthError::BadCredentials);
            }
            let last_admin = a.role == Role::Admin && usable_admins <= 1;
            // The last admin, past the threshold: one check per ADMIN_THROTTLE_SECS. Inside
            // the window nothing is compared — right or wrong, the answer is the same.
            if last_admin && a.failed_logins >= LOCK_AFTER
                && a.last_failed.is_some_and(|t| at < t + ADMIN_THROTTLE_SECS) {
                return Err(AuthError::Throttled(ADMIN_THROTTLE_SECS));
            }
            if !ct_eq(got.as_bytes(), hash.as_bytes()) {
                a.failed_logins = a.failed_logins.saturating_add(1);
                a.last_failed = Some(at);
                if a.failed_logins >= LOCK_AFTER && !last_admin {
                    a.locked_until = Some(at + LOCK_SECS);
                }
                return Err(AuthError::BadCredentials);
            }
            // The right password: only now is the account's own state said.
            if a.disabled {
                return Err(AuthError::Blocked);
            }
            if a.locked {
                return Err(AuthError::Locked);
            }
            a.failed_logins = 0;
            a.locked_until = None;
            a.last_failed = None;
            a.last_login = Some(at);
            // Past ELASTICPRO_PASSWORD_MAX_DAYS: signed in, fenced to a new password.
            if max_age > 0 && at.saturating_sub(a.password_set()) >= max_age * 86_400 {
                a.must_change = true;
            }
            a.clone()
        };
        // A failed save is not a reason to refuse someone who typed the right password.
        let _ = self.save();
        Ok(out)
    }
}

/* ---------------------------------- sessions ---------------------------------- */

#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct Session {
    pub user: String,
    pub role: Role,
    pub started: u64,
    pub must_change: bool,
    pub scope: Option<Vec<String>>,
    /// Unix seconds this session was last used, to the minute (see `Sessions::TOUCH_EVERY`).
    /// 0 for a session written before this field existed: `started` stands in for it.
    #[serde(default)]
    pub last_seen: u64,
    /// Made by the Zabbix frame's sign-in. The frame holds its token in page memory only, so
    /// every reload leaves the old one behind, never to be used again; housekeeping expires
    /// those after a day without use. Absent in a session written before this field existed.
    #[serde(default)]
    pub frame: bool,
    /// Made by exchanging a display link's secret (Play): the link's id. The caller this
    /// session resolves to is `play_only`, and lives only as long as the link does.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub play_link: Option<String>,
    /// How the person was authenticated when this session began: `"password"`, `"zabbix"`
    /// or `"proxy"` (an authenticating proxy / IdP vouched through `X-Auth-User`, docs/OIDC.md).
    /// Absent in a session written before this field existed.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub via: Option<String>,
}

impl Session {
    /// When this session was last known to be in use.
    pub fn seen(&self) -> u64 {
        if self.last_seen > 0 { self.last_seen } else { self.started }
    }
}

/// Default idle timeout: a session unused this long ends (SOC 2 / CIS: 8 hours).
pub const SESSION_IDLE_HOURS_DEFAULT: u64 = 8;
/// Default absolute lifetime: a session this old ends however busy it is.
pub const SESSION_MAX_HOURS_DEFAULT: u64 = 24;

/// How long a session may live: unused, and in all. The one definition the request path
/// (`Sessions::resolve`), housekeeping (`Sessions::reap`), the session cookie's lifetime and
/// the Accounts page all read (docs/SETTINGS.md "Sessions").
///
/// A display link's session (Play, a TV on a wall) is not a person's and is outside both: it
/// lives as long as its link (90 days by default) and ends after a day unused.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SessionLimits {
    /// A session unused this long ends; `None` never (only by an explicit
    /// `SESSION_IDLE_HOURS=0` / `SESSION_IDLE_DAYS=0`).
    pub idle_secs: Option<u64>,
    /// A session this old ends.
    pub max_secs: u64,
}

impl Default for SessionLimits {
    fn default() -> Self {
        SessionLimits { idle_secs: Some(SESSION_IDLE_HOURS_DEFAULT * 3600), max_secs: SESSION_MAX_HOURS_DEFAULT * 3600 }
    }
}

impl SessionLimits {
    pub fn from_env() -> SessionLimits {
        SessionLimits::from_lookup(|k| std::env::var(k).ok())
    }

    /// `ELASTICPRO_SESSION_IDLE_HOURS` (0-87600, 0 = never) wins over the older
    /// `ELASTICPRO_SESSION_IDLE_DAYS` (0-3650, 0 = never); neither set: 8 hours.
    /// `ELASTICPRO_SESSION_MAX_HOURS` (1-8760): 24 hours unset. A value out of range is
    /// ignored with a warning, as if unset.
    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> SessionLimits {
        let read = |k: &str, lo: u64, hi: u64| -> Option<u64> {
            let v = get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty())?;
            match v.parse::<u64>() {
                Ok(n) if (lo..=hi).contains(&n) => Some(n),
                _ => {
                    tracing::warn!(setting = k, value = %v, "ignored: out of range ({lo}-{hi})");
                    None
                }
            }
        };
        let d = SessionLimits::default();
        let idle_secs = match (read("ELASTICPRO_SESSION_IDLE_HOURS", 0, 87_600), read("ELASTICPRO_SESSION_IDLE_DAYS", 0, 3650)) {
            (Some(h), _) => (h > 0).then_some(h * 3600),
            (None, Some(days)) => (days > 0).then_some(days * 86_400),
            (None, None) => d.idle_secs,
        };
        let max_secs = read("ELASTICPRO_SESSION_MAX_HOURS", 1, 8760).map_or(d.max_secs, |h| h * 3600);
        SessionLimits { idle_secs, max_secs }
    }

    /// Why this session has ended at `at`, if it has. Display-link sessions are not judged here.
    pub fn ended(&self, s: &Session, at: u64) -> Option<&'static str> {
        if s.play_link.is_some() {
            return None;
        }
        if at.saturating_sub(s.started) >= self.max_secs {
            return Some("session past SESSION_MAX_HOURS");
        }
        if self.idle_secs.is_some_and(|i| at.saturating_sub(s.seen()) >= i) {
            return Some("idle session");
        }
        None
    }

    /// What the Accounts page shows.
    pub fn to_json(&self) -> serde_json::Value {
        serde_json::json!({ "idleHours": self.idle_secs.map(|s| s / 3600), "idleSecs": self.idle_secs,
                            "maxHours": self.max_secs / 3600, "maxSecs": self.max_secs })
    }
}

/// What housekeeping may end, and when. See `Sessions::reap`.
#[derive(Clone, Debug)]
pub struct SessionPolicy {
    /// A Zabbix-frame or display-link session unused this long is ended.
    pub frame_idle_secs: u64,
    /// The idle and absolute limits every person's session is held to (`Sessions::limits`).
    pub limits: SessionLimits,
    /// A session used within this long is somebody at the keyboard: the idle rules leave
    /// it alone. The absolute lifetime does not.
    pub active_secs: u64,
}

/// One session housekeeping ended (or, on a dry run, would). No token, no hash.
#[derive(Clone, Debug, PartialEq)]
pub struct Reaped {
    pub user: String,
    pub role: Role,
    pub frame: bool,
    pub idle_secs: u64,
    pub reason: &'static str,
}

/// How many sessions there are.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct SessionStats {
    pub total: usize,
    pub frame: usize,
}

/// Live sessions. A session ends when the person signs out; when an administrator removes,
/// disables or demotes the account, changes its password, or Zabbix withdraws it; and on its
/// own when it has been unused for the idle timeout or has reached its absolute lifetime
/// (`SessionLimits`: 8 hours and 24 hours by default). Both limits are checked on every
/// request (`resolve`), not only by housekeeping, so an expired session is refused at once.
///
/// A restart of the core does not sign anyone out: sessions are kept in `sessions.json` beside
/// `users.json` (hosted only, 0600) with their start and last use, so both limits still hold
/// across it. Only a SHA-256 of each token is written: the file lets the core recognise a
/// token it issued, and a copy of the file is worth nothing to anyone who reads it.
pub struct Sessions {
    /// Token hash → session.
    map: RwLock<HashMap<String, Session>>,
    path: Option<PathBuf>,
    /// When the file was last written, unix seconds.
    last_saved: AtomicU64,
    /// A `last_seen` has moved in memory since the file was written.
    touched: AtomicBool,
    /// One writer of the file at a time.
    saving: Mutex<()>,
    /// How long a session may live. The default until `set_limits`.
    limits: RwLock<SessionLimits>,
}

impl Default for Sessions {
    fn default() -> Self {
        Sessions::open(None)
    }
}

impl Sessions {
    /// The sessions kept at `path` (none: in memory only, as the desktop app runs). A file
    /// that cannot be read starts empty; it never stops the core.
    pub fn open(path: Option<PathBuf>) -> Sessions {
        let map = path.as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<HashMap<String, Session>>(&s).ok())
            .unwrap_or_default();
        Sessions { map: RwLock::new(map), path, last_saved: AtomicU64::new(now()), touched: AtomicBool::new(false), saving: Mutex::new(()),
                   limits: RwLock::new(SessionLimits::default()) }
    }

    /// The limits in force.
    pub fn limits(&self) -> SessionLimits {
        *self.limits.read()
    }

    /// Set the limits (`SessionLimits::from_env` at start).
    pub fn set_limits(&self, l: SessionLimits) {
        *self.limits.write() = l;
    }

    /// How coarsely `last_seen` follows use: a session in constant use takes the write lock
    /// once a minute, not once a request.
    pub const TOUCH_EVERY: u64 = 60;
    /// The file is rewritten for a moved `last_seen` at most this often.
    pub const PERSIST_EVERY: u64 = 600;

    fn save(&self) {
        let _one_writer = self.saving.lock();
        self.write_file(now());
    }

    /// Write the file; `at` is the clock the caller is on, remembered as the time of the write.
    /// The marks go first (a `last_seen` moved while the file is being written sets `touched`
    /// again, and the next write carries it) and come back when the write fails: a failed write
    /// must not pass for a saved one, or idle expiry after a restart works from an older file
    /// than the core believes it has.
    fn write_file(&self, at: u64) {
        let Some(p) = &self.path else { return };
        let saved_before = self.last_saved.swap(at, Ordering::Relaxed);
        self.touched.store(false, Ordering::Relaxed);
        let wrote = serde_json::to_string(&*self.map.read()).map_err(std::io::Error::other).and_then(|body| {
            if let Some(dir) = p.parent() {
                let _ = std::fs::create_dir_all(dir);
            }
            crate::cluster_secrets::write_private(p, body.as_bytes())
        });
        if let Err(e) = wrote {
            // Whatever was to be written is still only in memory: the next touch tries again.
            self.last_saved.store(saved_before, Ordering::Relaxed);
            self.touched.store(true, Ordering::Relaxed);
            tracing::warn!(error = %e, "sessions could not be saved; they still work until the core restarts");
        }
    }

    pub fn begin(&self, account: &Account) -> String {
        self.begin_kind(account, false, "password")
    }

    /// A session begun on another system's word: `via` is `"zabbix"` or `"proxy"`.
    pub fn begin_via(&self, account: &Account, via: &str) -> String {
        self.begin_kind(account, false, via)
    }

    /// A session for the Zabbix frame, which keeps its token in page memory and so leaves
    /// one behind per reload. Otherwise the same.
    pub fn begin_frame(&self, account: &Account) -> String {
        self.begin_kind(account, true, "zabbix")
    }

    fn begin_kind(&self, account: &Account, frame: bool, via: &str) -> String {
        let token = random_hex(32);
        let at = now();
        let s = Session {
            user: account.name.clone(),
            role: account.role,
            started: at,
            must_change: account.must_change,
            scope: account.scope.clone(),
            last_seen: at,
            frame,
            play_link: None,
            via: Some(via.to_string()),
        };
        self.map.write().insert(token_hash(&token), s);
        self.save();
        token
    }

    /// How many live sessions one display link keeps: a TV that reloads, or a link opened
    /// on a second screen, makes a new one each time. The newest are kept.
    pub const DISPLAY_SESSIONS_MAX: usize = 5;

    /// A session for a display link (Play): read-only, named `display:<name>`, limited to
    /// the link's group `scope` (its cluster ids and addresses are read from the link itself
    /// at every request). Past `DISPLAY_SESSIONS_MAX` for the link, the least recently used
    /// ones end.
    pub fn begin_display(&self, user: &str, scope: Option<Vec<String>>, link: &str) -> String {
        self.begin_display_at(user, scope, link, now())
    }

    /// `begin_display` at a given time (seconds).
    pub fn begin_display_at(&self, user: &str, scope: Option<Vec<String>>, link: &str, at: u64) -> String {
        let token = random_hex(32);
        let s = Session {
            user: user.to_string(),
            role: Role::User,
            started: at,
            must_change: false,
            scope,
            last_seen: at,
            frame: false,
            play_link: Some(link.to_string()),
            via: Some("display".into()),
        };
        {
            let mut m = self.map.write();
            let mine = token_hash(&token);
            m.insert(mine.clone(), s);
            let mut same: Vec<(String, u64)> = m.iter()
                .filter(|(h, x)| **h != mine && x.play_link.as_deref() == Some(link))
                .map(|(h, x)| (h.clone(), x.seen())).collect();
            if same.len() >= Self::DISPLAY_SESSIONS_MAX {
                // Newest first; everything past the cap (counting the new one) ends.
                same.sort_by_key(|(h, seen)| (std::cmp::Reverse(*seen), h.clone()));
                for (h, _) in same.into_iter().skip(Self::DISPLAY_SESSIONS_MAX - 1) {
                    m.remove(&h);
                }
            }
        }
        self.save();
        token
    }

    /// End every session made from this display link. Returns how many ended.
    pub fn end_display(&self, link: &str) -> usize {
        let ended = {
            let mut m = self.map.write();
            let before = m.len();
            m.retain(|_, s| s.play_link.as_deref() != Some(link));
            before - m.len()
        };
        if ended > 0 {
            self.save();
        }
        ended
    }

    /// How many live sessions a display link has.
    pub fn display_sessions(&self, link: &str) -> usize {
        self.map.read().values().filter(|s| s.play_link.as_deref() == Some(link)).count()
    }

    /// The session this token names, if it is still live. Using one moves its `last_seen`.
    pub fn resolve(&self, token: &str) -> Option<Session> {
        self.resolve_at(token, now())
    }

    /// `resolve` at a given time (seconds). A session past its idle or absolute limit is
    /// ended here, at the request that found it, and refused.
    pub fn resolve_at(&self, token: &str, at: u64) -> Option<Session> {
        let (h, mut s) = self.live_at(token, at)?;
        // The common case — seen within the minute — costs a read lock and a compare.
        if at.saturating_sub(s.seen()) >= Self::TOUCH_EVERY {
            if let Some(m) = self.map.write().get_mut(&h) {
                m.last_seen = at;
                s.last_seen = at;
                self.touched.store(true, Ordering::Relaxed);
            }
            self.persist_if_due(at);
        }
        Some(s)
    }

    /// The session this token names if it is live at `at`, without counting this as a use.
    /// One past its limits is ended (and the file rewritten).
    fn live_at(&self, token: &str, at: u64) -> Option<(String, Session)> {
        if token.is_empty() {
            return None;
        }
        let h = token_hash(token);
        let s = self.map.read().get(&h).cloned()?;
        if self.limits().ended(&s, at).is_some() {
            if self.map.write().remove(&h).is_some() {
                self.save();
            }
            return None;
        }
        Some((h, s))
    }

    /// Write a moved `last_seen` to disk, if the last write is old enough. Never waits for
    /// another writer: if one is at it, that write carries the change.
    fn persist_if_due(&self, at: u64) {
        if self.path.is_none() || !self.touched.load(Ordering::Relaxed)
            || at.saturating_sub(self.last_saved.load(Ordering::Relaxed)) < Self::PERSIST_EVERY {
            return;
        }
        if let Some(_one_writer) = self.saving.try_lock() {
            self.write_file(at);
        }
    }

    /// Write whatever `last_seen` has moved since the file was last written.
    pub fn flush(&self) {
        if self.touched.load(Ordering::Relaxed) {
            self.save();
        }
    }

    pub fn stats(&self) -> SessionStats {
        let m = self.map.read();
        SessionStats { total: m.len(), frame: m.values().filter(|s| s.frame).count() }
    }

    /// End the sessions nobody is using any more, and return what ended.
    ///
    /// * any person's session past the absolute lifetime (`limits.max_secs`) — whatever else
    ///   is true of it, the protected one and one in use included;
    /// * a Zabbix-frame or display-link session unused for `frame_idle_secs`;
    /// * any person's session unused for `limits.idle_secs` (there is no cap on how many one
    ///   account may hold — nobody is signed out for having signed in often).
    ///
    /// There is no count cap for frame sessions either: a frame reload orphans its token, and
    /// the only ones that can be ended are those unused for `frame_idle_secs`, which the first
    /// rule already ends. A frame session used within that time is kept however many there are.
    ///
    /// A session used within `active_secs` is never ended, whichever rule picked it, and
    /// neither is the one whose token is `protect` — the administrator who pressed the
    /// button. With `dry_run` nothing is ended.
    pub fn reap(&self, at: u64, p: &SessionPolicy, protect: Option<&str>, dry_run: bool) -> Vec<Reaped> {
        let keep = protect.filter(|t| !t.is_empty()).map(token_hash);
        let mut doomed: Vec<(String, Reaped)> = vec![];
        {
            let map = self.map.read();
            let idle_of = |s: &Session| at.saturating_sub(s.seen());
            let reap_of = |s: &Session, reason: &'static str| Reaped {
                user: s.user.clone(), role: s.role, frame: s.frame, idle_secs: idle_of(s), reason,
            };
            let mut taken: std::collections::HashSet<&String> = Default::default();
            for (h, s) in map.iter() {
                // The absolute lifetime first: neither being in use nor being the person who
                // pressed the button extends it.
                if s.play_link.is_none() && at.saturating_sub(s.started) >= p.limits.max_secs {
                    taken.insert(h);
                    doomed.push((h.clone(), reap_of(s, "session past SESSION_MAX_HOURS")));
                    continue;
                }
                if keep.as_ref() == Some(h) || idle_of(s) < p.active_secs {
                    continue;
                }
                // A display link's session is a TV's: one left behind by a reload (or a TV
                // switched off) goes after the same day unused as a frame's.
                let why = if s.frame && idle_of(s) >= p.frame_idle_secs {
                    Some("idle Zabbix-frame session")
                } else if s.play_link.is_some() && idle_of(s) >= p.frame_idle_secs {
                    Some("idle display-link session")
                } else if s.play_link.is_none() && p.limits.idle_secs.is_some_and(|i| idle_of(s) >= i) {
                    Some("idle session")
                } else {
                    None
                };
                if let Some(why) = why {
                    taken.insert(h);
                    doomed.push((h.clone(), reap_of(s, why)));
                }
            }
        }
        if !dry_run && !doomed.is_empty() {
            {
                let mut map = self.map.write();
                for (h, _) in &doomed {
                    map.remove(h);
                }
            }
            self.save();
        }
        doomed.sort_by(|a, b| a.1.user.cmp(&b.1.user).then(b.1.idle_secs.cmp(&a.1.idle_secs)));
        doomed.into_iter().map(|(_, r)| r).collect()
    }

    /// Whether the session still exists, for the event stream's periodic re-check (it ends on
    /// sign-out, an admin's change, or its limits). Not a use: an open stream on a tab nobody
    /// touches does not keep the session from going idle.
    pub fn peek(&self, token: &str) -> Option<Session> {
        self.live_at(token, now()).map(|(_, s)| s)
    }

    pub fn end(&self, token: &str) {
        if self.map.write().remove(&token_hash(token)).is_some() {
            self.save();
        }
    }

    /// The forced change is over for any session this account already holds.
    ///
    /// Needed because a session caches the flag it was created with: without this the
    /// operator changes their password, the account is updated, and the session they are
    /// sitting in is still locked to the change-password screen.
    pub fn clear_must_change(&self, user: &str) {
        for s in self.map.write().values_mut() {
            if s.user.eq_ignore_ascii_case(user) {
                s.must_change = false;
            }
        }
        self.save();
    }

    /// Rewrite the role and scope of every live session for one account. Used when Zabbix
    /// has just said something new about them: the change applies to the tab they already
    /// have open, not only to the next one.
    pub fn refresh_for(&self, user: &str, role: Role, scope: Option<Vec<String>>) {
        let mut changed = false;
        for s in self.map.write().values_mut() {
            if s.user.eq_ignore_ascii_case(user) && (s.role != role || s.scope != scope) {
                s.role = role;
                s.scope = scope.clone();
                changed = true;
            }
        }
        if changed {
            self.save();
        }
    }

    /// Every session for one account, gone. Used when an account is removed, disabled or
    /// demoted — otherwise the change does not take effect until they happen to log out.
    /// Every session of `user` but the one behind `keep` (the person changing their own
    /// password stays at the screen they are on; anywhere else they were signed in ends).
    pub fn end_all_for_except(&self, user: &str, keep: Option<&str>) {
        let keep = keep.filter(|t| !t.is_empty()).map(token_hash);
        let before = self.map.read().len();
        self.map.write().retain(|h, s| !s.user.eq_ignore_ascii_case(user) || keep.as_ref() == Some(h));
        if self.map.read().len() != before {
            self.save();
        }
    }

    /// The forced change is over for this one session (the one that made it).
    pub fn clear_must_change_of(&self, token: &str) {
        if token.is_empty() {
            return;
        }
        let h = token_hash(token);
        let changed = self.map.write().get_mut(&h).is_some_and(|s| std::mem::replace(&mut s.must_change, false));
        if changed {
            self.save();
        }
    }

    pub fn end_all_for(&self, user: &str) {
        let before = self.map.read().len();
        self.map.write().retain(|_, s| !s.user.eq_ignore_ascii_case(user));
        if self.map.read().len() != before {
            self.save();
        }
    }

    pub fn count(&self) -> usize {
        self.map.read().len()
    }
}

/* --------------------------------- api tokens --------------------------------- */

/// A token for something that is not a person: Zabbix polling the automation state, or a
/// script. Hosted only — the desktop app has no socket to offer.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ApiToken {
    pub id: String,
    pub name: String,
    pub role: Role,
    /// SHA-256 of the secret, hex. The secret itself is shown once and never stored.
    hash: String,
    #[serde(default)]
    pub created_at: u64,
    #[serde(default)]
    pub last_used: Option<u64>,
    #[serde(default)]
    pub expires_at: Option<u64>,
}

impl ApiToken {
    pub fn public(&self) -> serde_json::Value {
        serde_json::json!({
            "id": self.id,
            "name": self.name,
            "role": self.role.as_str(),
            "createdAt": self.created_at,
            "lastUsed": self.last_used,
            "expiresAt": self.expires_at,
        })
    }
    pub fn expired(&self) -> bool {
        self.expires_at.is_some_and(|e| now() >= e)
    }
}

/// The prefix makes a leaked token recognisable in a log or a paste, so it can be
/// revoked without anyone having to work out what it is.
pub const TOKEN_PREFIX: &str = "elasticpro_";

pub(crate) fn token_hash(secret: &str) -> String {
    hex::encode(Sha256::digest(secret.as_bytes()))
}

/// An API token's lifetime when its maker names none (SOC 2: no credential lives for ever).
pub const TOKEN_DEFAULT_DAYS: u32 = 90;
/// The longest an API token may be made for, unless `ELASTICPRO_TOKEN_MAX_DAYS` says otherwise.
pub const TOKEN_MAX_DAYS_DEFAULT: u32 = 365;
/// Tokens and display links expiring within this many days are flagged on the page.
pub const EXPIRY_WARN_DAYS: u64 = 14;

/// `ELASTICPRO_TOKEN_MAX_DAYS` (1-3650), else 365.
pub fn token_max_days_from_lookup(get: impl Fn(&str) -> Option<String>) -> u32 {
    match get("ELASTICPRO_TOKEN_MAX_DAYS").map(|v| v.trim().to_string()).filter(|v| !v.is_empty()) {
        None => TOKEN_MAX_DAYS_DEFAULT,
        Some(v) => match v.parse::<u32>() {
            Ok(n) if (1..=3650).contains(&n) => n,
            _ => {
                tracing::warn!(setting = "ELASTICPRO_TOKEN_MAX_DAYS", value = %v, "ignored: out of range (1-3650); {TOKEN_MAX_DAYS_DEFAULT} applies");
                TOKEN_MAX_DAYS_DEFAULT
            }
        },
    }
}

pub struct TokenStore {
    path: Option<PathBuf>,
    tokens: RwLock<Vec<ApiToken>>,
    /// The longest a new token may live, in days (`token_max_days_from_lookup`).
    max_days: std::sync::atomic::AtomicU32,
}

impl TokenStore {
    pub fn open(path: Option<PathBuf>) -> TokenStore {
        let tokens = path
            .as_ref()
            .and_then(|p| std::fs::read_to_string(p).ok())
            .and_then(|s| serde_json::from_str::<Vec<ApiToken>>(&s).ok())
            .unwrap_or_default();
        TokenStore { path, tokens: RwLock::new(tokens), max_days: std::sync::atomic::AtomicU32::new(TOKEN_MAX_DAYS_DEFAULT) }
    }

    /// The longest a new token may live, in days.
    pub fn max_days(&self) -> u32 {
        self.max_days.load(Ordering::Relaxed)
    }

    pub fn set_max_days(&self, d: u32) {
        self.max_days.store(d.clamp(1, 3650), Ordering::Relaxed);
    }

    /// The lifetime a new token gets: what was asked for, else `TOKEN_DEFAULT_DAYS` (held to
    /// the maximum). Never "no expiry"; more than the maximum, 0, or not a number is refused.
    pub fn ttl_for(&self, requested: Option<&serde_json::Value>) -> Result<u32, AuthError> {
        let max = self.max_days();
        match requested {
            None | Some(serde_json::Value::Null) => Ok(TOKEN_DEFAULT_DAYS.min(max)),
            Some(v) => match v.as_u64() {
                Some(d) if (1..=u64::from(max)).contains(&d) => Ok(d as u32),
                _ => Err(AuthError::Weak(format!(
                    "expiresDays: a number of days from 1 to {max} (ELASTICPRO_TOKEN_MAX_DAYS); a token cannot be made without an expiry"))),
            },
        }
    }

    fn save(&self) -> Result<(), AuthError> {
        let Some(p) = &self.path else { return Ok(()) };
        let body = serde_json::to_string_pretty(&*self.tokens.read())
            .map_err(|e| AuthError::Io(e.to_string()))?;
        if let Some(dir) = p.parent() {
            let _ = std::fs::create_dir_all(dir);
        }
        crate::cluster_secrets::write_private(p, body.as_bytes())
            .map_err(|e| AuthError::Io(format!("cannot write {}: {e}", p.display())))
    }

    pub fn list(&self) -> Vec<ApiToken> {
        self.tokens.read().clone()
    }

    /// Returns the secret. It is not stored and cannot be shown again.
    pub fn create(&self, name: &str, role: Role, ttl_days: Option<u32>) -> Result<String, AuthError> {
        let name = name.trim();
        if name.is_empty() {
            return Err(AuthError::Weak("the token needs a name, so it can be recognised later".into()));
        }
        let secret = format!("{TOKEN_PREFIX}{}", random_hex(32));
        let t = ApiToken {
            id: random_hex(8),
            name: name.to_string(),
            role,
            hash: token_hash(&secret),
            created_at: now(),
            last_used: None,
            expires_at: ttl_days.map(|d| now() + u64::from(d) * 86400),
        };
        self.tokens.write().push(t);
        self.save()?;
        Ok(secret)
    }

    pub fn revoke(&self, id: &str) -> Result<(), AuthError> {
        {
            let mut list = self.tokens.write();
            let Some(i) = list.iter().position(|t| t.id == id) else {
                return Err(AuthError::NotFound(id.to_string()));
            };
            list.remove(i);
        }
        self.save()
    }

    /// Housekeeping: delete the tokens that expired more than `grace_secs` ago. An expired
    /// token is already refused; this only stops the list growing. A token with no expiry is
    /// never touched. Returns what went (or would, on a dry run).
    pub fn sweep_expired(&self, at: u64, grace_secs: u64, dry_run: bool) -> Result<Vec<ApiToken>, AuthError> {
        let gone = |t: &ApiToken| t.expires_at.is_some_and(|e| at >= e.saturating_add(grace_secs));
        let out: Vec<ApiToken> = self.tokens.read().iter().filter(|t| gone(t)).cloned().collect();
        if out.is_empty() || dry_run {
            return Ok(out);
        }
        self.tokens.write().retain(|t| !gone(t));
        self.save()?;
        Ok(out)
    }

    /// The role this secret carries, if it is a live token. Records the use.
    pub fn verify(&self, secret: &str) -> Option<Role> {
        let want = token_hash(secret);
        let mut list = self.tokens.write();
        let t = list.iter_mut().find(|t| ct_eq(t.hash.as_bytes(), want.as_bytes()))?;
        if t.expired() {
            return None;
        }
        t.last_used = Some(now());
        let role = t.role;
        drop(list);
        let _ = self.save();
        Some(role)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn store() -> UserStore {
        // 1 round: these tests are about the logic, not the cost of the KDF.
        UserStore::open_with_rounds(None, 1)
    }

    #[test]
    fn portable_has_no_accounts_and_no_tokens() {
        assert!(!Edition::Portable.uses_accounts());
        assert!(!Edition::Portable.uses_api_tokens());
        assert!(Edition::Installed.uses_accounts());
        assert!(
            !Edition::Installed.uses_api_tokens(),
            "the desktop app has no socket to serve an API on"
        );
        assert!(Edition::Hosted.uses_accounts() && Edition::Hosted.uses_api_tokens());
        // Only a daemon schedules. A portable copy carried to another machine must not
        // start measuring clusters on its own.
        assert!(Edition::Hosted.schedules());
        assert!(!Edition::Portable.schedules() && !Edition::Installed.schedules());
    }

    #[test]
    fn a_password_round_trips_and_a_wrong_one_does_not() {
        let s = store();
        s.add("alice", "correct-horse-staple", Role::Admin).unwrap();
        assert_eq!(s.verify("alice", "correct-horse-staple").unwrap().role, Role::Admin);
        assert_eq!(s.verify("alice", "wrong").unwrap_err(), AuthError::BadCredentials);
        // A name that does not exist fails the same way, saying nothing about who exists.
        assert_eq!(s.verify("mallory", "anything").unwrap_err(), AuthError::BadCredentials);
    }

    #[test]
    fn names_are_case_insensitive_but_a_duplicate_is_refused() {
        let s = store();
        s.add("Alice", "correct-horse-staple", Role::User).unwrap();
        assert!(s.verify("alice", "correct-horse-staple").is_ok());
        assert_eq!(s.add("ALICE", "another-one-x-ray", Role::User).unwrap_err(), AuthError::Exists("ALICE".into()));
    }

    #[test]
    fn a_short_password_is_refused() {
        let s = store();
        assert!(matches!(s.add("bob", "short", Role::User), Err(AuthError::Weak(_))));
    }

    #[test]
    fn a_disabled_account_cannot_log_in() {
        let s = store();
        s.add("root", "correct-horse-staple", Role::Admin).unwrap();
        s.add("bob", "correct-horse-staple", Role::User).unwrap();
        s.set_disabled("bob", true).unwrap();
        // Blocked is said only to the right password; a wrong one hears the ordinary "do not
        // match", so a guess cannot learn that the name exists and is blocked.
        assert_eq!(s.verify("bob", "correct-horse-staple").unwrap_err(), AuthError::Blocked);
        assert_eq!(s.verify("bob", "wrong-horse!").unwrap_err(), AuthError::BadCredentials);
        assert!(s.is_blocked("BOB"));
    }

    #[test]
    fn wrong_passwords_lock_an_account_and_an_admin_unlocks_it() {
        let s = store();
        s.add("root", "correct-horse-staple", Role::Admin).unwrap();
        s.add("bob", "correct-horse-staple", Role::User).unwrap();
        for _ in 0..LOCK_AFTER {
            assert_eq!(s.verify("bob", "wrong-horse!").unwrap_err(), AuthError::BadCredentials);
        }
        // Now every password is refused the same way, the right one included, and the same
        // way as a wrong password to an unlocked account: the lock is no oracle.
        assert_eq!(s.verify("bob", "correct-horse-staple").unwrap_err(), AuthError::BadCredentials);
        assert_eq!(s.verify("bob", "wrong-horse!").unwrap_err(), AuthError::BadCredentials);
        let bob = s.list().into_iter().find(|a| a.name == "bob").unwrap();
        assert_eq!(bob.failed_logins, LOCK_AFTER);
        assert!(bob.locked_until.is_some() && bob.public()["lockedUntil"].is_u64());
        s.set_locked("bob", false).unwrap();
        let ok = s.verify("bob", "correct-horse-staple").unwrap();
        assert_eq!(ok.failed_logins, 0);
        assert!(ok.last_login.is_some());
    }

    #[test]
    fn the_last_admin_is_slowed_not_locked_and_failures_are_not_written_down() {
        let dir = scratch();
        let path = dir.join("users.json");
        let s = UserStore::open_with_rounds(Some(path.clone()), 1);
        s.add("root", "correct-horse-staple", Role::Admin).unwrap();
        let before = std::fs::read_to_string(&path).unwrap();
        for _ in 0..LOCK_AFTER {
            assert_eq!(s.verify("root", "wrong-horse!").unwrap_err(), AuthError::BadCredentials);
        }
        assert_eq!(s.verify("root", "wrong-horse!").unwrap_err(), AuthError::Throttled(ADMIN_THROTTLE_SECS));
        assert_eq!(std::fs::read_to_string(&path).unwrap(), before, "a failure touches memory only");
        // Not locked, but slowed: inside the window even the right password waits its turn.
        assert_eq!(s.verify("root", "correct-horse-staple").unwrap_err(), AuthError::Throttled(ADMIN_THROTTLE_SECS));
        assert!(!s.list()[0].is_locked(now()), "the only admin is never locked");
        // After the window, the right password opens it.
        s.accounts.write()[0].last_failed = Some(now() - ADMIN_THROTTLE_SECS);
        assert!(s.verify("root", "correct-horse-staple").is_ok());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn an_admin_lock_holds_until_unlocked_and_the_last_admin_cannot_be_locked() {
        let s = store();
        s.add("root", "correct-horse-staple", Role::Admin).unwrap();
        s.add("bob", "correct-horse-staple", Role::User).unwrap();
        s.set_locked("bob", true).unwrap();
        assert_eq!(s.verify("bob", "correct-horse-staple").unwrap_err(), AuthError::Locked);
        assert_eq!(s.set_locked("root", true), Err(AuthError::LastAdmin));
        s.set_locked("bob", false).unwrap();
        assert!(s.verify("bob", "correct-horse-staple").is_ok());
    }

    #[test]
    fn sign_ins_are_logged_newest_first_with_their_code_and_never_a_password() {
        let s = store();
        s.record_login("bob", "password", Err(&AuthError::BadCredentials));
        s.record_login("bob", "password", Ok(()));
        let log = s.logins();
        assert!(log[0].ok && log[0].code.is_empty());
        assert_eq!((log[1].kind.as_str(), log[1].code.as_str()), ("bad_credentials", "EP-102"));
        let long = "x".repeat(200);
        s.record_login(&long, "zabbix", Ok(()));
        assert_eq!(s.logins()[0].name.len(), 64);
        for _ in 0..LOGIN_LOG_LEN + 5 {
            s.record_login("y", "password", Ok(()));
        }
        assert_eq!(s.logins().len(), LOGIN_LOG_LEN);
    }

    #[test]
    fn a_role_set_here_on_a_zabbix_account_is_pinned_and_survives_its_sign_ins() {
        let dir = std::env::temp_dir().join(format!("ep-pin-{}-{}", std::process::id(), now()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("users.json");
        let s = UserStore::open_with_rounds(Some(file.clone()), 1);
        s.add("root", "correct-horse-staple", Role::Admin).unwrap();
        let a = s.upsert_external("ada@zabbix", "zabbix", Role::Operator, None).unwrap();
        assert!(!a.role_pinned, "a sign-in alone pins nothing");
        // Zabbix still decides while nobody here has.
        assert_eq!(s.upsert_external("ada@zabbix", "zabbix", Role::User, None).unwrap().role, Role::User);
        s.set_role("ada@zabbix", Role::Admin).unwrap();
        let pinned = s.list().into_iter().find(|a| a.name == "ada@zabbix").unwrap();
        assert!(pinned.role_pinned && pinned.role == Role::Admin);
        assert_eq!(pinned.public()["rolePinned"], serde_json::json!(true));
        // The next sign-in says Operator; the admin's choice stands, the scope still follows.
        let after = s.upsert_external("ada@zabbix", "zabbix", Role::Operator, Some(vec!["ES a".into()])).unwrap();
        assert_eq!((after.role, after.role_pinned), (Role::Admin, true));
        assert_eq!(after.scope, Some(vec!["ES a".to_string()]));
        // And it is written down, not just held in memory.
        let reread = UserStore::open_with_rounds(Some(file), 1);
        assert!(reread.list().into_iter().find(|a| a.name == "ada@zabbix").unwrap().role_pinned);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_local_accounts_role_change_pins_nothing() {
        let s = store();
        s.add("root", "correct-horse-staple", Role::Admin).unwrap();
        s.add("bob", "correct-horse-staple", Role::User).unwrap();
        s.set_role("bob", Role::Operator).unwrap();
        let bob = s.list().into_iter().find(|a| a.name == "bob").unwrap();
        assert!(!bob.role_pinned);
        assert!(matches!(s.unpin_role("bob"), Err(AuthError::Weak(_))), "a local account has nothing to follow");
        assert_eq!(s.unpin_role("nobody"), Err(AuthError::NotFound("nobody".into())));
    }

    #[test]
    fn unpinning_hands_the_role_back_to_zabbix_at_the_next_sign_in() {
        let s = store();
        s.add("root", "correct-horse-staple", Role::Admin).unwrap();
        s.upsert_external("ada@zabbix", "zabbix", Role::Operator, None).unwrap();
        s.set_role("ada@zabbix", Role::Admin).unwrap();
        s.unpin_role("ada@zabbix").unwrap();
        let now = s.list().into_iter().find(|a| a.name == "ada@zabbix").unwrap();
        assert_eq!((now.role, now.role_pinned), (Role::Admin, false), "nothing changes until they sign in");
        assert_eq!(s.upsert_external("ada@zabbix", "zabbix", Role::Operator, None).unwrap().role, Role::Operator);
        // Unpinning what is not pinned is not an error.
        assert!(s.unpin_role("ada@zabbix").is_ok());
    }

    #[test]
    fn no_access_set_by_hand_refuses_the_sign_in_and_is_lifted_by_reset_or_a_real_role() {
        let s = store();
        s.add("root", "correct-horse-staple", Role::Admin).unwrap();
        s.upsert_external("ada@zabbix", "zabbix", Role::Operator, None).unwrap();
        s.set_no_access("ada@zabbix").unwrap();
        let a = s.list().into_iter().find(|a| a.name == "ada@zabbix").unwrap();
        assert!(a.no_access && a.role_pinned, "No access is a pin");
        assert_eq!((a.role, a.role_in_force()), (Role::Operator, "none"), "the last role stays underneath; in force is none");
        assert_eq!(a.public()["roleInForce"], serde_json::json!("none"));
        assert_eq!(a.public()["noAccess"], serde_json::json!(true));
        // Zabbix says Super admin: refused all the same, and what Zabbix said is still recorded.
        let facts = ZabbixFacts { user_type: 3, role: Some("Super admin role".into()), groups: vec![crate::zbx_sso::GroupRef::named("NOC")], at: 5 };
        assert_eq!(s.upsert_external_with("ada@zabbix", "zabbix", Role::Admin, None, Some(facts.clone())).err(), Some(AuthError::NoAccess));
        let a = s.list().into_iter().find(|a| a.name == "ada@zabbix").unwrap();
        assert_eq!(a.zabbix, Some(facts));
        assert_eq!((a.role, a.no_access), (Role::Operator, true), "the refused sign-in changed nothing else");
        assert_eq!(s.refused("ada@zabbix"), Some(AuthError::NoAccess), "and every request from an open session is refused");
        assert_eq!(s.refused("root"), None);
        assert_eq!(AuthError::NoAccess.kind(), "no_access");
        // Reset lifts it: the next sign-in follows Zabbix again.
        s.unpin_role("ada@zabbix").unwrap();
        let a = s.list().into_iter().find(|a| a.name == "ada@zabbix").unwrap();
        assert!(!a.no_access && !a.role_pinned);
        assert_eq!(s.upsert_external("ada@zabbix", "zabbix", Role::User, None).unwrap().role, Role::User);
        // A real role set by hand replaces No access.
        s.set_no_access("ada@zabbix").unwrap();
        s.set_role("ada@zabbix", Role::Guest).unwrap();
        let a = s.list().into_iter().find(|a| a.name == "ada@zabbix").unwrap();
        assert_eq!((a.no_access, a.role_pinned, a.role), (false, true, Role::Guest));
        // A local account is blocked, not set to No access.
        s.add("bob", "correct-horse-staple", Role::User).unwrap();
        assert!(matches!(s.set_no_access("bob"), Err(AuthError::Weak(_))));
        assert_eq!(s.set_no_access("nobody"), Err(AuthError::NotFound("nobody".into())));
    }

    #[test]
    fn the_last_admin_able_to_sign_in_cannot_be_set_to_no_access() {
        let s = store();
        s.upsert_external("ada@zabbix", "zabbix", Role::Admin, None).unwrap();
        assert_eq!(s.set_no_access("ada@zabbix"), Err(AuthError::LastAdmin));
        // A second admin who is blocked, locked or already without access does not count.
        s.upsert_external("bob@zabbix", "zabbix", Role::Admin, None).unwrap();
        s.set_locked("bob@zabbix", true).unwrap();
        assert_eq!(s.set_no_access("ada@zabbix"), Err(AuthError::LastAdmin), "a locked admin cannot sign in");
        s.set_locked("bob@zabbix", false).unwrap();
        s.set_no_access("bob@zabbix").unwrap();
        assert_eq!(s.set_no_access("ada@zabbix"), Err(AuthError::LastAdmin), "nor one set to No access");
        assert_eq!(s.count_admins(), 1);
        // Nor demoted, blocked, locked or handed back while bob is out.
        assert_eq!(s.set_role("ada@zabbix", Role::User), Err(AuthError::LastAdmin));
        assert_eq!(s.set_disabled("ada@zabbix", true), Err(AuthError::LastAdmin));
        assert_eq!(s.set_locked("ada@zabbix", true), Err(AuthError::LastAdmin));
        // Lifting bob's pin is allowed (it adds an admin), after which ada may go.
        s.unpin_role("bob@zabbix").unwrap();
        assert_eq!(s.count_admins(), 2);
        s.set_no_access("ada@zabbix").unwrap();
    }

    #[test]
    fn the_last_admin_cannot_be_handed_back_to_zabbix() {
        // Its next sign-in could demote it, leaving nobody able to administer.
        let s = store();
        s.upsert_external("ada@zabbix", "zabbix", Role::Operator, None).unwrap();
        s.set_role("ada@zabbix", Role::Admin).unwrap();
        assert_eq!(s.unpin_role("ada@zabbix"), Err(AuthError::LastAdmin));
        assert_eq!(s.set_role("ada@zabbix", Role::Operator), Err(AuthError::LastAdmin), "nor demoted here");
        s.add("root", "correct-horse-staple", Role::Admin).unwrap();
        assert!(s.unpin_role("ada@zabbix").is_ok(), "with a second admin it no longer carries the install");
    }

    #[test]
    fn unpinning_is_an_admins_message() {
        assert_eq!(required_role("USER_UNPIN_ROLE"), Some(Role::Admin));
    }

    #[test]
    fn the_last_admin_cannot_be_removed_demoted_or_disabled() {
        let s = store();
        s.add("root", "correct-horse-staple", Role::Admin).unwrap();
        s.add("bob", "correct-horse-staple", Role::User).unwrap();
        assert_eq!(s.remove("root").unwrap_err(), AuthError::LastAdmin);
        assert_eq!(s.set_role("root", Role::User).unwrap_err(), AuthError::LastAdmin);
        assert_eq!(s.set_disabled("root", true).unwrap_err(), AuthError::LastAdmin);
        // With a second admin, the first is no longer load-bearing.
        s.set_role("bob", Role::Admin).unwrap();
        assert!(s.remove("root").is_ok());
    }

    #[test]
    fn a_changed_password_invalidates_the_old_one() {
        let s = store();
        s.add("alice", "correct-horse-staple", Role::User).unwrap();
        s.set_password("alice", "plum-orchard-violet-47").unwrap();
        assert_eq!(s.verify("alice", "correct-horse-staple").unwrap_err(), AuthError::BadCredentials);
        assert!(s.verify("alice", "plum-orchard-violet-47").is_ok());
    }

    #[test]
    fn accounts_survive_a_reopen_and_the_hash_is_not_the_password() {
        let dir = std::env::temp_dir().join(format!("elasticpro-auth-{}", random_hex(8)));
        let path = dir.join("users.json");
        {
            let s = UserStore::open_with_rounds(Some(path.clone()), 1);
            s.add("alice", "correct-horse-staple", Role::Admin).unwrap();
        }
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("correct-horse-staple"), "the password must not be in the file: {raw}");
        let s2 = UserStore::open_with_rounds(Some(path.clone()), 1);
        assert_eq!(s2.verify("alice", "correct-horse-staple").unwrap().role, Role::Admin);
        assert!(!s2.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /* ------------------------------ the first account ----------------------------- */

    fn scratch() -> PathBuf {
        let d = std::env::temp_dir().join(format!("elasticpro-seed-{}", random_hex(8)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn a_fresh_store_opens_with_the_shipped_account_and_is_seeded_once() {
        let a = store();
        let seeded = seed_first_account(&a, None, FirstSeed::DefaultForTests).unwrap();
        assert!(!seeded.from_override && seeded.override_error.is_none());
        let acct = a.verify(DEFAULT_USER, DEFAULT_PASSWORD).unwrap();
        assert!(acct.role == Role::Admin && !acct.must_change, "usable at once, not fenced");
        assert!(a.default_unchanged());
        assert_eq!(a.verify(DEFAULT_USER, "loginme").unwrap_err(), AuthError::BadCredentials);
        // Only ever the first account: a store with accounts is left alone.
        assert!(seed_first_account(&a, None, FirstSeed::Refuse).is_none());
        assert_eq!(a.list().len(), 1);
        // The shipped password is below the minimum on purpose, so it cannot be chosen
        // again once replaced.
        assert!(DEFAULT_PASSWORD.chars().count() < MIN_PASSWORD);
        assert!(matches!(a.set_password(DEFAULT_USER, DEFAULT_PASSWORD), Err(AuthError::Weak(_))));
        a.set_password(DEFAULT_USER, "a-real-password-now").unwrap();
        assert!(!a.default_unchanged());
        assert_eq!(a.verify(DEFAULT_USER, DEFAULT_PASSWORD).unwrap_err(), AuthError::BadCredentials);
    }

    #[test]
    fn an_operator_file_sets_the_first_password_instead() {
        let dir = scratch();
        let over = dir.join("pw");
        std::fs::write(&over, "operator-chosen-pass\n").unwrap();
        let s = store();
        let seeded = seed_first_account(&s, Some(&over), FirstSeed::Refuse).unwrap();
        assert!(seeded.from_override && seeded.override_error.is_none());
        assert!(!s.verify(DEFAULT_USER, "operator-chosen-pass").unwrap().must_change);
        assert!(s.verify(DEFAULT_USER, DEFAULT_PASSWORD).is_err(), "the shipped password must not also open it");
        assert!(!s.default_unchanged());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_unusable_operator_file_makes_no_account_and_never_the_shipped_password() {
        let dir = scratch();
        let short = dir.join("short");
        std::fs::write(&short, "short\n").unwrap();
        let empty = dir.join("empty");
        std::fs::write(&empty, "").unwrap();
        let missing = dir.join("missing");
        assert!(matches!(read_initial_password_file(&short), Err(AuthError::Weak(_))));
        for (file, why) in [(&short, "at least"), (&empty, "at least"), (&missing, "cannot read")] {
            let s = store();
            let seeded = seed_first_account(&s, Some(file), FirstSeed::DefaultForTests).unwrap();
            assert!(!seeded.from_override);
            assert!(seeded.override_error.as_deref().unwrap().contains(why), "{file:?}: {:?}", seeded.override_error);
            assert!(s.is_empty(), "{file:?}: nothing is made — the core refuses to start instead");
            assert!(s.verify(DEFAULT_USER, DEFAULT_PASSWORD).is_err(), "{file:?}: never the shipped password");
        }
        // A store that already has accounts never reads the file: an unusable one is no reason
        // to stop an install that is past its first start.
        let s = store();
        seed_first_account(&s, None, FirstSeed::DefaultForTests).unwrap();
        assert!(seed_first_account(&s, Some(&missing), FirstSeed::Refuse).is_none());
        // A common password is no better than a short one.
        let common = dir.join("common");
        std::fs::write(&common, "Password12345678!\n").unwrap();
        let s = store();
        let seeded = seed_first_account(&s, Some(&common), FirstSeed::Refuse).unwrap();
        assert!(seeded.override_error.as_deref().unwrap().contains("too common"), "{:?}", seeded.override_error);
        assert!(s.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_hosted_store_with_no_file_makes_nothing_and_a_throwaway_one_is_fenced() {
        // The hosted binary's default: no file, no account, and the caller refuses to start.
        let s = store();
        let seeded = seed_first_account(&s, None, FirstSeed::Refuse).unwrap();
        assert!(seeded.refused && !seeded.fenced && seeded.override_error.is_none());
        assert!(s.is_empty(), "never the public default");
        assert!(s.verify(DEFAULT_USER, DEFAULT_PASSWORD).is_err());
        // ELASTICPRO_INSECURE_DEFAULT_ADMIN: the default, but it can only be replaced.
        let s = store();
        let seeded = seed_first_account(&s, None, FirstSeed::DefaultMustChange).unwrap();
        assert!(seeded.fenced && !seeded.refused);
        assert!(s.verify(DEFAULT_USER, DEFAULT_PASSWORD).unwrap().must_change, "fenced to a password change");
        assert!(FirstSeed::Refuse.fences_default() && FirstSeed::DefaultMustChange.fences_default() && !FirstSeed::DefaultForTests.fences_default());
    }

    #[test]
    fn an_older_install_still_on_the_default_is_fenced_once_and_a_changed_one_is_left_alone() {
        let s = store();
        seed_first_account(&s, None, FirstSeed::DefaultForTests).unwrap();
        assert!(!s.verify(DEFAULT_USER, DEFAULT_PASSWORD).unwrap().must_change);
        assert!(s.fence_default(), "fenced now");
        assert!(!s.fence_default(), "already fenced: nothing to do");
        assert!(s.verify(DEFAULT_USER, DEFAULT_PASSWORD).unwrap().must_change);
        s.set_password(DEFAULT_USER, "a-real-password-now").unwrap();
        assert!(!s.fence_default() && !s.verify(DEFAULT_USER, "a-real-password-now").unwrap().must_change);
    }

    #[test]
    fn a_new_password_is_fourteen_characters_and_not_a_common_one() {
        let s = store();
        assert_eq!(MIN_PASSWORD, 14);
        assert!(matches!(s.add("bob", "thirteen-char", Role::User), Err(AuthError::Weak(_))), "13 characters");
        s.add("bob", "fourteen-chars", Role::User).unwrap();
        for weak in ["passwordpassword", "Password12345678!", "P@ssw0rd2026!!!!", "qwertyuiopasdfgh", "12345678901234",
                     "aaaaaaaaaaaaaaaa", "abcabcabcabcabc", "iloveyou1234567", "Elastic2026-2026", "ZABBIX-zabbix-1!",
                     "correcthorsebatterystaple"] {
            assert!(is_common_password(weak), "{weak} should be refused");
            assert!(matches!(s.set_password("bob", weak), Err(AuthError::Weak(_))), "{weak}");
        }
        for fine in ["operator-picked-password", "correct-horse-battery", "Tr0ub4dor&3-river-lamp", "hc-user-pw-0123456",
                     "83920174659203"] {
            assert!(!is_common_password(fine), "{fine} should be allowed");
        }
        assert!(is_common_password(DEFAULT_PASSWORD), "the shipped default is on the list");
        assert!(common_passwords().len() >= 1000, "about a thousand entries: {}", common_passwords().len());
        // A longer minimum from the environment; a lower one is not possible.
        let p = PasswordPolicy::from_lookup(|k| (k == "ELASTICPRO_PASSWORD_MIN_LENGTH").then(|| "20".to_string()));
        assert_eq!(p.min_len, 20);
        assert_eq!(PasswordPolicy::from_lookup(|k| (k == "ELASTICPRO_PASSWORD_MIN_LENGTH").then(|| "8".to_string())).min_len, 14);
        s.set_policy(p);
        assert!(matches!(s.set_password("bob", "nineteen-chars-ok!"), Err(AuthError::Weak(_))));
        // Existing passwords are not re-checked: bob still signs in with his 14-character one.
        assert!(s.verify("bob", "fourteen-chars").is_ok());
    }

    #[test]
    fn password_history_refuses_the_last_ones_and_max_age_fences_at_sign_in() {
        let s = store();
        s.add("bob", "first-password-1", Role::User).unwrap();
        // Off by default: the same password again is allowed.
        s.set_password("bob", "first-password-1").unwrap();
        s.set_policy(PasswordPolicy { history: 3, ..PasswordPolicy::default() });
        s.set_password("bob", "second-password-2").unwrap();
        assert!(matches!(s.set_password("bob", "second-password-2"), Err(AuthError::Weak(m)) if m.contains("used recently")), "the current one");
        assert!(matches!(s.set_password("bob", "first-password-1"), Err(AuthError::Weak(_))), "the one before");
        s.set_password("bob", "third-password-3").unwrap();
        s.set_password("bob", "fourth-password-4").unwrap();
        // Three remembered (current included): the first is out of the window now.
        s.set_password("bob", "first-password-1").unwrap();
        let raw = serde_json::to_string(&s.list()).unwrap();
        assert!(!raw.contains("password-"), "only hashes are kept");
        // Max age: a password older than the limit signs in fenced.
        s.set_policy(PasswordPolicy { max_age_days: 90, ..PasswordPolicy::default() });
        assert!(!s.verify("bob", "first-password-1").unwrap().must_change);
        s.accounts.write().iter_mut().for_each(|a| a.password_set_at = now() - 91 * 86_400);
        assert!(s.verify("bob", "first-password-1").unwrap().must_change, "past 90 days: must change");
        s.set_password("bob", "fifth-password-5").unwrap();
        assert!(!s.verify("bob", "fifth-password-5").unwrap().must_change);
    }

    #[test]
    fn every_attempt_costs_a_full_hash_and_locked_or_blocked_is_said_only_to_the_right_password() {
        let s = UserStore::open_with_rounds(None, 2000);
        s.add("root", "correct-horse-staple", Role::Admin).unwrap();
        s.add("bob", "correct-horse-staple", Role::User).unwrap();
        s.set_disabled("bob", true).unwrap();
        assert_eq!(s.verify("bob", "wrong-password").unwrap_err(), AuthError::BadCredentials, "a blocked name is not confirmed");
        assert_eq!(s.verify("bob", "correct-horse-staple").unwrap_err(), AuthError::Blocked);
        s.set_disabled("bob", false).unwrap();
        s.set_locked("bob", true).unwrap();
        assert_eq!(s.verify("bob", "wrong-password").unwrap_err(), AuthError::BadCredentials);
        assert_eq!(s.verify("bob", "correct-horse-staple").unwrap_err(), AuthError::Locked);
        // An external account is hashed at full cost too (not its stored 1 round).
        s.upsert_external("ext@zabbix", "zabbix", Role::User, None).unwrap();
        let t = |n: &str| { let at = std::time::Instant::now(); let _ = s.verify(n, "whatever-password"); at.elapsed() };
        let (unknown, external) = (t("nobody-here"), t("ext@zabbix"));
        assert!(external * 4 >= unknown, "external {external:?} vs unknown {unknown:?}");
    }

    #[test]
    fn a_bearer_scheme_is_read_in_any_case_and_an_empty_or_doubled_one_is_refused() {
        let v = |xs: &[&str]| xs.iter().map(|x| x.to_string()).collect::<Vec<_>>();
        assert_eq!(bearer_of(&v(&[])), Ok(None));
        assert_eq!(bearer_of(&v(&["Bearer abc"])), Ok(Some("abc")));
        assert_eq!(bearer_of(&v(&["bearer abc"])), Ok(Some("abc")), "lower case is the same scheme");
        assert_eq!(bearer_of(&v(&["BEARER\tabc "])), Ok(Some("abc")));
        assert!(bearer_of(&v(&["Bearer"])).is_err() && bearer_of(&v(&["bearer   "])).is_err(), "no token: refused, not ignored");
        assert!(bearer_of(&v(&["Bearer a", "Bearer b"])).is_err(), "two: refused");
        assert!(bearer_of(&v(&["Basic a", "Bearer b"])).is_err());
        assert_eq!(bearer_of(&v(&["Basic YTpi"])), Ok(None), "another scheme is not a token");
        assert_eq!(bearer_of(&v(&["Bearerx abc"])), Ok(None));
    }

    #[test]
    fn with_single_sign_on_on_nobody_the_proxy_did_not_vouch_for_signs_in_or_uses_a_session() {
        for t in SESSION_OPENERS {
            assert_eq!(proxy_gate(true, false, t), ProxyGate::Refuse, "{t}");
            assert_eq!(proxy_gate(true, true, t), ProxyGate::Pass, "{t}");
            assert_eq!(proxy_gate(false, false, t), ProxyGate::Pass, "{t}: off, as before");
        }
        assert_eq!(proxy_gate(true, false, "USER_LIST"), ProxyGate::IgnoreSession);
        assert_eq!(proxy_gate(true, false, "PING"), ProxyGate::IgnoreSession);
        assert_eq!(proxy_gate(false, false, "USER_LIST"), ProxyGate::Pass);
    }

    #[test]
    fn the_groups_are_read_from_x_auth_groups_whatever_the_setting_names() {
        for v in ["X-Auth-Groups", "x-auth-groups", "X-Forwarded-Groups", "X-My-Groups"] {
            let id = IdentityConfig::from_lookup(|k| (k == "ELASTICPRO_PROXY_AUTH_GROUPS_HEADER").then(|| v.into()));
            assert_eq!(id.groups_header.as_deref(), Some("x-auth-groups"), "{v}");
        }
        assert_eq!(IdentityConfig::from_lookup(|_| None).groups_header, None, "unset: the older proxy mode");
    }

    #[test]
    fn an_identity_header_sent_twice_is_refused_not_guessed_at() {
        assert_eq!(one_header_value(&[]), Ok(None));
        assert_eq!(one_header_value(&["alice@corp"]), Ok(Some("alice@corp")));
        assert!(one_header_value(&["alice@corp", "Admin"]).is_err());
        assert!(one_header_value(&["", ""]).is_err(), "even two empty ones");
        let id = IdentityConfig::from_lookup(|k| (k == "ELASTICPRO_PROXY_AUTH_REVALIDATE_MINUTES").then(|| "0".to_string()));
        assert_eq!(id.proxy_stream_secs, 15 * 60, "out of range keeps the default");
        let id = IdentityConfig::from_lookup(|k| (k == "ELASTICPRO_PROXY_AUTH_REVALIDATE_MINUTES").then(|| "5".to_string()));
        assert_eq!(id.proxy_stream_secs, 300);
    }

    #[test]
    fn a_proxy_account_whose_groups_stop_mapping_is_marked_no_access_until_they_map_again() {
        let s = store();
        let (a, made) = s.proxy_account("dora@corp", Some(Role::Operator)).unwrap();
        assert!(made && a.role == Role::Operator);
        assert_eq!(s.proxy_account("dora@corp", None).unwrap_err(), AuthError::NoAccess);
        let d = s.list().into_iter().find(|a| a.name == "dora@corp").unwrap();
        assert!(d.no_access && !d.role_pinned, "kept on the account, unpinned");
        let (a, made) = s.proxy_account("dora@corp", Some(Role::User)).unwrap();
        assert!(!made && a.role == Role::User && !a.no_access, "a mapped request clears it");
    }

    #[test]
    fn a_self_service_change_keeps_only_the_session_that_made_it() {
        let a = account("erin", Role::User);
        let ss = Sessions::default();
        let (mine, other) = (ss.begin(&a), ss.begin(&a));
        ss.end_all_for_except("erin", Some(&mine));
        assert!(ss.resolve(&mine).is_some() && ss.resolve(&other).is_none());
        ss.end_all_for_except("erin", None);
        assert!(ss.resolve(&mine).is_none(), "no session to keep: all end");
    }

    #[test]
    fn proxy_accounts_are_made_with_the_mapped_role_and_never_take_a_local_name() {
        let s = store();
        s.add("root", "correct-horse-staple", Role::Admin).unwrap();
        let id = IdentityConfig::from_lookup(|k| match k {
            "ELASTICPRO_PROXY_AUTH_GROUPS_HEADER" => Some("X-Auth-Groups".into()),
            "ELASTICPRO_PROXY_AUTH_ROLE_MAP" => Some("es-admins=admin, noc=operator,bad=superuser".into()),
            _ => None,
        });
        assert_eq!(id.groups_header.as_deref(), Some("x-auth-groups"));
        assert_eq!(id.role_map.len(), 2, "an entry naming no role is dropped");
        assert_eq!(id.default_role, Some(Role::User), "least privilege: read-only");
        assert_eq!(id.role_for_groups(&IdentityConfig::parse_groups("staff, NOC")), Some(Role::Operator));
        assert_eq!(id.role_for_groups(&IdentityConfig::parse_groups("noc,es-admins")), Some(Role::Admin), "highest wins");
        assert_eq!(id.role_for_groups(&[]), Some(Role::User));
        let none = IdentityConfig::from_lookup(|k| (k == "ELASTICPRO_PROXY_AUTH_DEFAULT_ROLE").then(|| "none".into()));
        assert_eq!(none.role_for_groups(&[]), None);
        let wide = IdentityConfig::from_lookup(|k| (k == "ELASTICPRO_PROXY_AUTH_DEFAULT_ROLE").then(|| "admin".into()));
        assert_eq!(wide.default_role, Some(Role::User), "the default never widens to admin");
        // Made at first sight, then follows the groups; never a local account of the same name.
        let (a, made) = s.proxy_account("alice@corp", Some(Role::Operator)).unwrap();
        assert!(made && a.role == Role::Operator && a.source.as_deref() == Some(PROXY_SOURCE));
        let (a, made) = s.proxy_account("ALICE@corp", Some(Role::User)).unwrap();
        assert!(!made && a.role == Role::User);
        assert_eq!(s.proxy_account("root", Some(Role::Admin)).unwrap_err(), AuthError::Exists("root".into()));
        assert_eq!(s.proxy_account("nobody", None).unwrap_err(), AuthError::NoAccess);
        assert!(s.list().iter().all(|a| a.name != "nobody"), "no account for a person mapped to nothing");
        // A role pinned here sticks; a block is a block.
        s.set_role("alice@corp", Role::Guest).unwrap();
        assert_eq!(s.proxy_account("alice@corp", Some(Role::Admin)).unwrap().0.role, Role::Guest);
        s.set_disabled("alice@corp", true).unwrap();
        assert_eq!(s.proxy_account("alice@corp", Some(Role::Admin)).unwrap_err(), AuthError::Blocked);
        // No password opens it.
        assert_eq!(s.verify("alice@corp", "").unwrap_err(), AuthError::BadCredentials);
    }

    #[test]
    fn break_glass_is_for_local_accounts_and_local_login_parses() {
        let s = store();
        s.add("root", "correct-horse-staple", Role::Admin).unwrap();
        assert_eq!(s.break_glass_admins(), 0);
        s.set_break_glass("root", true).unwrap();
        assert_eq!(s.break_glass_admins(), 1);
        s.proxy_account("alice@corp", Some(Role::Admin)).unwrap();
        assert!(matches!(s.set_break_glass("alice@corp", true), Err(AuthError::Weak(_))));
        assert_eq!(IdentityConfig::from_lookup(|k| (k == "ELASTICPRO_LOCAL_LOGIN").then(|| "Break-Glass-Only".into())).local_login,
                   LocalLogin::BreakGlassOnly);
        assert_eq!(IdentityConfig::from_lookup(|k| (k == "ELASTICPRO_LOCAL_LOGIN").then(|| "off".into())).local_login, LocalLogin::On);
        assert_eq!(IdentityConfig::default().local_login, LocalLogin::On);
    }

    #[test]
    fn tokens_default_to_ninety_days_and_are_held_to_the_maximum() {
        let t = TokenStore::open(None);
        assert_eq!(t.ttl_for(None).unwrap(), 90);
        assert_eq!(t.ttl_for(Some(&serde_json::Value::Null)).unwrap(), 90);
        assert_eq!(t.ttl_for(Some(&serde_json::json!(30))).unwrap(), 30);
        assert!(t.ttl_for(Some(&serde_json::json!(366))).is_err(), "past the 365-day default maximum");
        assert!(t.ttl_for(Some(&serde_json::json!(0))).is_err() && t.ttl_for(Some(&serde_json::json!("never"))).is_err());
        assert!(t.ttl_for(Some(&serde_json::json!(u64::MAX))).is_err(), "no wrap-around");
        t.set_max_days(30);
        assert_eq!(t.ttl_for(None).unwrap(), 30, "the default is held to a lower maximum");
        assert_eq!(token_max_days_from_lookup(|_| None), 365);
        assert_eq!(token_max_days_from_lookup(|k| (k == "ELASTICPRO_TOKEN_MAX_DAYS").then(|| "120".into())), 120);
        assert_eq!(token_max_days_from_lookup(|k| (k == "ELASTICPRO_TOKEN_MAX_DAYS").then(|| "0".into())), 365);
    }

    #[test]
    fn a_failed_session_write_is_not_marked_saved() {
        let dir = scratch();
        // The file's folder is a plain file: every write fails.
        std::fs::write(dir.join("blocker"), "x").unwrap();
        let ss = Sessions::open(Some(dir.join("blocker").join("sessions.json")));
        let before = ss.last_saved.load(Ordering::Relaxed);
        ss.touched.store(true, Ordering::Relaxed);
        ss.write_file(before + Sessions::PERSIST_EVERY + 5);
        assert_eq!(ss.last_saved.load(Ordering::Relaxed), before, "the time of the last good write stays");
        assert!(ss.touched.load(Ordering::Relaxed), "still to be written");
        // And a write that works clears both.
        let ok = Sessions::open(Some(dir.join("sessions.json")));
        ok.touched.store(true, Ordering::Relaxed);
        ok.write_file(before + 7);
        assert_eq!(ok.last_saved.load(Ordering::Relaxed), before + 7);
        assert!(!ok.touched.load(Ordering::Relaxed));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn account_and_token_files_are_private_and_leave_no_temp_file() {
        use std::os::unix::fs::PermissionsExt;
        let dir = scratch();
        let users = UserStore::open_with_rounds(Some(dir.join("users.json")), 1);
        users.add("someone", "long-enough-pass", Role::User).unwrap();
        let tokens = TokenStore::open(Some(dir.join("tokens.json")));
        tokens.create("t", Role::User, None).unwrap();
        for f in ["users.json", "tokens.json"] {
            let mode = std::fs::metadata(dir.join(f)).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "{f}");
        }
        let left: Vec<_> = std::fs::read_dir(&dir).unwrap().filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned()).filter(|n| n.ends_with(".tmp")).collect();
        assert!(left.is_empty(), "{left:?}");
        // A save that cannot happen says so, and leaves nothing behind either.
        let blocked = UserStore::open_with_rounds(Some(dir.join("users.json").join("x.json")), 1);
        assert!(matches!(blocked.add("other", "long-enough-pass", Role::User), Err(AuthError::Io(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn two_accounts_with_one_password_get_different_hashes() {
        let dir = std::env::temp_dir().join(format!("elasticpro-auth-{}", random_hex(8)));
        let path = dir.join("users.json");
        let s = UserStore::open_with_rounds(Some(path.clone()), 1);
        s.add("a", "correct-horse-staple", Role::User).unwrap();
        s.add("b", "correct-horse-staple", Role::User).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        let v: Vec<serde_json::Value> = serde_json::from_str(&raw).unwrap();
        assert_ne!(v[0]["hash"], v[1]["hash"], "per-account salt must make these differ");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /* ------------------------------- authorisation ------------------------------- */

    /// What `buildSearchBody` (ui/js/core/log-delay.js) sends, as a string.
    fn delay_body(size: u64) -> String {
        serde_json::json!({
            "size": 0,
            "query": { "bool": { "filter": [{ "range": { "@timestamp": { "gte": "now-24h", "lte": "now", "format": "strict_date_optional_time" } } }] } },
            "aggs": { "devices": {
                "terms": { "field": "host.keyword", "size": size, "order": { "_count": "desc" } },
                "aggs": { "latest": { "top_hits": { "size": 1, "sort": [{ "@timestamp": { "order": "desc" } }], "_source": ["@timestamp", "event.created", "host"] } } },
            } },
        }).to_string()
    }

    /// The delay configuration `delay_body` measures: device `host`, arrival `@timestamp`,
    /// event time `event.created`, metadata `host`.
    fn sh(p: Option<&str>) -> DelayShape {
        let f = DelayFields { device: Some("host".into()), event_time: vec!["event.created".into()], metadata: vec!["host".into()] };
        DelayShape::of(p.map(String::from), Some("@timestamp"), None, Some(&f))
    }

    #[test]
    fn a_display_link_may_send_the_delay_measurement_and_nothing_shaped_like_it() {
        let p = Some("logs-*");
        let body = delay_body(500);
        // The measurement as the page sends it.
        assert!(play_es_shape(&sh(p), "POST", "/logs-*/_search?ignore_unavailable=true&allow_no_indices=true", Some(&body)).is_ok());
        assert!(play_es_shape(&sh(p), "POST", "/logs-%2A/_search?ignore_unavailable=true&allow_no_indices=true", Some(&body)).is_ok(), "percent-encoded");
        assert!(play_es_shape(&sh(p), "GET", "/logs-*/_field_caps?ignore_unavailable=true&fields=host%2C%40timestamp", None).is_ok());
        // Every index on the cluster, hidden ones included.
        assert!(play_es_shape(&sh(p), "GET", "/*,.*/_search?expand_wildcards=all", Some(&body)).is_err());
        assert!(play_es_shape(&sh(p), "POST", "/logs-*/_search?expand_wildcards=all", Some(&body)).is_err());
        assert!(play_es_shape(&sh(p), "POST", "/.security*/_search", Some(&body)).is_err());
        assert!(play_es_shape(&sh(p), "POST", "/logs-*,.kibana/_search", Some(&body)).is_err());
        assert!(play_es_shape(&sh(p), "POST", "/_search", Some(&body)).is_err());
        // Documents rather than counts.
        let docs = serde_json::json!({ "size": 10000, "query": { "match_all": {} } }).to_string();
        assert!(play_es_shape(&sh(p), "POST", "/logs-*/_search", Some(&docs)).is_err());
        assert!(play_es_shape(&sh(p), "POST", "/logs-*/_search", Some(&delay_body(10000))).is_err(), "at most 500 devices");
        // No pattern of its own is not a looser rule: only the default the caller passes counts.
        assert!(play_es_shape(&sh(None), "POST", "/logs-*/_search", Some(&body)).is_err(), "no pattern, nothing");
        assert!(play_es_shape(&sh(p), "POST", "/remote:logs-*/_search", Some(&body)).is_err(), "cross-cluster search");
        // _source: required, plain field names only — never a wildcard that returns whole documents.
        let edit = |f: &dyn Fn(&mut serde_json::Value)| { let mut v: serde_json::Value = serde_json::from_str(&delay_body(10)).unwrap(); f(&mut v); v.to_string() };
        let wild = edit(&|v| v["aggs"]["devices"]["aggs"]["latest"]["top_hits"]["_source"] = serde_json::json!(["*"]));
        assert!(play_es_shape(&sh(p), "POST", "/logs-*/_search", Some(&wild)).is_err(), "a wildcard _source");
        let none = edit(&|v| { v["aggs"]["devices"]["aggs"]["latest"]["top_hits"].as_object_mut().unwrap().remove("_source"); });
        assert!(play_es_shape(&sh(p), "POST", "/logs-*/_search", Some(&none)).is_err(), "_source is required");
        let wild_terms = edit(&|v| v["aggs"]["devices"]["terms"]["field"] = serde_json::json!("*"));
        assert!(play_es_shape(&sh(p), "POST", "/logs-*/_search", Some(&wild_terms)).is_err(), "a wildcard terms field");
        let mut more: serde_json::Value = serde_json::from_str(&body).unwrap();
        more["aggs"]["devices"]["aggs"]["latest"]["top_hits"]["size"] = serde_json::json!(100);
        assert!(play_es_shape(&sh(p), "POST", "/logs-*/_search", Some(&more.to_string())).is_err(), "one newest document per device");
        more["aggs"]["devices"]["aggs"]["latest"]["top_hits"]["size"] = serde_json::json!(1);
        more["aggs"]["other"] = serde_json::json!({ "terms": { "field": "user.password" } });
        assert!(play_es_shape(&sh(p), "POST", "/logs-*/_search", Some(&more.to_string())).is_err(), "no other aggregation");
        assert!(play_es_shape(&sh(p), "POST", "/logs-*/_search", None).is_err());
        assert!(play_es_shape(&sh(p), "POST", "/logs-*/_field_caps?fields=x", Some(&body)).is_err(), "field caps has no body");
        // A cluster with no pattern of its own (a Zabbix host): the gate passes the managed
        // default (UI_LOG_INDEX_PATTERN, else logstash-*) and only that exact pattern counts.
        let d = Some("logstash-*");
        assert!(play_es_shape(&sh(d), "POST", "/logstash-*/_search", Some(&body)).is_ok());
        for t in ["*", "_all", ".ds-logs", "a,b", "logstash-*,.kibana", "remote:logstash-*", "logs-*"] {
            assert!(play_es_shape(&sh(d), "POST", &format!("/{t}/_search"), Some(&body)).is_err(), "{t}");
            assert!(play_es_shape(&sh(None), "POST", &format!("/{t}/_search"), Some(&body)).is_err(), "no pattern: {t}");
        }
    }

    /// The late list's re-check: `delay_body` with one terms filter after the range.
    fn narrowed(field: &str, names: serde_json::Value) -> serde_json::Value {
        let mut v: serde_json::Value = serde_json::from_str(&delay_body(500)).unwrap();
        v["query"]["bool"]["filter"].as_array_mut().unwrap().push(serde_json::json!({ "terms": { field: names } }));
        v
    }

    #[test]
    fn a_display_link_may_recheck_the_late_list_and_nothing_wider() {
        let p = Some("logs-*");
        let path = "/logs-*/_search?ignore_unavailable=true&allow_no_indices=true";
        let send = |v: &serde_json::Value| play_es_shape(&sh(p), "POST", path, Some(&v.to_string()));
        // The re-check as measure.js builds it: the aggregation's own field, plain names.
        assert!(send(&narrowed("host.keyword", serde_json::json!(["fw-01", "10.1.2.3", "fe80::1", "edge router 7"]))).is_ok());
        let five_hundred: Vec<String> = (0..500).map(|i| format!("d{i}")).collect();
        assert!(send(&narrowed("host.keyword", serde_json::json!(five_hundred))).is_ok(), "500 names");
        // Another field than the one aggregated: refused.
        assert!(send(&narrowed("user.name", serde_json::json!(["root"]))).is_err(), "a different field");
        assert!(send(&narrowed("host", serde_json::json!(["fw-01"]))).is_err(), "not even the field's base name");
        // More than 500, none, or something other than names.
        let many: Vec<String> = (0..501).map(|i| format!("d{i}")).collect();
        assert!(send(&narrowed("host.keyword", serde_json::json!(many))).is_err(), "> 500 values");
        assert!(send(&narrowed("host.keyword", serde_json::json!([]))).is_err(), "no values");
        assert!(send(&narrowed("host.keyword", serde_json::json!([1, 2]))).is_err(), "non-string");
        assert!(send(&narrowed("host.keyword", serde_json::json!([["fw-01"]]))).is_err(), "nested");
        assert!(send(&narrowed("host.keyword", serde_json::json!(["fw-*"]))).is_err(), "a wildcard");
        assert!(send(&narrowed("host.keyword", serde_json::json!(["fw-0?"]))).is_err(), "a single-character wildcard");
        assert!(send(&narrowed("host.keyword", serde_json::json!(["fw\n01"]))).is_err(), "a control character (a newline)");
        assert!(send(&narrowed("host.keyword", serde_json::json!(["bad\u{7}bell"]))).is_err(), "a control character (a bell)");
        assert!(send(&narrowed("host.keyword", serde_json::json!(["x".repeat(257)]))).is_err(), "over 256 characters");
        // Extra keys inside terms (a boost, a lookup), a terms lookup object, two filters.
        let mut extra = narrowed("host.keyword", serde_json::json!(["fw-01"]));
        extra["query"]["bool"]["filter"][1]["terms"]["boost"] = serde_json::json!(2);
        assert!(send(&extra).is_err(), "extra keys in terms");
        let lookup = narrowed("host.keyword", serde_json::json!({ "index": "users", "id": "1", "path": "hosts" }));
        assert!(send(&lookup).is_err(), "a terms lookup");
        let mut two = narrowed("host.keyword", serde_json::json!(["fw-01"]));
        two["query"]["bool"]["filter"].as_array_mut().unwrap().push(serde_json::json!({ "terms": { "host.keyword": ["fw-02"] } }));
        assert!(send(&two).is_err(), "two terms filters");
        let mut beside = narrowed("host.keyword", serde_json::json!(["fw-01"]));
        beside["query"]["bool"]["filter"][1]["match_all"] = serde_json::json!({});
        assert!(send(&beside).is_err(), "anything beside the terms");
        let mut first = narrowed("host.keyword", serde_json::json!(["fw-01"]));
        first["query"]["bool"]["filter"].as_array_mut().unwrap().swap(0, 1);
        assert!(send(&first).is_err(), "the range comes first");
        // The aggregation narrowed by its own terms.include, or a script: still refused.
        let mut include = narrowed("host.keyword", serde_json::json!(["fw-01"]));
        include["aggs"]["devices"]["terms"]["include"] = serde_json::json!(".*");
        assert!(send(&include).is_err(), "terms.include");
        let mut script = narrowed("host.keyword", serde_json::json!(["fw-01"]));
        script["query"]["bool"]["filter"][1] = serde_json::json!({ "script": { "script": "true" } });
        assert!(send(&script).is_err(), "a script filter");
        let mut must = narrowed("host.keyword", serde_json::json!(["fw-01"]));
        must["query"]["bool"]["must"] = serde_json::json!([{ "match_all": {} }]);
        assert!(send(&must).is_err(), "another bool clause");
        // Everything else stays as strict: the narrowed body on another target, or with size > 0.
        let ok = narrowed("host.keyword", serde_json::json!(["fw-01"]));
        assert!(play_es_shape(&sh(p), "POST", "/*/_search", Some(&ok.to_string())).is_err(), "only the log pattern");
        let mut docs = ok.clone();
        docs["size"] = serde_json::json!(10);
        assert!(send(&docs).is_err(), "size 0 only");
    }

    #[test]
    fn a_display_link_names_only_its_clusters_delay_fields_over_at_most_a_day() {
        let p = Some("logs-*");
        let ok = |v: &serde_json::Value| play_es_shape(&sh(p), "POST", "/logs-*/_search", Some(&v.to_string())).is_ok();
        let base: serde_json::Value = serde_json::from_str(&delay_body(500)).unwrap();
        assert!(ok(&base));
        let with = |f: &dyn Fn(&mut serde_json::Value)| { let mut v = base.clone(); f(&mut v); v };
        fn range(v: &mut serde_json::Value) -> &mut serde_json::Value { &mut v["query"]["bool"]["filter"][0]["range"]["@timestamp"] }
        for h in ["now-1h", "now-12h", "now-24h"] {
            assert!(ok(&with(&|v| range(v)["gte"] = serde_json::json!(h))), "{h}");
        }
        for h in ["now-25h", "now-0h", "now-7d", "now-1y", "2020-01-01", "now", "now-24h/d"] {
            assert!(!ok(&with(&|v| range(v)["gte"] = serde_json::json!(h))), "gte {h}");
        }
        assert!(!ok(&with(&|v| range(v)["lte"] = serde_json::json!("now+1d"))), "lte past now");
        assert!(!ok(&with(&|v| { range(v).as_object_mut().unwrap().remove("lte"); })), "no end");
        assert!(!ok(&with(&|v| range(v)["format"] = serde_json::json!("epoch_millis"))), "another format");
        assert!(!ok(&with(&|v| v["query"]["bool"]["filter"][0]["range"] = serde_json::json!({ "user.created": { "gte": "now-24h", "lte": "now" } }))), "another range field");
        assert!(!ok(&with(&|v| v["aggs"]["devices"]["terms"]["field"] = serde_json::json!("user.name.keyword"))), "another terms field");
        assert!(!ok(&with(&|v| v["aggs"]["devices"]["aggs"]["latest"]["top_hits"]["_source"] = serde_json::json!(["@timestamp", "user.password"]))), "another _source field");
        assert!(!ok(&with(&|v| v["aggs"]["devices"]["aggs"]["latest"]["top_hits"]["sort"] = serde_json::json!([{ "user.created": { "order": "desc" } }]))), "another sort field");
        // The cluster's config decides: another device field is fine once the cluster names it.
        let f = DelayFields { device: Some("src_ip".into()), event_time: vec![], metadata: vec![] };
        let s2 = DelayShape::of(p.map(String::from), Some("ts"), None, Some(&f));
        assert_eq!((s2.device.as_str(), s2.arrivals.clone()), ("src_ip", vec!["ts".to_string()]), "an IP-like field is not .keyword");
        assert!(s2.source.contains(&"event.created".to_string()) && s2.source.contains(&"ClientID".to_string()), "the shipped event-time and metadata fields");
        // A cluster that names nothing (a Zabbix host) takes the clusters file's defaults, and
        // config.txt's time field over them — as config.js normalize does.
        let file = DelayDefaults::from_config(&serde_json::json!({ "defaults": { "timeField": "arrived", "logIndexPattern": "fw-*",
            "delayFields": { "device": "fw_name", "eventTime": ["evt"], "metadata": ["site.keyword"] } } }));
        let z = DelayShape::resolve(None, None, None, &file, None, None);
        assert_eq!((z.pattern.as_deref(), z.device.as_str(), z.arrivals.clone()), (Some("fw-*"), "fw_name.keyword", vec!["arrived".to_string()]));
        assert!(z.source.contains(&"evt".to_string()) && z.source.contains(&"site".to_string()) && !z.source.contains(&"ClientID".to_string()));
        assert_eq!(DelayShape::resolve(None, None, None, &file, Some("@ts"), Some("logs-*")).arrivals, vec!["@ts".to_string()], "config.txt over the file");
        assert_eq!(DelayShape::resolve(Some("own-*".into()), Some("t"), None, &file, Some("@ts"), Some("logs-*")).arrivals, vec!["t".to_string()], "the cluster's own over both");
        let none = DelayShape::of(None, None, Some("@ts"), None);
        assert_eq!((none.device.as_str(), none.arrivals.clone()), ("src_hostname.keyword", vec!["@ts".to_string()]), "config.txt's UI_TIME_FIELD");
        assert_eq!(DelayShape::of(None, None, None, None).arrivals, vec!["@timestamp".to_string()]);
        assert_eq!(aggregatable_name("host"), "host.keyword");
        assert_eq!(aggregatable_name("dst_addr"), "dst_addr");
        assert_eq!(aggregatable_name("ClientID"), "ClientID");
        assert_eq!(aggregatable_name("x.keyword"), "x.keyword");
    }

    #[test]
    fn a_device_name_is_text_without_a_wildcard_or_a_control_character() {
        assert!(device_name("fw-01") && device_name("10.1.2.3") && device_name("edge router 7") && device_name("ünïcode"));
        assert!(!device_name("") && !device_name("   ") && !device_name("a*") && !device_name("a?b"));
        assert!(!device_name("a\u{0}b") && !device_name("tab\there"));
        assert!(!device_name("bell\u{7}"));
        assert!(!device_name(&"x".repeat(257)) && device_name(&"x".repeat(256)));
    }

    #[test]
    fn only_admin_writes_to_a_cluster() {
        assert!(authorize(Role::Admin, "ES", "DELETE", "/logstash-2026.01.01").is_ok());
        assert!(authorize(Role::User, "ES", "DELETE", "/logstash-2026.01.01").is_err());
        assert!(authorize(Role::Guest, "ES", "DELETE", "/logstash-2026.01.01").is_err());
        assert!(authorize(Role::User, "ES", "PUT", "/idx").is_err());
        // A read is fine for a user.
        assert!(authorize(Role::User, "ES", "GET", "/_cat/indices").is_ok());
    }

    #[test]
    fn an_operator_reads_every_cluster_and_changes_none() {
        for (m, p) in [("PUT", "/idx"), ("POST", "/idx/_doc"), ("DELETE", "/idx"), ("POST", "/_snapshot/r/s/_restore"),
                       ("PATCH", "/x"), ("POST", "/_bulk"), ("POST", "/idx/_delete_by_query")] {
            assert!(authorize(Role::Operator, "ES", m, p).is_err(), "{m} {p} must be refused to an operator");
        }
        assert!(authorize(Role::Operator, "WRITE_UNLOCK", "", "").is_err());
        for r in [Role::Operator, Role::User] {
            assert!(authorize(r, "ES", "GET", "/_cat/indices").is_ok());
            assert!(authorize(r, "ES", "HEAD", "/idx").is_ok());
            // Searches sent as POST are reads.
            assert!(authorize(r, "ES", "POST", "/logstash-*/_search").is_ok());
            assert!(authorize(r, "ES", "POST", "/logstash-*/_count?q=x").is_ok());
        }
        assert!(authorize(Role::Admin, "ES", "PUT", "/idx").is_ok());
        assert!(authorize(Role::Admin, "WRITE_UNLOCK", "", "").is_ok());
    }

    #[test]
    fn a_user_is_read_only_everywhere_that_matters() {
        for t in ["WRITE_UNLOCK", "CONFIG_READ", "CONFIG_WRITE", "VAULT_GET", "TRUST_CERT", "PRIME", "USER_ADD", "TOKEN_CREATE",
                  "CLUSTER_SAVE", "AUTOMATIONS_SAVE", "ZABBIX_ROLEMAP_GET", "ZABBIX_ROLEMAP_SET",
                  "CREDENTIAL_STATUS", "CREDENTIAL_SET", "CREDENTIAL_CLEAR", "CREDENTIAL_PROMOTE"] {
            assert!(authorize(Role::User, t, "", "").is_err(), "{t} must not be open to a user");
            assert!(authorize(Role::Admin, t, "", "").is_ok(), "{t} must be open to an admin");
        }
    }

    #[test]
    fn an_operator_saves_a_cluster_but_neither_reads_nor_writes_the_file() {
        assert_eq!(required_role("CLUSTER_SAVE"), Some(Role::Operator));
        assert_eq!(required_role("AUTOMATIONS_SAVE"), Some(Role::Operator));
        assert!(authorize(Role::Operator, "CLUSTER_SAVE", "", "").is_ok());
        assert!(authorize(Role::Operator, "AUTOMATIONS_SAVE", "", "").is_ok());
        assert!(authorize(Role::User, "CLUSTER_SAVE", "", "").is_err());
        assert!(authorize(Role::User, "AUTOMATIONS_SAVE", "", "").is_err());
        for t in ["CONFIG_READ", "CONFIG_WRITE", "FILE_WRITE", "SEAL", "PRIME", "ZABBIX_ROLEMAP_GET", "ZABBIX_ROLEMAP_SET"] {
            assert!(authorize(Role::Operator, t, "", "").is_err(), "{t} must stay an admin's");
        }
    }

    #[test]
    fn an_operator_begins_and_ends_the_emergency_stop_but_sets_nothing_else_in_the_policy() {
        for t in ["POLICY_PAUSE", "POLICY_RESUME"] {
            assert_eq!(required_role(t), Some(Role::Operator), "{t}");
            assert!(authorize(Role::Operator, t, "", "").is_ok(), "{t} is an operator's");
            assert!(authorize(Role::Admin, t, "", "").is_ok(), "{t} is an admin's too");
            assert!(authorize(Role::User, t, "", "").is_err(), "{t} is not a user's");
            assert!(authorize(Role::Guest, t, "", "").is_err(), "{t} is not a guest's");
            assert!(play_may(t, "", "", None).is_err(), "{t} is not a display link's");
        }
        assert!(authorize(Role::Operator, "POLICY_SET", "", "").is_err(), "the rest of the policy stays an admin's");
    }

    #[test]
    fn a_guest_sees_health_and_nothing_that_names_an_index() {
        for p in ["/_cluster/health", "/_cat/nodes?h=name", "/_nodes/stats/fs", "/", "/_cat/allocation"] {
            assert!(authorize(Role::Guest, "ES", "GET", p).is_ok(), "guest should see {p}");
        }
        for p in ["/_cat/indices", "/logstash-*/_search", "/_snapshot/repo/_all", "/_ilm/explain", "/_cat/nodesomething"] {
            assert!(authorize(Role::Guest, "ES", "GET", p).is_err(), "guest must not see {p}");
        }
        // and not the pages that name hosts
        assert!(authorize(Role::Guest, "TUNNELS", "", "").is_err());
        assert!(authorize(Role::Guest, "PINS", "", "").is_err());
    }

    #[test]
    fn a_guest_cannot_walk_out_of_the_allowlist() {
        assert!(authorize(Role::Guest, "ES", "GET", "/_cluster/health/../../_cat/indices").is_err());
        assert!(authorize(Role::Guest, "ES", "GET", "/_nodes/../_cat/indices").is_err());
    }

    #[test]
    fn a_guest_gets_no_index_name_by_a_sub_path_a_parameter_or_an_escape() {
        let refused = [
            // a target under health or stats names the index (or the nodes) it asks about
            "/_cluster/health/logs-2026.12.01", "/_cluster/health/*", "/_cluster/stats/nodes/_all",
            // per-index and per-shard output turned on by a parameter
            "/_cluster/health?level=indices", "/_cluster/health?level=shards", "/_cluster/health?pretty&level=indices",
            "/_cluster/health?level%3Dindices", "/_cluster/health?%6Cevel=indices", "/_cluster/health?level=Indices",
            "/_nodes/stats?level=indices", "/_nodes/stats/indices?level=shards", "/_nodes/stats/indices?fields=*",
            "/_nodes/stats/indices/fielddata?fielddata_fields=*", "/_nodes/stats?groups=_all",
            "/_cluster/health?wait_for_status=green", "/_cat/nodes?h=name&expand_wildcards=all",
            // node info and the rest of _nodes: settings, process, plugins, addresses, threads
            // and a bare /_nodes/stats: with no metric named it answers every one
            "/_nodes/stats", "/_nodes/stats/", "/_nodes/stats?filter_path=nodes.*.name",
            "/_nodes", "/_nodes/settings", "/_nodes/_all", "/_nodes/_all/settings", "/_nodes/_all/os,settings",
            "/_nodes/hot_threads", "/_nodes/stats/indices,ingest", "/_nodes/n1/stats", "/_nodes/stats/indices/search,shard_stats",
            "/_nodes/stats/jvm/search", "/_nodes/stats/indices/search/extra",
            // escapes and doubled slashes that a parser could read as another path
            "/_cluster%2Fhealth", "/_cluster/health%2Flogs-x", "/_cluster/health/%2e%2e/%2e%2e/_cat/indices",
            "/_nodes/stats/%69ndices", "//_cluster/health", "/_cluster//health", "/_nodes//stats",
            "/_cat//nodes", "/_cat/nodes/../indices", "_cluster/health", "/_cluster/health#x", "/_cat/nodes\\..\\indices",
            "/_cat/allocation/node-1", "/_cat/health?bogus=1", "/_cluster/health?pretty=%ZZ",
            // `h` names only that list's own columns
            "/_cat/nodes?h=*", "/_cat/nodes?h=name,*", "/_cat/nodes?h=ip,http_address,port,pid,version,jdk,build",
            "/_cat/nodes?h=name,port", "/_cat/nodes?h=name,http_address", "/_cat/nodes?h=pid", "/_cat/nodes?h=build",
            "/_cat/nodes?h=heap*", "/_cat/nodes?h=n,i", "/_cat/nodes?h=name%2Cport", "/_cat/nodes?h=",
            "/_cat/allocation?h=host,ip", "/_cat/allocation?h=node,ip", "/_cat/master?h=host", "/_cat/master?h=ip",
            "/_cat/health?h=status,host", "/_cluster/health?h=status", "/_nodes/stats/fs?h=name",
            // a `;` carries a second parameter past a split on `&` (Elasticsearch 7 reads it as one)
            "/_cluster/health?pretty=true;level=indices", "/_nodes/stats/indices?human=1;level=shards",
            "/_cluster/health?pretty=true%3Blevel=indices", "/_cluster/health?pretty#level=indices",
            "/_cluster/health?pretty=a%23b", "/_cluster/health?pretty=a%20b", "/_cluster/health?pretty=a+b",
            // an escape is exactly two hex digits
            "/_cluster/health?pretty=%+f", "/_cluster/health?pretty=%-1", "/_cluster/health?pretty=%f",
        ];
        for p in refused {
            assert!(!guest_may_read(p), "guest must not read {p}");
            assert!(authorize(Role::Guest, "ES", "GET", p).is_err(), "guest must not read {p}");
            assert!(authorize(Role::User, "ES", "GET", p).is_ok(), "a user still reads {p}");
        }
        let allowed = [
            "/", "/_cluster/health", "/_cluster/health/", "/_cluster/health?level=cluster", "/_cluster/health?pretty",
            "/_cluster/health?filter_path=status,initializing_shards,relocating_shards,unassigned_shards",
            "/_cluster/stats?filter_path=indices.docs,indices.store,nodes.count,nodes.jvm.mem,nodes.os.mem,nodes.fs",
            "/_cat/health?v", "/_cat/master?format=json", "/_cat/allocation?v&s=disk.percent:desc&bytes=gb",
            "/_cat/master?h=id,node", "/_cat/allocation?h=node,disk.percent,shards", "/_cat/health?h=cluster,status,active_shards_percent",
            "/_cat/nodes?v&h=name,ip,node.role,master,uptime", "/_cat/nodes?v&h=name,node.role,master,heap.percent,ram.percent,cpu,load_1m,disk.used_percent",
            "/_cat/nodes?format=json&bytes=b&h=id%2Cname%2Cip%2Cversion%2Cjdk%2Cnode.role%2Cmaster%2Cheap.percent%2Cheap.current%2Cheap.max%2Cram.percent%2Ccpu%2Cload_1m%2Cload_5m%2Cdisk.used%2Cdisk.avail%2Cdisk.total%2Cdisk.used_percent%2Cuptime",
            "/_cat/nodes?format=json&bytes=b&h=id%2Cname%2Cip", "/_cat/nodes?v&h=name,heap.percent,heap.max,ram.percent,cpu&s=heap.percent:desc",
            "/_nodes/stats/fs", "/_nodes/stats/jvm,fs,os?human",
            // the circuit-breaker playbook's request (ui/js/core/alert-playbooks.js)
            "/_nodes/stats/breaker,indices/fielddata?human&pretty",
            // what the Nodes page and the Clusters row ask (ui/js/core/es.js)
            "/_nodes/stats/indices,thread_pool,breaker?filter_path=nodes.*.name,nodes.*.indices.search.query_total,nodes.*.breakers.*.tripped",
            "/_nodes/_all/os,thread_pool?filter_path=nodes.*.name,nodes.*.os.allocated_processors,nodes.*.thread_pool.search.queue_size,nodes.*.thread_pool.write.queue_size",
            "/_nodes/stats/indices/search,indexing?filter_path=nodes.*.indices.search.query_total,nodes.*.indices.indexing.index_total",
        ];
        for p in allowed {
            assert!(guest_may_read(p), "guest should read {p}");
        }
    }

    #[test]
    fn a_percent_escape_is_exactly_two_hex_digits() {
        assert_eq!(percent_decode("a%2Cb%2c+c").as_deref(), Some("a,b, c"));
        for bad in ["%+f", "%-1", "%+0", "%f", "%", "%g0", "a%2"] {
            assert_eq!(percent_decode(bad), None, "{bad} is not an escape");
        }
    }

    #[test]
    fn every_path_the_catalogue_gives_a_guest_is_still_a_guests() {
        use crate::fleet::catalogue::Dataset;
        for d in [Dataset::Health, Dataset::Nodes] {
            assert!(d.guest_may_read(), "{}", d.name());
            for q in d.queries(None) {
                assert!(authorize(Role::Guest, "ES", "GET", &q.path).is_ok(), "{} asks {}", d.name(), q.path);
            }
        }
    }

    #[test]
    fn the_old_prefix_rule_let_these_through() {
        // What a guest could read before 0.3.105 and cannot now: the prefix rule allowed them.
        for p in ["/_cluster/health/logs-x", "/_cluster/health?level=indices", "/_nodes/stats?level=indices", "/_nodes", "/_nodes/hot_threads"] {
            assert!(path_allowed(p, &["/", "/_cluster/health", "/_cluster/stats", "/_cat/health", "/_cat/nodes", "/_cat/allocation", "/_cat/master", "/_nodes"]), "{p}");
            assert!(!guest_may_read(p), "{p}");
        }
    }

    #[test]
    fn the_volume_record_is_a_users_and_its_layout_an_operators() {
        for t in ["VOLUME_SETTINGS", "VOLUME_FIELDS_CHECK", "VOLUME_DAILY", "VOLUME_MONTHLY", "VOLUME_BREAKDOWN",
                  "VOLUME_MONTHLY_ALL", "VOLUME_RUN"] {
            assert_eq!(required_role(t), Some(Role::User), "{t}");
            assert!(authorize(Role::Guest, t, "", "").is_err(), "{t} names sources: not a guest's");
            assert!(authorize(Role::User, t, "", "").is_ok(), "{t}");
        }
        assert_eq!(required_role("VOLUME_LAYOUT_GET"), Some(Role::Guest));
        assert_eq!(required_role("VOLUME_LAYOUT_SET"), Some(Role::Operator));
        assert!(authorize(Role::User, "VOLUME_LAYOUT_SET", "", "").is_err());
        assert!(authorize(Role::Operator, "VOLUME_LAYOUT_SET", "", "").is_ok());
        assert_eq!(required_role("VOLUME_PATTERN_CHECK"), Some(Role::Admin));
        assert!(authorize(Role::Operator, "VOLUME_PATTERN_CHECK", "", "").is_err());
        assert!(authorize(Role::Admin, "VOLUME_PATTERN_CHECK", "", "").is_ok());
    }

    #[test]
    fn cluster_type_is_read_by_a_user_and_set_by_an_admin() {
        assert_eq!(required_role("CLUSTER_META_GET"), Some(Role::User));
        assert!(authorize(Role::Guest, "CLUSTER_META_GET", "", "").is_err());
        assert!(authorize(Role::User, "CLUSTER_META_GET", "", "").is_ok());
        assert_eq!(required_role("CLUSTER_META_SET"), Some(Role::Admin));
        assert!(authorize(Role::Operator, "CLUSTER_META_SET", "", "").is_err(), "it changes what everyone is alerted on");
        assert!(authorize(Role::Admin, "CLUSTER_META_SET", "", "").is_ok());
    }

    #[test]
    fn reports_are_a_users_and_stopping_them_and_mail_an_admins() {
        for t in ["REPORT_RUN", "REPORT_JOBS", "REPORT_CLEAR", "REPORT_DOWNLOAD"] {
            assert_eq!(required_role(t), Some(Role::User), "{t}");
            assert!(authorize(Role::Guest, t, "", "").is_err(), "{t}");
            assert!(authorize(Role::User, t, "", "").is_ok(), "{t}");
        }
        for t in ["REPORT_STOP", "REPORT_CONCURRENCY_SET", "MAIL_SETTINGS_GET", "MAIL_SETTINGS_SET", "MAIL_TEST",
                  "REPORT_SCHEDULE_GET", "REPORT_SCHEDULE_SET", "REPORT_SEND_NOW"] {
            assert_eq!(required_role(t), Some(Role::Admin), "{t}");
            assert!(authorize(Role::Operator, t, "", "").is_err(), "{t}: not an operator's");
            assert!(authorize(Role::Admin, t, "", "").is_ok(), "{t}");
        }
    }

    #[test]
    fn ping_answers_before_anyone_has_logged_in() {
        assert_eq!(required_role("PING"), None);
        assert_eq!(required_role("LOGIN"), None);
        assert!(authorize(Role::Guest, "PING", "", "").is_ok());
    }

    #[test]
    fn an_unknown_message_is_refused_rather_than_waved_through() {
        assert_eq!(required_role("SOMETHING_NEW"), Some(Role::Admin));
        assert!(authorize(Role::User, "SOMETHING_NEW", "", "").is_err());
    }

    #[test]
    fn the_old_schema_role_names_still_resolve() {
        assert_eq!(Role::parse("viewer"), Some(Role::User));
        // It meant admin while it was a name in a plan. It is its own role now, and the
        // change only ever narrows: nothing that was stored could have held it, because
        // the enum had no such variant to serialise.
        assert_eq!(Role::parse("operator"), Some(Role::Operator));
        assert_eq!(Role::parse("ADMIN"), Some(Role::Admin));
        assert_eq!(Role::parse("nonsense"), None);
    }

    /* --------------------------------- sessions --------------------------------- */

    #[test]
    fn a_session_resolves_until_it_is_ended() {
        let s = store();
        s.add("alice", "correct-horse-staple", Role::User).unwrap();
        let acct = s.verify("alice", "correct-horse-staple").unwrap();
        let ss = Sessions::default();
        let tok = ss.begin(&acct);
        assert_eq!(ss.resolve(&tok).unwrap().role, Role::User);
        ss.end(&tok);
        assert!(ss.resolve(&tok).is_none());
        assert!(ss.resolve("not-a-token").is_none());
    }

    // Regression: sessions ended on their own — every core restart (in memory only) and
    // every eight idle hours (IDLE_TIMEOUT) sent everyone back to the login screen.
    // Reported 2026-10-14: "automatically I am logged out — never log out any user".
    #[test]
    fn a_session_survives_a_restart_and_never_times_out() {
        let s = store();
        s.add("alice", "correct-horse-staple", Role::User).unwrap();
        let acct = s.verify("alice", "correct-horse-staple").unwrap();
        let dir = std::env::temp_dir().join(format!("ep-sessions-{}-{}", std::process::id(), random_hex(4)));
        let path = dir.join("sessions.json");
        let tok = Sessions::open(Some(path.clone())).begin(&acct);
        // A new core reading the same file: the session is still there.
        let after = Sessions::open(Some(path.clone()));
        assert_eq!(after.resolve(&tok).unwrap().user, "alice", "a restart must not sign anyone out");
        // Only a hash of the token is on disk.
        let body = std::fs::read_to_string(&path).unwrap();
        assert!(!body.contains(&tok), "the token itself must never be written");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
        }
        // Signing out is the way it ends, and that is kept too.
        after.end(&tok);
        assert!(Sessions::open(Some(path.clone())).resolve(&tok).is_none());
        assert!(after.resolve("").is_none());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn demoting_someone_can_end_their_session() {
        let s = store();
        s.add("root", "correct-horse-staple", Role::Admin).unwrap();
        s.add("bob", "correct-horse-staple", Role::Admin).unwrap();
        let acct = s.verify("bob", "correct-horse-staple").unwrap();
        let ss = Sessions::default();
        let tok = ss.begin(&acct);
        s.set_role("bob", Role::Guest).unwrap();
        ss.end_all_for("bob");
        assert!(ss.resolve(&tok).is_none(), "a demotion must not wait for a logout");
    }

    /* ------------------------- housekeeping: session expiry ------------------------- */

    /// Limits switched off (idle never, a lifetime past any test), so a test of one rule
    /// is not ended early by another.
    const NO_LIMITS: SessionLimits = SessionLimits { idle_secs: None, max_secs: 100 * 365 * 86_400 };

    fn policy() -> SessionPolicy {
        SessionPolicy { frame_idle_secs: 24 * 3600, limits: NO_LIMITS, active_secs: 600 }
    }

    fn unlimited() -> Sessions {
        let ss = Sessions::default();
        ss.set_limits(NO_LIMITS);
        ss
    }

    fn account(name: &str, role: Role) -> Account {
        let s = store();
        s.add(name, "correct-horse-staple", role).unwrap();
        s.verify(name, "correct-horse-staple").unwrap()
    }

    #[test]
    fn a_display_link_keeps_its_five_newest_sessions_and_an_unused_one_goes_after_a_day() {
        let ss = Sessions::default();
        let t0 = 1_800_000_000;
        let toks: Vec<String> = (0..7).map(|i| ss.begin_display_at("display:TV", None, "link1", t0 + i)).collect();
        let other = ss.begin_display_at("display:Lobby", None, "link2", t0);
        assert_eq!(ss.display_sessions("link1"), Sessions::DISPLAY_SESSIONS_MAX, "capped per link");
        assert_eq!(ss.display_sessions("link2"), 1, "another link's are its own");
        assert!(ss.resolve_at(&toks[0], t0 + 10).is_none() && ss.resolve_at(&toks[1], t0 + 10).is_none(), "the oldest ended");
        assert!(ss.resolve_at(&toks[6], t0 + 10).is_some(), "the newest kept");
        // A day on, the unused ones go; one in use stays.
        let at = t0 + 25 * 3600;
        assert!(ss.resolve_at(&other, at).is_some());
        let gone = ss.reap(at, &policy(), None, false);
        assert_eq!(gone.len(), Sessions::DISPLAY_SESSIONS_MAX, "{gone:?}");
        assert!(gone.iter().all(|r| r.reason == "idle display-link session" && r.user == "display:TV"));
        assert_eq!(ss.display_sessions("link1"), 0);
        assert_eq!(ss.display_sessions("link2"), 1);
    }

    #[test]
    fn a_zabbix_frame_session_ends_after_a_day_unused_and_an_ordinary_one_does_not() {
        let a = account("alice", Role::User);
        let ss = unlimited();
        let (normal, frame) = (ss.begin(&a), ss.begin_frame(&a));
        let t0 = now();
        // 23 hours on: both stay.
        assert!(ss.reap(t0 + 23 * 3600, &policy(), None, false).is_empty());
        // 25 hours on: the frame session goes, the ordinary one is a person's browser tab.
        let gone = ss.reap(t0 + 25 * 3600, &policy(), None, false);
        assert_eq!(gone.len(), 1);
        assert!(gone[0].frame && gone[0].user == "alice" && gone[0].idle_secs >= 25 * 3600 - 2);
        assert!(ss.resolve_at(&frame, t0 + 25 * 3600).is_none());
        assert!(ss.resolve_at(&normal, t0 + 25 * 3600).is_some());
        // And a year on, still, with the limits switched off.
        assert!(ss.reap(t0 + 365 * 86_400, &policy(), None, false).is_empty());
        assert!(ss.resolve_at(&normal, t0 + 365 * 86_400).is_some());
    }

    #[test]
    fn session_idle_days_ends_ordinary_sessions_too() {
        let a = account("alice", Role::User);
        let ss = unlimited();
        let tok = ss.begin(&a);
        let t0 = now();
        let p = SessionPolicy { limits: SessionLimits { idle_secs: Some(30 * 86_400), ..NO_LIMITS }, ..policy() };
        ss.set_limits(p.limits);
        assert!(ss.reap(t0 + 29 * 86_400, &p, None, false).is_empty());
        // Used on day 29: the clock starts again.
        assert!(ss.resolve_at(&tok, t0 + 29 * 86_400).is_some());
        assert!(ss.reap(t0 + 58 * 86_400, &p, None, false).is_empty(), "29 days since it was last used");
        let gone = ss.reap(t0 + 60 * 86_400, &p, None, false);
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].reason, "idle session");
        assert!(ss.resolve_at(&tok, t0 + 60 * 86_400).is_none());
    }

    #[test]
    fn a_session_in_use_is_never_ended_whatever_the_rules_say() {
        let a = account("alice", Role::Admin);
        let ss = Sessions::default();
        let (busy, stale) = (ss.begin_frame(&a), ss.begin_frame(&a));
        let t0 = now();
        // A rule that would end every idle session at once; "idle" means ten minutes.
        let p = SessionPolicy { frame_idle_secs: 0, limits: SessionLimits { idle_secs: Some(0), ..NO_LIMITS }, active_secs: 600 };
        let at = t0 + 3600;
        assert!(ss.resolve_at(&busy, at - 120).is_some(), "used two minutes ago");
        let gone = ss.reap(at, &p, None, false);
        assert_eq!(gone.len(), 1, "only the unused one: {gone:?}");
        assert!(ss.resolve_at(&busy, at).is_some());
        assert!(ss.resolve_at(&stale, at).is_none());
    }

    #[test]
    fn the_session_of_whoever_pressed_the_button_is_protected() {
        let a = account("alice", Role::Admin);
        let ss = unlimited();
        let mine = ss.begin_frame(&a);
        let other = ss.begin_frame(&a);
        let at = now() + 3 * 86_400;
        let gone = ss.reap(at, &policy(), Some(&mine), false);
        assert_eq!(gone.len(), 1);
        assert!(ss.resolve_at(&other, at).is_none() && ss.resolve_at(&mine, at).is_some());
    }

    #[test]
    fn an_account_with_sixty_ordinary_sessions_keeps_all_sixty() {
        let a = account("alice", Role::User);
        let ss = unlimited();
        let t0 = now();
        let toks: Vec<String> = (0..60).map(|_| ss.begin(&a)).collect();
        // With the limits switched off, nothing signs anyone out: there is no per-account cap.
        for later in [3600, 30 * 86_400, 365 * 86_400, 3650 * 86_400] {
            assert!(ss.reap(t0 + later, &policy(), None, false).is_empty(), "after {later} s");
        }
        assert!(toks.iter().all(|t| ss.resolve_at(t, t0 + 3650 * 86_400).is_some()));
        assert_eq!(ss.count(), 60);
    }

    #[test]
    fn frame_sessions_used_within_a_day_are_kept_however_many_and_idle_ones_go_with_ordinary_ones_untouched() {
        let a = account("alice", Role::User);
        let ss = unlimited();
        let t0 = now();
        let ordinary: Vec<String> = (0..60).map(|_| ss.begin(&a)).collect();
        let frames: Vec<String> = (0..60).map(|_| ss.begin_frame(&a)).collect();
        assert!(ss.reap(t0 + 23 * 3600, &policy(), None, false).is_empty(), "sixty frame sessions, all used within the day");
        // Thirty of them are used again on the second day; thirty are orphans.
        for f in &frames[..30] { ss.resolve_at(f, t0 + 30 * 3600); }
        let gone = ss.reap(t0 + 40 * 3600, &policy(), None, false);
        assert_eq!(gone.len(), 30);
        assert!(gone.iter().all(|g| g.frame && g.reason == "idle Zabbix-frame session"));
        assert!(frames[..30].iter().all(|f| ss.resolve_at(f, t0 + 40 * 3600).is_some()), "used within 24 h: kept");
        assert!(frames[30..].iter().all(|f| ss.resolve_at(f, t0 + 40 * 3600).is_none()));
        assert!(ordinary.iter().all(|t| ss.resolve_at(t, t0 + 40 * 3600).is_some()), "ordinary sessions are never trimmed");
    }

    #[test]
    fn last_seen_follows_use_by_the_minute_and_reaches_the_disk_at_most_every_ten_minutes() {
        let a = account("alice", Role::User);
        let dir = std::env::temp_dir().join(format!("ep-sess-seen-{}-{}", std::process::id(), random_hex(4)));
        let path = dir.join("sessions.json");
        let ss = Sessions::open(Some(path.clone()));
        let before = now();
        let tok = ss.begin(&a);
        let after = now();
        let seen_on_disk = || -> u64 {
            let m: HashMap<String, Session> = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
            m.values().next().unwrap().last_seen
        };
        // Read the start back rather than calling now() again: a second can tick between
        // begin() and the next now(), which failed this test on CI (left 1792513109, right ...110).
        let t0 = seen_on_disk();
        assert!((before..=after).contains(&t0), "written when it began: {t0} not in {before}..={after}");
        // A busy session: forty requests in a minute change nothing, in memory or on disk.
        for i in 0..40 { ss.resolve_at(&tok, t0 + i); }
        assert_eq!(ss.resolve_at(&tok, t0 + 59).unwrap().last_seen, t0, "inside the minute: not touched");
        // A minute on it moves in memory, but the file waits.
        assert_eq!(ss.resolve_at(&tok, t0 + 120).unwrap().last_seen, t0 + 120);
        assert_eq!(seen_on_disk(), t0, "not rewritten for a minute's movement");
        // Past ten minutes since the file was written, the next touch writes it.
        ss.resolve_at(&tok, t0 + 700);
        assert_eq!(seen_on_disk(), t0 + 700);
        // flush() writes a pending move on demand.
        ss.resolve_at(&tok, t0 + 800);
        assert_eq!(seen_on_disk(), t0 + 700);
        ss.flush();
        assert_eq!(seen_on_disk(), t0 + 800);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_sessions_file_from_before_last_seen_still_loads_and_counts_from_its_start() {
        let dir = std::env::temp_dir().join(format!("ep-sess-legacy-{}-{}", std::process::id(), random_hex(4)));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("sessions.json");
        let hash = token_hash("legacy-token");
        let old = format!(r#"{{"{hash}":{{"user":"alice","role":"user","started":1000,"must_change":false,"scope":null}}}}"#);
        std::fs::write(&path, old).unwrap();
        let ss = Sessions::open(Some(path));
        let before = ss.map.read().get(&hash).cloned().unwrap();
        assert_eq!((before.last_seen, before.frame, before.seen()), (0, false, 1000));
        // Unclassified, so it is an ordinary session: only the session limits can end it (here
        // none that a session begun in 1970 is past: NO_LIMITS is a century).
        ss.set_limits(NO_LIMITS);
        assert!(ss.reap(now(), &policy(), None, false).is_empty());
        let s = ss.resolve("legacy-token").unwrap();
        assert!(s.last_seen > 1000);
        // Under the shipped limits it began decades past SESSION_MAX_HOURS: refused and swept.
        ss.set_limits(SessionLimits::default());
        assert!(ss.resolve("legacy-token").is_none());
        assert_eq!(ss.count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_reaped_session_stays_gone_after_a_restart() {
        let a = account("alice", Role::User);
        let dir = std::env::temp_dir().join(format!("ep-sess-reap-{}-{}", std::process::id(), random_hex(4)));
        let path = dir.join("sessions.json");
        let ss = Sessions::open(Some(path.clone()));
        let frame = ss.begin_frame(&a);
        let keep = ss.begin(&a);
        assert_eq!(ss.reap(now() + 2 * 86_400, &policy(), None, false).len(), 1);
        let again = Sessions::open(Some(path.clone()));
        again.set_limits(NO_LIMITS);
        assert!(again.resolve(&frame).is_none() && again.resolve(&keep).is_some());
        assert_eq!(again.stats(), SessionStats { total: 1, frame: 0 });
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn by_default_a_session_ends_after_eight_hours_unused_or_a_day_in_use_and_is_swept() {
        let a = account("alice", Role::User);
        let dir = std::env::temp_dir().join(format!("ep-sess-lim-{}-{}", std::process::id(), random_hex(4)));
        let path = dir.join("sessions.json");
        let ss = Sessions::open(Some(path.clone()));
        assert_eq!(ss.limits(), SessionLimits { idle_secs: Some(8 * 3600), max_secs: 24 * 3600 });
        let t0 = now();
        let (idle, busy) = (ss.begin(&a), ss.begin(&a));
        // Used every seven hours, the busy one outlives the idle one...
        for h in [7, 14, 21] {
            assert!(ss.resolve_at(&busy, t0 + h * 3600).is_some(), "in use at {h} h");
        }
        assert!(ss.resolve_at(&idle, t0 + 9 * 3600).is_none(), "unused for nine hours");
        // ...but not its lifetime: being in use does not extend it.
        assert!(ss.resolve_at(&busy, t0 + 24 * 3600 + 5).is_none(), "a day old");
        assert_eq!(ss.count(), 0, "refused sessions are swept, not left on disk");
        // The limit holds across a restart: the file has nothing to bring back.
        let again = Sessions::open(Some(path));
        assert_eq!(again.count(), 0);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_session_begun_before_a_restart_still_ends_on_its_first_days_clock() {
        let a = account("alice", Role::User);
        let dir = std::env::temp_dir().join(format!("ep-sess-lim2-{}-{}", std::process::id(), random_hex(4)));
        let path = dir.join("sessions.json");
        let tok = Sessions::open(Some(path.clone())).begin(&a);
        let t0 = now();
        let again = Sessions::open(Some(path));
        assert!(again.resolve_at(&tok, t0 + 3600).is_some());
        assert!(again.resolve_at(&tok, t0 + 25 * 3600).is_none(), "the start time came back with it");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn reap_ends_a_session_past_its_lifetime_even_the_one_that_pressed_the_button() {
        let a = account("alice", Role::Admin);
        let ss = Sessions::default();
        let mine = ss.begin(&a);
        let p = SessionPolicy { limits: SessionLimits::default(), ..policy() };
        let at = now() + 25 * 3600;
        let gone = ss.reap(at, &p, Some(&mine), false);
        assert_eq!(gone.len(), 1);
        assert_eq!(gone[0].reason, "session past SESSION_MAX_HOURS");
    }

    #[test]
    fn session_limits_read_hours_over_days_and_zero_idle_means_never() {
        let env = |pairs: &'static [(&'static str, &'static str)]| {
            move |k: &str| pairs.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
        };
        assert_eq!(SessionLimits::from_lookup(env(&[])), SessionLimits::default());
        let l = SessionLimits::from_lookup(env(&[("ELASTICPRO_SESSION_IDLE_DAYS", "2")]));
        assert_eq!(l.idle_secs, Some(2 * 86_400), "the older day setting still works alone");
        let l = SessionLimits::from_lookup(env(&[("ELASTICPRO_SESSION_IDLE_DAYS", "2"), ("ELASTICPRO_SESSION_IDLE_HOURS", "1")]));
        assert_eq!(l.idle_secs, Some(3600), "hours win");
        let l = SessionLimits::from_lookup(env(&[("ELASTICPRO_SESSION_IDLE_HOURS", "0"), ("ELASTICPRO_SESSION_MAX_HOURS", "12")]));
        assert_eq!((l.idle_secs, l.max_secs), (None, 12 * 3600));
        let l = SessionLimits::from_lookup(env(&[("ELASTICPRO_SESSION_MAX_HOURS", "0"), ("ELASTICPRO_SESSION_IDLE_HOURS", "x")]));
        assert_eq!(l, SessionLimits::default(), "out of range is ignored, not obeyed");
    }

    /* -------------------------------- api tokens -------------------------------- */

    #[test]
    fn a_token_verifies_once_created_and_not_after_revoking() {
        let ts = TokenStore::open(None);
        let secret = ts.create("zabbix", Role::User, None).unwrap();
        assert!(secret.starts_with(TOKEN_PREFIX), "a leaked token should be recognisable: {secret}");
        assert_eq!(ts.verify(&secret), Some(Role::User));
        let id = ts.list()[0].id.clone();
        ts.revoke(&id).unwrap();
        assert_eq!(ts.verify(&secret), None);
    }

    #[test]
    fn the_secret_is_never_stored() {
        let dir = std::env::temp_dir().join(format!("elasticpro-tok-{}", random_hex(8)));
        let path = dir.join("tokens.json");
        let ts = TokenStore::open(Some(path.clone()));
        let secret = ts.create("zabbix", Role::Guest, None).unwrap();
        let raw = std::fs::read_to_string(&path).unwrap();
        assert!(!raw.contains(&secret), "the token secret must not be on disk");
        assert!(TokenStore::open(Some(path.clone())).verify(&secret) == Some(Role::Guest));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn an_expired_token_stops_working() {
        let ts = TokenStore::open(None);
        let secret = ts.create("short-lived", Role::User, Some(0)).unwrap();
        // ttl of 0 days: expires_at == now, and expiry is >=, so it is already past.
        assert_eq!(ts.verify(&secret), None);
    }

    #[test]
    fn a_token_carries_a_role_like_anyone_else() {
        let ts = TokenStore::open(None);
        let guest = ts.create("dashboard", Role::Guest, None).unwrap();
        let role = ts.verify(&guest).unwrap();
        assert!(authorize(role, "ES", "GET", "/_cluster/health").is_ok());
        assert!(authorize(role, "ES", "GET", "/_cat/indices").is_err());
        assert!(authorize(role, "ES", "DELETE", "/idx").is_err());
    }

    #[test]
    fn tokens_expired_for_over_thirty_days_are_deleted_and_nothing_else() {
        let dir = std::env::temp_dir().join(format!("elasticpro-toksweep-{}", random_hex(8)));
        let path = dir.join("tokens.json");
        let ts = TokenStore::open(Some(path.clone()));
        let (old, recent, forever, live) = (
            ts.create("old", Role::User, Some(1)).unwrap(),
            ts.create("recent", Role::User, Some(20)).unwrap(),
            ts.create("forever", Role::Admin, None).unwrap(),
            ts.create("live", Role::Guest, Some(90)).unwrap(),
        );
        let t = now();
        let grace = 30 * 86_400;
        // 45 days on: "old" expired on day 1 (44 days ago), "recent" on day 20 (25 days ago).
        let at = t + 45 * 86_400;
        let dry = ts.sweep_expired(at, grace, true).unwrap();
        assert_eq!(dry.iter().map(|x| x.name.as_str()).collect::<Vec<_>>(), vec!["old"]);
        assert_eq!(ts.list().len(), 4, "a dry run deletes nothing");
        let gone = ts.sweep_expired(at, grace, false).unwrap();
        assert_eq!(gone.len(), 1);
        let names: Vec<String> = ts.list().into_iter().map(|x| x.name).collect();
        assert_eq!(names, vec!["recent", "forever", "live"]);
        // Kept: a token with no expiry, one still valid, and one expired less than 30 days ago.
        assert_eq!(ts.verify(&forever), Some(Role::Admin));
        assert_eq!(ts.verify(&live), Some(Role::Guest));
        assert_eq!(ts.verify(&old), None);
        let _ = recent;
        // Deleted for good: a restart does not bring it back.
        assert_eq!(TokenStore::open(Some(path.clone())).list().len(), 3);
        // Later, "recent" crosses the line too.
        assert_eq!(ts.sweep_expired(t + 51 * 86_400, grace, false).unwrap().len(), 1);
        assert!(!std::fs::read_to_string(&path).unwrap().contains("recent"));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
