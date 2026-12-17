//! A record of what people did, in a form a SIEM can ingest.
//!
//! One JSON object per line, ECS field names, appended to a file under the data dir and
//! kept in a small ring for the Accounts page. Since 0.3.113 it is also **the** record of
//! changes: the short `audit` line on stdout that `tools/hosted-check.sh` holds to "no GETs"
//! is derived from the same event ([`ActivityEvent::emit_audit_line`]), so the two streams
//! cannot say different things about one exchange. This one answers "what did this person
//! look at and try", reads included.
//!
//! What is never written: request bodies, passwords, tokens, session ids, or the `text`,
//! `password` and `secret` fields of any message. Events are built from a short list of
//! named fields rather than from the message, so a field somebody adds to a message later
//! cannot leak by being copied along.
//!
//! Writing must never hurt the request it describes. `record()` formats the line, puts it
//! in the in-memory ring and hands it to one dedicated writer thread over a bounded
//! channel; it never touches the disk and never waits. If the writer falls so far behind
//! that the channel is full the line is counted as dropped (one warning a minute at most)
//! rather than holding a request up. The writer owns the file, the rotation and the
//! reopen: an I/O error warns once and the log carries on, retrying the file on the next
//! event. A reopened file that does not end in a newline (a write cut short by a full
//! disk) gets one first, so a half line never merges with the next whole one.
//!
//! **Tamper evidence (0.3.113).** Every line the writer puts in the file carries
//! `prev_hash` and `hash`: `hash` is the SHA-256 of the line as written up to and including
//! `prev_hash` (the exact bytes, closed with `}`), and `prev_hash` is the previous line's
//! `hash`. The chain is made in the writer thread, in file order. An **anchor** line
//! (`event.action` `activity_log_anchor`) is written when the writer starts (continuing the
//! chain from the file's last line), at each rotation (the new file's first line carries the
//! rotated file's last hash), and wherever lines were lost — the queue was full, or a write
//! failed — with the count, so a gap is stated in the file rather than looking like an edit.
//! [`verify_file`] walks a file and names the first line that breaks the chain; the
//! `ACTIVITY_VERIFY` message runs it on the live file (docs/ACTIVITY-LOG.md). A chain detects
//! a line edited, inserted or removed inside the file; lines cut off its end are detected by
//! the copy that left the host (stdout, shipped by the log forwarder), which is why that copy
//! is on by default.
//!
//! **Fail closed (optional).** With `ACTIVITY_LOG_FAIL=closed` a change (a write to a
//! cluster, a configuration change, an account or token change) is refused while the file
//! cannot be written; see [`ActivityLog::writable`] and [`refuses_when_unwritable`].

use std::collections::VecDeque;
use std::fs::{File, OpenOptions};
use std::io::{Read as _, Seek as _, SeekFrom, Write as _};
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, Receiver, SyncSender, TrySendError};
use std::sync::Arc;
use std::time::{Duration, Instant};

use parking_lot::Mutex;
use serde_json::{json, Map, Value};
use sha2::{Digest, Sha256};

use crate::auth::{Caller, Edition};

/// Events the Accounts page can ask for. Older ones are still in the file.
pub const RING: usize = 1000;
pub const DEFAULT_MAX_MB: u64 = 50;
/// Rotated files kept besides the live one. 40 × 50 MB = 2 GB at most on disk: a year at up to
/// about 5.5 MB a day, which is some 12 000 events a day at the ~450 bytes a line measures —
/// several times what a team of twenty produces (polls are not recorded). Time decides before
/// size at that volume: `ACTIVITY_LOG_KEEP_DAYS` (365) removes older rotated files first. A busier
/// install raises this or keeps its year off the host (the forwarder); a rotation that has to
/// drop a file younger than the keep days says so in the log and the health payload.
pub const DEFAULT_KEEP: usize = 40;
/// Days a rotated file is kept (housekeeping, [`prune_rotated`]). One definition: housekeeping
/// reads it through [`keep_days_from`].
pub const DEFAULT_KEEP_DAYS: u64 = 365;
pub const FILE_NAME: &str = "activity.jsonl";
/// Lines waiting for the writer thread before new ones are dropped.
pub const QUEUE: usize = 10_000;
/// The action of a line the writer adds itself: start, rotation, lines lost.
pub const ANCHOR_ACTION: &str = "activity_log_anchor";
/// `prev_hash` of the first line of a chain with nothing before it.
pub const ZERO_HASH: &str = "0000000000000000000000000000000000000000000000000000000000000000";

/// Messages the pages send on a timer or on every navigation. They are not something a
/// person did, and at one a few seconds they would bury everything that was. Since 0.3.113
/// the three that change something (`NOTIFY_PUT`, `PLAY_SHARE_PUT`, `ABORT_REQUESTS`) are
/// recorded like any other change, timer or not.
const POLLS: &[&str] = &[
    "PING", "FLEET_STATE", "EVENTS_TICKET", "WHOAMI", "REQUEST_STATS", "NOTIFY_LIST",
    "POLICY_GET", "TUNNELS", "ZABBIX_METRICS", "SILENCE_LIST", "CLUSTER_DATASET", "BADGE",
    "ENABLE_NET_ERRORS", "ACTIVITY_LIST", "PINS", "OPEN_APP",
    // The Request Centre's housekeeping card reads this on a timer. (A manual run is a change:
    // since 0.3.113 it is recorded as the exchange too, besides the event with its counts.)
    "HOUSEKEEPING_GET",
    // A Play wall asks for its state each minute, and reads the shared measurements.
    "PLAY_STATE", "ACK_LIST", "PLAY_SHARE_GET", "LOGDELAY_BOARD",
    // Opening Planning reads the templates.
    "PLAN_TEMPLATES_GET",
    // The Request Centre's ElasticPro health tab reads it every 5 s while open (a read).
    "SYSTEM_HEALTH",
    // The Jobs page reads the registry and the run log on a timer (a read), and the settings.
    "JOBS_LIST", "JOB_SETTINGS_GET",
    // A run's details when its row is opened, and the slow searches every 30 s (reads).
    "JOB_RUN_DETAIL", "SLOW_SEARCHES",
    // Requests › Cost, read every 30 s while it is open (a read).
    "REQUEST_COST",
    // The Jobs page's health lines, read with it (a read).
    "HEALTH_HISTORY",
    // The Log availability map reads its notes whenever it opens or changes cluster (a read).
    "LOGMAP_NOTE_LIST",
    // The Snapshots page reads the measured snapshot sizes when it opens and after a Measure (a read).
    "REPO_SIZE_GET",
];

/// Changes that record their own event when they go through (`housekeeping_run`, with what it
/// removed): the exchange adds nothing then. Refused or failed, the exchange is recorded.
pub const SELF_RECORDED: &[&str] = &["HOUSEKEEPING_RUN"];

/// Message types that change something: each one, when it is not a read, also gets the short
/// `audit` line on stdout (derived from its activity event — [`ActivityEvent::emit_audit_line`]).
/// Moved here from the hosted bridge in 0.3.113 so there is one list.
pub const CHANGES: &[&str] = &["ES", "WRITE_UNLOCK", "TRUST_CERT", "UNTRUST_CERT", "TRUST_HOSTKEY",
    "UNTRUST_HOSTKEY", "CONFIG_WRITE", "FILE_WRITE", "CLUSTER_SAVE", "ZABBIX_CLUSTER_SAVE", "ZABBIX_CONFLICT_DECIDE",
    "AUTOMATIONS_SAVE", "FORGET", "ZABBIX_ROLEMAP_SET", "CREDENTIAL_SET", "CREDENTIAL_CLEAR", "CREDENTIAL_PROMOTE",
    "ZABBIX_LINK_SET", "ZABBIX_PAIR_BEGIN", "ZABBIX_UNPAIR", "HOUSEKEEPING_RUN", "SECRET_KEY_ROTATE",
    // A jump host's passphrase or password, and its tunnel built again with it.
    "TUNNEL_SECRET"];

/// Messages that only read. An explicit list (0.3.113): anything **not** on it, on [`POLLS`] or
/// on [`SIGN_INS`] counts as a change, so a message type added later is refused by
/// `ACTIVITY_LOG_FAIL=closed` until it is listed here — fail closed, never open. The test
/// `every_message_type_is_a_read_or_a_change` holds it to auth.rs `required_role`.
pub const READS: &[&str] = &[
    "ACK_LIST", "ACTIVITY_LIST", "ACTIVITY_VERIFY", "BACKUP_DOWNLOAD", "BACKUP_PREVIEW", "BACKUP_STATUS",
    "CLUSTER_META_GET", "CONFIG_HISTORY", "CONFIG_READ", "CONFIG_VIEW", "CREDENTIAL_STATUS", "DATA_ROUTING_GET",
    "DATA_ROUTING_STATUS", "DELAY_SINK_GET", "HEALTH_HISTORY", "HISTORY_QUERY", "HISTORY_STORE_GET",
    "HISTORY_STORE_TEST", "HOSTS_QUERY", "JOB_RUN_DETAIL", "JOB_SETTINGS_GET", "JOBS_LIST", "KEY_LIST",
    "LOGDELAY_BOARD", "LOGDELAY_CLUSTER", "LOGDELAY_DEVICE", "LOGDELAY_FIXES", "LOGDELAY_LOGTYPE",
    "LOGDELAY_REPORT_DAY", "LOGDELAY_REPORT_FILE", "LOGDELAY_REPORT_LIST", "LOGDELAY_REPORT_WEEK",
    "LOGDELAY_REPORT_XLSX", "LOGDELAY_SEARCH", "LOGDELAY_SETTINGS_GET", "LOGDELAY_SUMMARY", "LOGDELAY_TREND",
    "LOGMAP_NOTE_LIST", "MAIL_SETTINGS_GET", "MAIL_TEST", "OPEN", "PLAN_TEMPLATES_GET", "PLAY_CONFIG_GET",
    "PLAY_LINK_LIST", "PLAY_SHARE_GET", "PLAY_STATE", "PREFS_GET", "QUERY_LIST", "REFRESH", "REPORT_DOWNLOAD",
    "REPORT_JOBS", "REPORT_SCHEDULE_GET", "REPO_SIZE_GET", "REQUEST_COST", "REQUEST_LOG", "REQUEST_STATS",
    "SECRET_KEY_STATUS", "SLOW_SEARCHES", "SNAPSHOT_RUNNING", "SYSTEM_HEALTH", "TOKEN_LIST", "TUNNEL_RECONNECT",
    "USER_LIST", "USER_LOGINS", "VAULT_GET", "VOLUME_BREAKDOWN", "VOLUME_DAILY", "VOLUME_FIELDS_CHECK",
    "VOLUME_LAYOUT_GET", "VOLUME_MONTHLY", "VOLUME_MONTHLY_ALL", "VOLUME_PATTERN_CHECK", "ZABBIX_CLUSTERS",
    "ZABBIX_LINK_GET", "ZABBIX_LINK_TEST", "ZABBIX_ROLEMAP_GET", "ZABBIX_ROLEMAP_PREVIEW", "ZABBIX_SYNC_PREVIEW",
    "ZABBIX_USERS",
];

/// Signing in and out: never refused while the log cannot be written (an administrator locked
/// out could not fix the disk); still recorded in the ring and on stdout.
pub const SIGN_INS: &[&str] = &["LOGIN", "LOGOUT", "SSO_EXCHANGE", "SSO_ZABBIX", "BOOTSTRAP_ADMIN", "PLAY_EXCHANGE"];

/// Judged by what they carry, not by their type: `PRIME` hands the page's cluster list to the
/// core on every load. One that repeats what the core holds is a read; one that carries a
/// credential ([`prime_carries_credentials`]), or would leave the core holding anything else —
/// any cluster field, the jump hosts, the read-only or certificate switch, a credential taken
/// away (the core compares the state it would leave, `bridge.rs` `prime_changes_state`) — is a
/// change.
pub const BY_CONTENT: &[&str] = &["PRIME"];

/// Whether a `PRIME` carries a secret: a cluster's or the shared `Authorization` header, a jump
/// host's passphrase or password, or a withdrawn "no credential, on purpose" (`dropAnonymous`).
pub fn prime_carries_credentials(msg: &Value) -> bool {
    let text = |v: &Value| v.as_str().is_some_and(|s| !s.trim().is_empty());
    let any = |list: &str, fields: &[&str]| msg.get(list).and_then(Value::as_array)
        .is_some_and(|a| a.iter().any(|c| fields.iter().any(|f| c.get(*f).is_some_and(text))));
    msg.get("sharedAuthHeader").is_some_and(text)
        || any("clusters", &["authHeader"])
        || any("jumpHosts", &["passphrase", "password"])
        || msg.get("dropAnonymous").and_then(Value::as_array).is_some_and(|a| !a.is_empty())
}

/// Sign-ins and token changes: their `audit` line is the one the account handlers used to write
/// themselves (message `login` / `login refused` / `api token created` / `api token revoked`).
const ACCOUNT_LINES: &[&str] = &["LOGIN", "TOKEN_CREATE", "TOKEN_REVOKE"];

/// One thing somebody did, already reduced to what may be written down.
#[derive(Clone, Debug, Default)]
pub struct ActivityEvent {
    pub action: String,
    pub ok: bool,
    pub reason: Option<String>,
    pub error_code: Option<String>,
    /// The reply's `kind` when it failed (`forbidden`, `locked`, `bad_credentials` …).
    pub kind: Option<String>,
    pub user: Option<String>,
    pub role: Option<String>,
    pub target_user: Option<String>,
    pub source_ip: Option<IpAddr>,
    pub cluster: Option<String>,
    pub method: Option<String>,
    pub path: Option<String>,
    pub query: Option<String>,
    pub via: String,
    /// How the person proved who they are: `password`, `proxy`, `zabbix-sso` or `token`. Set
    /// on sign-ins, and on every exchange made with a proxy header or an API token.
    pub auth_method: Option<String>,
    pub edition: String,
    /// Extra structured facts, written under `elasticpro.detail` (housekeeping's counts).
    pub detail: Option<Value>,
    /// The type of the message, as sent (`ES`, `LOGIN` …): what the `audit` line names.
    pub msg_type: Option<String>,
    /// The API token's name or id a token change was about (never its secret).
    pub token: Option<String>,
}

fn category(action: &str) -> &'static str {
    match action {
        "login" | "logout" | "sso_exchange" | "sso_zabbix" | "bootstrap_admin" | "proxy_signin_refused" => "authentication",
        "proxy_account_created" => "iam",
        a if a.starts_with("user_") || a.starts_with("token_") => "iam",
        "es" | "prime" | "forget" => "database",
        a if a.starts_with("config_") || a.starts_with("zabbix_") || a.starts_with("policy_")
            || a.starts_with("delay_sink_") || a.starts_with("history_store_") || a.starts_with("key_") || a.starts_with("trust_")
            || a.starts_with("untrust_") || a.starts_with("plan_templates_") || a.starts_with("backup_")
            || a.starts_with("credential_") || a.starts_with("secret_key_") || a.starts_with("cluster_")
            || a == "file_write" || a == "write_unlock" => "configuration",
        _ => "process",
    }
}

/// Whether `ACTIVITY_LOG_FAIL=closed` refuses this message while the log cannot be written: a
/// write to a cluster (not a read — `guard::is_read`, the one definition), an account or token
/// change, and every configuration change. A read, a poll and a sign-in are never refused: a
/// sign-in refused would lock out the administrator who has to fix the disk, and it is still
/// recorded in the ring and on stdout.
///
/// Fail closed: a change is anything not explicitly a read ([`READS`], [`POLLS`]) or a sign-in
/// ([`SIGN_INS`]); [`CHANGES`] is checked first, so a type on both is a change.
pub fn refuses_when_unwritable(msg: &Value) -> bool {
    let t = msg.get("type").and_then(Value::as_str).unwrap_or("");
    if t == "ES" {
        let method = msg.get("method").and_then(Value::as_str).unwrap_or("GET");
        let path = msg.get("path").and_then(Value::as_str).unwrap_or("");
        return !crate::guard::is_read(method, path);
    }
    if CHANGES.contains(&t) {
        return true;
    }
    if t == "PRIME" {
        // The part that needs no state; the core adds "the list differs" (`refuse_with`).
        return prime_carries_credentials(msg);
    }
    !(READS.contains(&t) || POLLS.contains(&t) || SIGN_INS.contains(&t))
}

fn clip(s: &str, max: usize) -> String {
    s.chars().take(max).collect()
}

/// How the person behind an exchange proved who they are, when the exchange says.
fn auth_method_of(t: &str, via: &str) -> Option<&'static str> {
    match t {
        "LOGIN" | "BOOTSTRAP_ADMIN" => Some("password"),
        "SSO_ZABBIX" | "SSO_EXCHANGE" => Some("zabbix-sso"),
        _ => match via {
            "proxy" => Some("proxy"),
            "token" => Some("token"),
            _ => None,
        },
    }
}

impl ActivityEvent {
    /// The event for one exchange, or `None` for a background poll that went through. A
    /// poll that failed or was refused (a scoped user turned away from CLUSTER_DATASET, a
    /// dead session) is somebody probing and is recorded like anything else.
    pub fn from_exchange(
        msg: &Value, caller: Option<&Caller>, via: &str, source: Option<IpAddr>, reply: &Value, edition: Edition,
    ) -> Option<ActivityEvent> {
        let t = msg.get("type").and_then(Value::as_str).unwrap_or("");
        let ok = reply.get("ok").and_then(Value::as_bool).unwrap_or(false);
        // CHANGES first: a change is recorded even if it is also polled — except one that
        // writes its own event when it went through (with its counts).
        if t.is_empty() || (ok && ((POLLS.contains(&t) && !CHANGES.contains(&t)) || SELF_RECORDED.contains(&t))) {
            return None;
        }
        let s = |k: &str| msg.get(k).and_then(Value::as_str).map(str::trim).filter(|v| !v.is_empty());

        // A sign-in has no caller going in; the reply says who it made. A failed one has
        // neither, so the name that was typed is recorded — a run of them is the point.
        let reply_caller = reply.get("caller");
        let user = caller.map(|c| c.name.clone())
            .or_else(|| reply_caller.and_then(|c| c.get("name")).and_then(Value::as_str).map(String::from))
            .or_else(|| if t == "LOGIN" || t == "BOOTSTRAP_ADMIN" { s("name").map(|n| clip(n, 64)) } else { None });
        let role = caller.map(|c| c.role.as_str().to_string())
            .or_else(|| reply_caller.and_then(|c| c.get("role")).and_then(Value::as_str).map(String::from));

        let (mut path, mut query) = (None, None);
        if t == "ES" {
            if let Some(p) = s("path") {
                match p.split_once('?') {
                    Some((a, q)) => { path = Some(clip(a, 512)); query = Some(clip(q, 512)); }
                    None => path = Some(clip(p, 512)),
                }
            }
        }
        Some(ActivityEvent {
            action: t.to_ascii_lowercase(),
            ok,
            reason: if ok { None } else { reply.get("message").and_then(Value::as_str).map(|m| clip(m, 300)) },
            error_code: if ok { None } else { reply.get("errorCode").and_then(Value::as_str).map(String::from) },
            kind: if ok { None } else { reply.get("kind").and_then(Value::as_str).map(|k| clip(k, 64)) },
            user,
            role,
            // Whose account an administrator is changing. A name, never a credential.
            target_user: if t.starts_with("USER_") { s("name").map(|n| clip(n, 64)) } else { None },
            source_ip: source,
            cluster: s("clusterId").or_else(|| if t.starts_with("LOGMAP_NOTE_") { s("cluster") } else { None }).map(|c| clip(c, 128)),
            method: if t == "ES" { Some(s("method").unwrap_or("GET").to_ascii_uppercase()) } else { None },
            path,
            query,
            via: via.to_string(),
            auth_method: auth_method_of(t, via).map(String::from),
            edition: edition_name(edition).to_string(),
            detail: None,
            msg_type: Some(clip(t, 64)),
            token: match t {
                "TOKEN_CREATE" => s("name").map(|n| clip(n, 64)),
                "TOKEN_REVOKE" => s("id").map(|n| clip(n, 64)),
                _ => None,
            },
        })
    }

    /// Something the core did by itself — the request reaper closing a stuck record, the
    /// task reaper cancelling an orphaned search — recorded like an action, by "system".
    pub fn system(action: &str, edition: Edition, cluster: Option<&str>, method: Option<&str>, path: Option<&str>, reason: String) -> ActivityEvent {
        ActivityEvent {
            action: action.to_string(),
            ok: true,
            reason: Some(clip(&reason, 300)),
            user: Some("system".into()),
            cluster: cluster.map(|c| clip(c, 128)),
            method: method.map(String::from),
            path: path.map(|p| clip(p.split('?').next().unwrap_or(p), 512)),
            via: "system".into(),
            edition: edition_name(edition).to_string(),
            ..ActivityEvent::default()
        }
    }

    /// A sign-in the authenticating proxy vouched for, or refused (`via` and `authMethod`
    /// `proxy`): `login` (a session's worth of requests begins), `proxy_account_created` (the
    /// account made at the first identity-provider sign-in), `proxy_signin_refused`. Only the
    /// account name the proxy sent goes in, cleaned and clipped — never a header's other
    /// contents, a group list or a token.
    pub fn proxy(action: &str, ok: bool, user: Option<&str>, role: Option<&str>, source: Option<IpAddr>, edition: Edition) -> ActivityEvent {
        let name = user.map(|n| n.trim().chars().filter(|c| !c.is_control()).take(64).collect::<String>()).filter(|n| !n.is_empty());
        ActivityEvent {
            action: action.to_string(),
            ok,
            user: name,
            role: role.map(String::from),
            source_ip: source,
            via: "proxy".into(),
            auth_method: Some("proxy".into()),
            edition: edition_name(edition).to_string(),
            ..ActivityEvent::default()
        }
    }

    /// Whether this exchange also gets the short `audit` line on stdout: a change that is not a
    /// read, a sign-in, a token change.
    pub fn audited(&self) -> bool {
        let Some(t) = self.msg_type.as_deref() else { return false };
        if ACCOUNT_LINES.contains(&t) {
            return true;
        }
        if !CHANGES.contains(&t) {
            return false;
        }
        // The one definition of a read, so a search sent as POST is not audited as a write.
        !(t == "ES" && self.method.as_deref().is_none_or(|m| crate::guard::is_read(m, self.path.as_deref().unwrap_or(""))))
    }

    /// The short `audit` line, derived from this event (it used to be built a second time from
    /// the message in the hosted bridge). Field names and messages as before 0.3.113:
    /// `write` with `user role msg_type cluster method path ok kind`; `login` / `login refused`;
    /// `api token created` / `api token revoked`.
    pub fn emit_audit_line(&self) {
        let Some(t) = self.msg_type.as_deref() else { return };
        let user = self.user.as_deref().unwrap_or("-");
        let role = self.role.as_deref().unwrap_or("-");
        match t {
            "LOGIN" if self.ok => tracing::info!(target: "audit", user = %user, role = %role, via = self.auth_method.as_deref().unwrap_or("password"), "login"),
            "LOGIN" => tracing::warn!(target: "audit", user = %user, reason = self.kind.as_deref().unwrap_or(""), "login refused"),
            "TOKEN_CREATE" if self.ok => tracing::info!(target: "audit", user = %user, token = self.token.as_deref().unwrap_or(""), "api token created"),
            "TOKEN_REVOKE" if self.ok => tracing::info!(target: "audit", user = %user, token_id = self.token.as_deref().unwrap_or(""), "api token revoked"),
            "TOKEN_CREATE" | "TOKEN_REVOKE" => {}
            _ => {
                let path = match (&self.path, &self.query) {
                    (Some(p), Some(q)) => format!("{p}?{q}"),
                    (Some(p), None) => p.clone(),
                    _ => String::new(),
                };
                tracing::info!(
                    target: "audit",
                    user = %user,
                    role = %role,
                    msg_type = %t,
                    cluster = self.cluster.as_deref().unwrap_or("-"),
                    method = self.method.as_deref().unwrap_or(""),
                    path = %path,
                    ok = self.ok,
                    kind = self.kind.as_deref().unwrap_or(""),
                    "write"
                );
            }
        }
    }

    /// ECS-shaped, nested. `@timestamp` is stamped here, when the event is written.
    pub fn to_json(&self) -> Value {
        let mut o = Map::new();
        o.insert("@timestamp".into(), json!(rfc3339_now()));
        o.insert("event".into(), json!({
            "kind": "event",
            "category": [category(&self.action)],
            "action": self.action,
            "outcome": if self.ok { "success" } else { "failure" },
            "reason": self.reason,
        }));
        if self.error_code.is_some() || self.kind.is_some() {
            o.insert("error".into(), json!({ "code": self.error_code, "type": self.kind }));
        }
        let mut user = Map::new();
        if let Some(n) = &self.user { user.insert("name".into(), json!(n)); }
        if let Some(r) = &self.role { user.insert("roles".into(), json!([r])); }
        if let Some(t) = &self.target_user { user.insert("target".into(), json!({ "name": t })); }
        if !user.is_empty() { o.insert("user".into(), Value::Object(user)); }
        if let Some(ip) = self.source_ip { o.insert("source".into(), json!({ "ip": ip.to_string() })); }
        if let Some(m) = &self.method { o.insert("http".into(), json!({ "request": { "method": m } })); }
        if self.path.is_some() {
            o.insert("url".into(), json!({ "path": self.path, "query": self.query }));
        }
        o.insert("elasticpro".into(), json!({ "cluster": self.cluster, "via": self.via, "auth_method": self.auth_method,
                                               "edition": self.edition, "detail": self.detail, "token": self.token }));
        o.insert("service".into(), json!({ "name": "elasticpro", "version": env!("CARGO_PKG_VERSION") }));
        // Absent is absent: a null in a SIEM mapping is a field that exists and is empty.
        strip_nulls(&mut o);
        Value::Object(o)
    }
}

fn strip_nulls(m: &mut Map<String, Value>) {
    m.retain(|_, v| !v.is_null());
    for v in m.values_mut() {
        if let Value::Object(inner) = v { strip_nulls(inner); }
    }
    // An object left empty by the above (`error` with neither code nor type) is absent too.
    m.retain(|_, v| !matches!(v, Value::Object(o) if o.is_empty()));
}

fn edition_name(e: Edition) -> &'static str {
    match e { Edition::Portable => "portable", Edition::Installed => "installed", Edition::Hosted => "hosted" }
}

/// `ACTIVITY_LOG_KEEP_DAYS` from any source of variables: the one reading, for the writer (which
/// says when a rotation drops a file younger than this) and for housekeeping (which deletes older).
pub fn keep_days_from(get: impl Fn(&str) -> Option<String>) -> u64 {
    get("ELASTICPRO_ACTIVITY_LOG_KEEP_DAYS").and_then(|v| v.trim().parse::<u64>().ok()).filter(|n| *n <= 3650).unwrap_or(DEFAULT_KEEP_DAYS)
}

/// Where the log goes and how it turns over.
#[derive(Clone, Debug)]
pub struct ActivityConfig {
    pub path: Option<PathBuf>,
    pub max_bytes: u64,
    pub keep: usize,
    pub stdout: bool,
    /// `ACTIVITY_LOG_FAIL=closed`: refuse changes while the file cannot be written.
    pub fail_closed: bool,
    /// Days a rotated file is meant to be kept (`ACTIVITY_LOG_KEEP_DAYS`).
    pub keep_days: u64,
    /// The mode every log file is made with, set explicitly after creation so no umask narrows
    /// it (`ACTIVITY_LOG_MODE`): 0640 in [`AUDIT_DIR`], where a log shipper reads it by group,
    /// 0600 anywhere else.
    pub mode: u32,
}

/// The hosted audit directory: a volume of its own (deploy/docker-compose.yml), group-readable
/// by the log shipper's group (setgid, 2750). When it exists and `ACTIVITY_LOG` is unset the
/// log is written there, not into the data directory beside the files that hold secrets.
pub const AUDIT_DIR: &str = "/app/activity";

/// The log file's mode: `ACTIVITY_LOG_MODE` (octal, at most 0640: never world-readable, never
/// group-writable), else 0640 inside [`AUDIT_DIR`] and 0600 anywhere else.
pub fn mode_for(path: Option<&Path>, audit_dir: &Path, configured: Option<&str>) -> u32 {
    if let Some(m) = configured.and_then(|v| u32::from_str_radix(v.trim().trim_start_matches("0o"), 8).ok()) {
        return (m & 0o640) | 0o600;
    }
    if path.is_some_and(|p| p.starts_with(audit_dir)) { 0o640 } else { 0o600 }
}

impl ActivityConfig {
    /// From the environment. Off for the portable build unless a path is given: it has no
    /// one to account for, and it must not start writing beside the exe on its own. The
    /// hosted default is `<data>/activity.jsonl`, and every line is also written to stdout
    /// (`ACTIVITY_LOG_STDOUT`, on unless set to false) so the container log — and a log
    /// forwarder reading it — carries every event.
    pub fn from_env(data_dir: Option<&Path>, edition: Edition) -> ActivityConfig {
        ActivityConfig::from_lookup(data_dir, edition, |k| std::env::var(k).ok())
    }

    pub fn from_lookup(data_dir: Option<&Path>, edition: Edition, get: impl Fn(&str) -> Option<String>) -> ActivityConfig {
        ActivityConfig::from_lookup_in(data_dir, edition, Path::new(AUDIT_DIR), get)
    }

    /// `from_lookup` with the audit directory given (tests).
    pub fn from_lookup_in(data_dir: Option<&Path>, edition: Edition, audit_dir: &Path, get: impl Fn(&str) -> Option<String>) -> ActivityConfig {
        let var = |k: &str| get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let path = match var("ELASTICPRO_ACTIVITY_LOG") {
            Some(v) if v.eq_ignore_ascii_case("off") => None,
            Some(v) => Some(PathBuf::from(v)),
            None if edition == Edition::Portable => None,
            // Hosted with the audit volume mounted: there; otherwise the data directory, as before.
            None if edition == Edition::Hosted && audit_dir.is_dir() => Some(audit_dir.join(FILE_NAME)),
            None => data_dir.map(|d| d.join(FILE_NAME)),
        };
        let mode = mode_for(path.as_deref(), audit_dir, var("ELASTICPRO_ACTIVITY_LOG_MODE").as_deref());
        let off = |v: &str| matches!(v.to_ascii_lowercase().as_str(), "0" | "false" | "no" | "off");
        ActivityConfig {
            path,
            max_bytes: var("ELASTICPRO_ACTIVITY_LOG_MAX_MB").and_then(|v| v.parse::<u64>().ok()).unwrap_or(DEFAULT_MAX_MB).max(1) * 1024 * 1024,
            keep: var("ELASTICPRO_ACTIVITY_LOG_KEEP").and_then(|v| v.parse().ok()).unwrap_or(DEFAULT_KEEP),
            stdout: match var("ELASTICPRO_ACTIVITY_STDOUT") {
                Some(v) => !off(&v),
                None => edition != Edition::Portable,
            },
            fail_closed: var("ELASTICPRO_ACTIVITY_LOG_FAIL").is_some_and(|v| v.eq_ignore_ascii_case("closed")),
            keep_days: keep_days_from(&get),
            mode,
        }
    }
}

enum Msg {
    Line(String),
    /// Answered once everything queued before it has been written.
    Flush(SyncSender<()>),
}

/// What the writer thread and the recording side share.
#[derive(Default)]
struct Shared {
    /// Lines that never reached the writer because its queue was full.
    dropped: AtomicU64,
    /// Lines the writer had and could not write (an I/O error).
    write_failed: AtomicU64,
    /// The last attempt to write the file failed, and none has succeeded since.
    failing: AtomicBool,
    /// Rotations that had to delete a file younger than the keep days.
    retention_short: AtomicU64,
    /// Lines written to the file by this process.
    written: AtomicU64,
}

/// Security-relevant counts since start, for the Zabbix push (`zbx_push.rs`).
#[derive(Default)]
struct Security {
    failed_logins: AtomicU64,
    lockouts: AtomicU64,
    role_changes: AtomicU64,
    write_unlocks: AtomicU64,
    arms: AtomicU64,
    token_changes: AtomicU64,
    refused_unwritable: AtomicU64,
}

pub struct ActivityLog {
    cfg: ActivityConfig,
    ring: Mutex<VecDeque<Value>>,
    /// Events the list no longer holds; the file does, when there is one.
    rolled: AtomicU64,
    /// When this process began to hold them: nothing before it is in the list.
    since_ms: u64,
    tx: Option<SyncSender<Msg>>,
    shared: Arc<Shared>,
    last_drop_warn: Mutex<Option<Instant>>,
    last_drop_at: Mutex<Option<Instant>>,
    security: Security,
    /// The last chain check (`ACTIVITY_VERIFY`, or the hourly one), for the health payload.
    last_verify: Mutex<Option<Verified>>,
}

impl ActivityLog {
    pub fn new(cfg: ActivityConfig) -> ActivityLog {
        let shared = Arc::new(Shared::default());
        let tx = cfg.path.clone().and_then(|path| {
            let (tx, rx) = sync_channel::<Msg>(QUEUE);
            let w = Writer::new(cfg.clone(), path.clone(), shared.clone());
            match std::thread::Builder::new().name("activity-writer".into()).spawn(move || w.run(rx)) {
                Ok(_) => Some(tx),
                Err(e) => {
                    tracing::warn!(error = %e, path = %path.display(), "activity log writer did not start; the log is kept in memory only");
                    shared.failing.store(true, Ordering::Relaxed);
                    None
                }
            }
        });
        Self::with_sender_shared(cfg, tx, shared)
    }

    #[cfg(test)]
    fn with_sender(cfg: ActivityConfig, tx: Option<SyncSender<Msg>>) -> ActivityLog {
        Self::with_sender_shared(cfg, tx, Arc::new(Shared::default()))
    }

    fn with_sender_shared(cfg: ActivityConfig, tx: Option<SyncSender<Msg>>, shared: Arc<Shared>) -> ActivityLog {
        if cfg.fail_closed && cfg.path.is_none() {
            tracing::warn!("ACTIVITY_LOG_FAIL=closed with the activity log off: every change is refused until ACTIVITY_LOG names a file");
        }
        ActivityLog {
            cfg, ring: Mutex::new(VecDeque::new()), rolled: AtomicU64::new(0), since_ms: crate::fleet::now_ms(), tx, shared,
            last_drop_warn: Mutex::new(None), last_drop_at: Mutex::new(None), security: Security::default(), last_verify: Mutex::new(None),
        }
    }

    /// The file events are written to, if any.
    pub fn path(&self) -> Option<&Path> {
        self.cfg.path.as_deref()
    }

    /// Lines that never reached the writer because its queue was full.
    pub fn dropped(&self) -> u64 {
        self.shared.dropped.load(Ordering::Relaxed)
    }

    /// Lines the writer could not write (I/O errors).
    pub fn write_failed(&self) -> u64 {
        self.shared.write_failed.load(Ordering::Relaxed)
    }

    /// Lines lost from the file, either way: the one figure the health payload and Zabbix alert on.
    pub fn lost(&self) -> u64 {
        self.dropped() + self.write_failed()
    }

    pub fn fail_closed(&self) -> bool {
        self.cfg.fail_closed
    }

    /// Whether a line recorded now would reach the file: there is one, the last write to it
    /// worked, and the queue has not overflowed in the last ten seconds.
    pub fn writable(&self) -> bool {
        if self.cfg.path.is_none() || self.tx.is_none() {
            return false;
        }
        if self.shared.failing.load(Ordering::Relaxed) {
            return false;
        }
        self.last_drop_at.lock().is_none_or(|t| t.elapsed() >= Duration::from_secs(10))
    }

    /// Whether `msg` is refused now under `ACTIVITY_LOG_FAIL=closed`; counts it when it is.
    pub fn refuse(&self, msg: &Value) -> bool {
        self.refuse_with(msg, false)
    }

    /// Whether changes are being refused now (fail-closed and the file cannot be written): the
    /// caller then judges what needs state (a `PRIME` that changes the cluster list).
    pub fn refusing_changes(&self) -> bool {
        self.cfg.fail_closed && !self.writable()
    }

    /// [`ActivityLog::refuse`], with `changes`: the caller found that `msg` changes state.
    pub fn refuse_with(&self, msg: &Value, changes: bool) -> bool {
        if !self.refusing_changes() || !(changes || refuses_when_unwritable(msg)) {
            return false;
        }
        self.security.refused_unwritable.fetch_add(1, Ordering::Relaxed);
        true
    }

    pub fn record(&self, ev: ActivityEvent) {
        self.count_security(&ev);
        let v = ev.to_json();
        let mut line = v.to_string();
        line.push('\n');
        if self.cfg.stdout {
            tracing::info!(target: "activity", event = %line.trim_end(), "activity");
        }
        {
            let mut ring = self.ring.lock();
            if ring.len() == RING {
                ring.pop_front();
                self.rolled.fetch_add(1, Ordering::Relaxed);
            }
            ring.push_back(v);
        }
        let Some(tx) = &self.tx else { return };
        match tx.try_send(Msg::Line(line)) {
            Ok(()) => {}
            // The writer has gone (it never does while this log lives); nothing to do.
            Err(TrySendError::Disconnected(_)) => {}
            Err(TrySendError::Full(_)) => {
                let n = self.shared.dropped.fetch_add(1, Ordering::Relaxed) + 1;
                *self.last_drop_at.lock() = Some(Instant::now());
                let mut last = self.last_drop_warn.lock();
                if last.is_none_or(|t| t.elapsed() >= Duration::from_secs(60)) {
                    *last = Some(Instant::now());
                    tracing::warn!(dropped_total = n, "activity log writer is behind; lines are being dropped from the file (the Accounts page and stdout still have them)");
                }
            }
        }
    }

    fn count_security(&self, ev: &ActivityEvent) {
        let s = &self.security;
        let bump = |c: &AtomicU64| { c.fetch_add(1, Ordering::Relaxed); };
        match ev.action.as_str() {
            "login" | "sso_exchange" | "sso_zabbix" | "bootstrap_admin" | "proxy_signin_refused" if !ev.ok => {
                bump(&s.failed_logins);
                if ev.kind.as_deref() == Some("locked") {
                    bump(&s.lockouts);
                }
            }
            "user_set_locked" if ev.ok => bump(&s.lockouts),
            "user_set_role" | "user_unpin_role" | "user_add" | "user_remove" | "zabbix_rolemap_set" | "proxy_account_created" if ev.ok => bump(&s.role_changes),
            "write_unlock" if ev.ok => bump(&s.write_unlocks),
            "delay_sink_set" | "history_store_arm" if ev.ok => bump(&s.arms),
            "token_create" | "token_revoke" if ev.ok => bump(&s.token_changes),
            _ => {}
        }
    }

    /// Security counts since start, and the log's own health: what the Zabbix push sends and
    /// the health payload shows. Counters only ever rise; Zabbix takes the change per minute.
    pub fn security_figures(&self) -> Value {
        let s = &self.security;
        let g = |c: &AtomicU64| c.load(Ordering::Relaxed);
        let verify = self.last_verify.lock().clone();
        json!({
            "failedLogins": g(&s.failed_logins),
            "lockouts": g(&s.lockouts),
            "roleChanges": g(&s.role_changes),
            "writeUnlocks": g(&s.write_unlocks),
            "arms": g(&s.arms),
            "tokenChanges": g(&s.token_changes),
            "refusedAuditUnwritable": g(&s.refused_unwritable),
            "auditDropped": self.dropped(),
            "auditWriteFailed": self.write_failed(),
            "auditLost": self.lost(),
            "auditWritable": self.writable(),
            "auditRetentionShort": self.shared.retention_short.load(Ordering::Relaxed),
            // 1 the chain held at the last check, 0 it broke; absent: not checked yet.
            "auditChainOk": verify.as_ref().map(|v| u8::from(v.ok)),
            "auditChainCheckedAt": verify.as_ref().map(|v| v.checked_at),
        })
    }

    /// The log's state for the health payload (`SYSTEM_HEALTH`) and the state Accounts reads.
    pub fn status(&self) -> Value {
        json!({
            "file": self.cfg.path,
            "stdout": self.cfg.stdout,
            "failMode": if self.cfg.fail_closed { "closed" } else { "open" },
            "writable": self.writable(),
            "dropped": self.dropped(),
            "writeFailed": self.write_failed(),
            "lost": self.lost(),
            "written": self.shared.written.load(Ordering::Relaxed),
            "retentionShort": self.shared.retention_short.load(Ordering::Relaxed),
            "keep": self.cfg.keep,
            "keepDays": self.cfg.keep_days,
            "maxMb": self.cfg.max_bytes / (1024 * 1024),
            "lastVerify": self.last_verify.lock().as_ref().map(Verified::to_json),
        })
    }

    /// Check the chain of the live file now (after flushing what is queued) and keep the
    /// answer for the health payload. `None` without a file.
    pub fn verify_now(&self) -> Option<Verified> {
        let p = self.cfg.path.clone()?;
        self.flush();
        let v = verify_file(&p);
        *self.last_verify.lock() = Some(v.clone());
        Some(v)
    }

    /// Wait until every line recorded so far has been handed to the file. For tests and
    /// for a clean shutdown; a request never calls it.
    pub fn flush(&self) {
        let Some(tx) = &self.tx else { return };
        let (ack, wait) = sync_channel::<()>(1);
        if tx.send(Msg::Flush(ack)).is_ok() {
            let _ = wait.recv_timeout(Duration::from_secs(10));
        }
    }

    /// What `list` covers: the events this process holds, since when, and how many it has
    /// already let go. An empty list is "none since then", never "none".
    pub fn coverage(&self) -> Value {
        let ring = self.ring.lock();
        let rolled = self.rolled.load(Ordering::Relaxed);
        let since = if rolled > 0 { ring.front().and_then(|e| e.get("@timestamp").cloned()) } else { None };
        serde_json::json!({ "held": ring.len(), "max": RING, "rolledOut": rolled, "since": self.since_ms, "oldest": since,
                            "notInFile": self.lost() })
    }

    /// Newest first. `user` is a case-insensitive substring of the user name.
    pub fn list(&self, limit: usize, user: Option<&str>, failed_only: bool) -> Vec<Value> {
        let want = user.map(|u| u.trim().to_lowercase()).filter(|u| !u.is_empty());
        self.ring.lock().iter().rev()
            .filter(|e| !failed_only || e["event"]["outcome"] == "failure")
            .filter(|e| want.as_ref().is_none_or(|w| e["user"]["name"].as_str().is_some_and(|n| n.to_lowercase().contains(w.as_str()))))
            .take(limit)
            .cloned()
            .collect()
    }
}

/* ----------------------------------------- the chain ----------------------------------------- */

fn sha256_hex(b: &[u8]) -> String {
    hex::encode(Sha256::digest(b))
}

/// `body` (one JSON object, no newline) chained after `prev`: the line to write (with its
/// newline) and its hash. The hash covers the body with `"prev_hash"` appended as its last
/// field — the exact bytes, so checking it never re-serialises anything.
pub fn chain_line(body: &str, prev: &str) -> (String, String) {
    let open = body.trim_end().strip_suffix('}').unwrap_or(body);
    let sep = if open.trim_end().ends_with('{') { "" } else { "," };
    let covered = format!("{open}{sep}\"prev_hash\":\"{prev}\"}}");
    let h = sha256_hex(covered.as_bytes());
    let line = format!("{},\"hash\":\"{h}\"}}\n", &covered[..covered.len() - 1]);
    (line, h)
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.bytes().all(|b| b.is_ascii_hexdigit())
}

/// A written line taken apart: `(prev_hash, hash, hash_matches)`, or `None` for a line that
/// does not carry the chain at all.
fn unchain(line: &str) -> Option<(String, String, bool)> {
    let rest = line.strip_suffix("\"}")?;
    let (covered_open, h) = rest.rsplit_once(",\"hash\":\"")?;
    if !is_hex64(h) {
        return None;
    }
    let (_, prev) = covered_open.strip_suffix('"')?.rsplit_once("\"prev_hash\":\"")?;
    if !is_hex64(prev) {
        return None;
    }
    let covered = format!("{covered_open}}}");
    Some((prev.to_string(), h.to_string(), sha256_hex(covered.as_bytes()) == h))
}

/// What a chain check found.
#[derive(Clone, Debug, PartialEq)]
pub struct Verified {
    pub ok: bool,
    pub file: String,
    pub lines: u64,
    /// Lines before the chain began (written by a version before 0.3.113).
    pub legacy: u64,
    pub chained: u64,
    pub anchors: u64,
    /// Lines the file itself says were lost (anchors after a full queue or a failed write).
    pub stated_lost: u64,
    /// A line cut short by a failed write, followed by the anchor that says so: not an edit.
    pub torn: u64,
    /// The first line (1-based) that breaks the chain, and why.
    pub first_broken: Option<(u64, String)>,
    /// The first chained line's `prev_hash` and whether the previous file (`.1`) ends with it.
    pub starts_from: Option<String>,
    pub continues_previous: Option<bool>,
    /// The file starts with a rotation, and the file before it is gone with nothing recording
    /// that the server removed it (`activity.jsonl.link`).
    pub previous_missing: bool,
    pub last_hash: Option<String>,
    pub checked_at: u64,
}

impl Verified {
    pub fn to_json(&self) -> Value {
        json!({
            "ok": self.ok, "file": self.file, "lines": self.lines, "legacyLines": self.legacy, "chained": self.chained,
            "anchors": self.anchors, "statedLost": self.stated_lost, "torn": self.torn,
            "firstBroken": self.first_broken.as_ref().map(|(l, why)| json!({ "line": l, "reason": why })),
            "startsFrom": self.starts_from, "continuesPrevious": self.continues_previous, "previousMissing": self.previous_missing,
            "lastHash": self.last_hash, "checkedAt": self.checked_at,
        })
    }
}

/// Lines lost, as an anchor says (`elasticpro.detail.lost`), and whether it is one.
fn anchor_facts(line: &str) -> Option<(String, u64)> {
    let v: Value = serde_json::from_str(line).ok()?;
    if v["event"]["action"] != ANCHOR_ACTION {
        return None;
    }
    let d = &v["elasticpro"]["detail"];
    Some((d["reason"].as_str().unwrap_or("").to_string(), d["lost"].as_u64().unwrap_or(0)))
}

/// Walk `text` (a whole activity log file) and check the chain. Lines before the first chained
/// line are legacy; after it, every complete line must chain onto the one before, except a
/// line cut short by a failed write that the next line (an anchor) states. A trailing piece
/// with no newline is a write in progress and is not judged.
pub fn verify_text(text: &str, file: &str, previous_last: Option<&str>) -> Verified {
    let mut r = Verified { ok: true, file: file.to_string(), lines: 0, legacy: 0, chained: 0, anchors: 0, stated_lost: 0, torn: 0,
        first_broken: None, starts_from: None, continues_previous: None, previous_missing: false, last_hash: None,
        checked_at: crate::fleet::now_ms() };
    let complete = match text.rfind('\n') { Some(i) => &text[..=i], None => "" };
    let lines: Vec<&str> = complete.lines().collect();
    let mut prev: Option<String> = None;
    let mut i = 0;
    while i < lines.len() {
        let n = i as u64 + 1;
        let line = lines[i];
        r.lines += 1;
        match (unchain(line), &prev) {
            (None, None) => r.legacy += 1,
            (Some((p, h, good)), expected) => {
                if !good {
                    r.first_broken = Some((n, "the line does not match its hash (edited)".into()));
                    break;
                }
                match expected {
                    None => {
                        // Where the chain starts decides whether the file is whole at its head.
                        r.continues_previous = previous_last.map(|l| l == p);
                        r.starts_from = Some(p.clone());
                        let anchor = anchor_facts(line).map(|(why, _)| why);
                        let zero = p == ZERO_HASH;
                        if r.legacy > 0 && !(zero && anchor.as_deref() == Some("start")) {
                            // Unchained lines may only be what an older version wrote before the
                            // first start of this one, and that start begins from zero.
                            r.first_broken = Some((n, "unchained lines come before a chain that does not begin with a start from zero (lines inserted at the head)".into()));
                            break;
                        }
                        if r.continues_previous == Some(false) {
                            r.first_broken = Some((n, "the file does not continue from the previous file's last line (its head was cut, or the file was replaced)".into()));
                            break;
                        }
                        if !zero && previous_last.is_none() {
                            // Continuing from something that is not here. Only a rotation's
                            // first line may (its file is `.1`), and only when `.1` is there or
                            // the server noted removing it — then `previous_last` is known. A
                            // start, dropped or write_error anchor, or an event, here: the head
                            // was cut (a second start in a file cut down to it, for one).
                            if anchor.as_deref() == Some("rotation") {
                                r.previous_missing = true;
                                r.first_broken = Some((n, "the file begins with a rotation, but the file before it is gone and nothing recorded its removal".into()));
                            } else {
                                r.first_broken = Some((n, "the first line continues from a line that is not here and is not a rotation (its head was cut)".into()));
                            }
                            break;
                        }
                    }
                    Some(e) if *e != p => {
                        r.first_broken = Some((n, "prev_hash does not match the line before (a line was removed, inserted or reordered)".into()));
                        break;
                    }
                    Some(_) => {}
                }
                r.chained += 1;
                if let Some((_, lost)) = anchor_facts(line) {
                    r.anchors += 1;
                    r.stated_lost += lost;
                }
                prev = Some(h);
            }
            (None, Some(e)) => {
                // Torn by a failed write (or a crash) only when the next line is an anchor that
                // continues from the last good line.
                let next_ok = lines.get(i + 1).and_then(|l| unchain(l).map(|u| (u, anchor_facts(l))))
                    .is_some_and(|((p, _, good), a)| good && p == *e && a.is_some_and(|(why, _)| why == "write_error" || why == "start"));
                if next_ok {
                    r.torn += 1;
                } else {
                    r.first_broken = Some((n, "the line carries no hash where the chain had begun (inserted or edited)".into()));
                    break;
                }
            }
        }
        i += 1;
    }
    if r.first_broken.is_none() && r.chained == 0 && r.legacy > 0 {
        // Every start since 0.3.113 writes a chained anchor: a file with lines and no chain was
        // written before it — or replaced by one that was not written by this server.
        r.first_broken = Some((1, "no line carries the chain (written before 0.3.113, or replaced)".into()));
    }
    r.ok = r.first_broken.is_none();
    r.last_hash = prev;
    r
}

/// [`verify_text`] over a file — the live log or a rotated `.N` — with the last hash of the file
/// before it (`.1`, or `.N+1`) for the link; when that file is gone, a last hash the server noted
/// on removing it ([`note_removed`]) stands in, if it is the one this file continues from.
pub fn verify_file(path: &Path) -> Verified {
    let name = path.display().to_string();
    let text = match std::fs::read(path) {
        Ok(b) => String::from_utf8_lossy(&b).into_owned(),
        Err(e) => {
            let mut v = verify_text("", &name, None);
            v.ok = false;
            v.first_broken = Some((0, format!("cannot read the file: {e}")));
            return v;
        }
    };
    let (live, n) = live_and_number(path);
    let prev_file = numbered(&live, n + 1);
    let previous_last = if prev_file.exists() {
        last_hash_of(&prev_file)
    } else {
        first_prev(&text).filter(|p| removed_hashes(&live).contains(p))
    };
    verify_text(&text, &name, previous_last.as_deref())
}

/// The live log a path belongs to and its number (0 for the live file, N for `.N`).
fn live_and_number(path: &Path) -> (PathBuf, usize) {
    let name = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
    match name.rsplit_once('.') {
        Some((stem, num)) if !stem.is_empty() && !num.is_empty() && num.chars().all(|c| c.is_ascii_digit()) => {
            (path.with_file_name(stem), num.parse().unwrap_or(0))
        }
        _ => (path.to_path_buf(), 0),
    }
}

/// The `prev_hash` of the first chained line of `text`.
fn first_prev(text: &str) -> Option<String> {
    text.lines().find_map(unchain).map(|(p, _, _)| p)
}

/// Where the server notes the last hash of each log file it removes itself — a rotation pushing
/// the oldest out (`ACTIVITY_LOG_KEEP`, or the live file itself with 0), housekeeping
/// (`ACTIVITY_LOG_KEEP_DAYS`) — so the file that followed it still has a line to continue from:
/// `{log}.link`, `{removed: [{file, lastHash, at, by}]}`, the last 200.
pub fn link_path(live: &Path) -> PathBuf {
    let mut s = live.as_os_str().to_os_string();
    s.push(".link");
    PathBuf::from(s)
}

/// Before the server removes `removed`: note its last hash.
fn note_removed(live: &Path, removed: &Path, by: &str) {
    let Some(h) = last_hash_of(removed) else { return };
    let name = removed.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let mut list: Vec<Value> = std::fs::read(link_path(live)).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok())
        .and_then(|v| v["removed"].as_array().cloned()).unwrap_or_default();
    list.push(json!({ "file": name, "lastHash": h, "at": crate::fleet::now_ms(), "by": by }));
    let skip = list.len().saturating_sub(200);
    let body = json!({ "removed": list.split_off(skip) }).to_string();
    if let Err(e) = std::fs::write(link_path(live), body + "\n") {
        tracing::warn!(target: "audit", error = %e, "activity log: could not note the removed file's last hash; the next check will say its predecessor is missing");
    }
}

/// The last hashes [`note_removed`] kept, oldest first.
fn removed_hashes(live: &Path) -> Vec<String> {
    let Some(v) = std::fs::read(link_path(live)).ok().and_then(|b| serde_json::from_slice::<Value>(&b).ok()) else { return vec![] };
    v["removed"].as_array().into_iter().flatten()
        .filter_map(|e| e["lastHash"].as_str().filter(|h| is_hex64(h)).map(String::from)).collect()
}

/// The `hash` of the last complete line of `path`, if it carries one.
fn last_hash_of(path: &Path) -> Option<String> {
    let mut f = File::open(path).ok()?;
    let size = f.metadata().ok()?.len();
    let take = size.min(256 * 1024);
    f.seek(SeekFrom::Start(size - take)).ok()?;
    let mut buf = Vec::with_capacity(take as usize);
    f.read_to_end(&mut buf).ok()?;
    let text = String::from_utf8_lossy(&buf);
    let complete = &text[..text.rfind('\n')?];
    let last = complete.rsplit('\n').next()?;
    unchain(last).filter(|(_, _, good)| *good).map(|(_, h, _)| h)
}

/// The thread that owns the file.
struct Writer {
    cfg: ActivityConfig,
    path: PathBuf,
    file: Option<File>,
    size: u64,
    warned: bool,
    shared: Arc<Shared>,
    /// The hash of the last line in the file; `None` until the start anchor has been placed.
    last_hash: Option<String>,
    /// An anchor to write before the next line: (reason, lines lost, extra facts).
    pending: Option<(&'static str, u64, Value)>,
    /// How many queue-full drops the file has already been told about.
    told_dropped: u64,
    /// Lines that failed since the last anchor.
    failed_since: u64,
}

impl Writer {
    fn new(cfg: ActivityConfig, path: PathBuf, shared: Arc<Shared>) -> Writer {
        Writer { cfg, path, file: None, size: 0, warned: false, shared, last_hash: None, pending: Some(("start", 0, Value::Null)),
                 told_dropped: 0, failed_since: 0 }
    }

    fn run(mut self, rx: Receiver<Msg>) {
        // The start anchor goes in at once, not with the first event.
        self.write_pending();
        // Ends when the log is dropped and the last sender with it.
        while let Ok(m) = rx.recv() {
            match m {
                Msg::Line(l) => self.line(l.trim_end()),
                Msg::Flush(ack) => { let _ = ack.send(()); }
            }
        }
    }

    fn fail(&mut self, e: &std::io::Error, lines: u64) {
        // Once: a full disk would otherwise write a warning per click.
        if !self.warned {
            self.warned = true;
            tracing::warn!(error = %e, path = %self.path.display(), "activity log is not being written; requests carry on (ACTIVITY_LOG_FAIL=closed refuses changes meanwhile)");
        }
        self.shared.write_failed.fetch_add(lines, Ordering::Relaxed);
        self.shared.failing.store(true, Ordering::Relaxed);
        self.failed_since += lines;
        self.file = None;
    }

    fn ok(&mut self) {
        self.warned = false;
        self.shared.failing.store(false, Ordering::Relaxed);
        self.shared.written.fetch_add(1, Ordering::Relaxed);
    }

    fn anchor_body(&self, reason: &str, lost: u64, extra: &Value) -> String {
        let mut detail = json!({ "reason": reason, "lost": lost, "keepDays": self.cfg.keep_days });
        if let (Some(o), Some(x)) = (detail.as_object_mut(), extra.as_object()) {
            for (k, v) in x { o.insert(k.clone(), v.clone()); }
        }
        let ev = ActivityEvent { action: ANCHOR_ACTION.into(), ok: true, user: Some("system".into()), via: "system".into(),
                                 reason: Some(format!("activity log {reason}")), detail: Some(detail), ..ActivityEvent::default() };
        ev.to_json().to_string()
    }

    /// Write the pending anchor, if any. False when it could not be written (it stays pending).
    fn write_pending(&mut self) -> bool {
        let Some((reason, lost, extra)) = self.pending.clone() else { return true };
        let mut extra = if extra.is_object() { extra } else { json!({}) };
        if self.last_hash.is_none() {
            // The first line this process writes continues the chain from the file's last
            // complete line — read before the file is opened, which finishes a torn last line
            // with a newline — or, for an empty file, from the rotated file before it.
            let live_empty = std::fs::metadata(&self.path).map(|m| m.len() == 0).unwrap_or(true);
            let before = numbered(&self.path, 1);
            let prev = last_hash_of(&self.path).or_else(|| if !live_empty { None } else if before.exists() { last_hash_of(&before) } else { removed_hashes(&self.path).pop() });
            if let Some(o) = extra.as_object_mut() {
                o.insert("continues".into(), json!(prev.is_some()));
            }
            self.last_hash = Some(prev.unwrap_or_else(|| ZERO_HASH.to_string()));
        }
        if let Err(e) = self.ensure_open() {
            self.fail(&e, 0);
            return false;
        }
        let body = self.anchor_body(reason, lost, &extra);
        match self.append_chained(&body, true) {
            Ok(()) => {
                self.pending = None;
                true
            }
            Err(e) => {
                self.fail(&e, 0);
                false
            }
        }
    }

    fn line(&mut self, body: &str) {
        // Lines lost since the last line written — dropped by the queue, or failed — are
        // stated in the file first, by an anchor carrying the count.
        let dropped = self.shared.dropped.load(Ordering::Relaxed);
        let lost = self.failed_since + dropped.saturating_sub(self.told_dropped);
        if let Some((r, n, _)) = self.pending.as_mut() {
            if *r == "write_error" || *r == "dropped" || *r == "start" {
                *n = lost;
            }
        } else if lost > 0 {
            self.pending = Some((if self.failed_since > 0 { "write_error" } else { "dropped" }, lost, Value::Null));
        }
        if !self.write_pending() {
            self.fail(&std::io::Error::other("the anchor could not be written"), 1);
            return;
        }
        self.told_dropped = dropped;
        self.failed_since = 0;
        if let Err(e) = self.append_chained(body, false) {
            self.fail(&e, 1);
        }
    }

    fn ensure_open(&mut self) -> std::io::Result<()> {
        if self.file.is_none() {
            let (f, size) = open(&self.path, self.cfg.mode)?;
            self.file = Some(f);
            self.size = size;
        }
        Ok(())
    }

    /// Chain `body` onto the last line and append it, rotating first when it would not fit.
    /// The chain moves on only when the line was written.
    fn append_chained(&mut self, body: &str, anchor: bool) -> std::io::Result<()> {
        self.ensure_open()?;
        let prev = self.last_hash.clone().unwrap_or_else(|| ZERO_HASH.to_string());
        let (line, h) = chain_line(body, &prev);
        if self.size > 0 && self.size + line.len() as u64 > self.cfg.max_bytes && !anchor {
            self.file = None;
            let evicted = rotate(&self.path, self.cfg.keep)?;
            let short = evicted.filter(|age| self.cfg.keep_days > 0 && *age < self.cfg.keep_days);
            if let Some(age) = short {
                self.shared.retention_short.fetch_add(1, Ordering::Relaxed);
                tracing::warn!(target: "audit", age_days = age, keep_days = self.cfg.keep_days, keep = self.cfg.keep,
                    "activity log: a rotation deleted a file younger than ACTIVITY_LOG_KEEP_DAYS — raise ACTIVITY_LOG_KEEP or ACTIVITY_LOG_MAX_MB, or rely on the off-host copy");
            }
            let (f, size) = open(&self.path, self.cfg.mode)?;
            self.file = Some(f);
            self.size = size;
            // The new file begins with the rotation anchor, chained onto the rotated file's last line.
            let extra = json!({ "previousFile": numbered(&self.path, 1).file_name().and_then(|n| n.to_str()), "evictedAgeDays": evicted });
            let anchor = self.anchor_body("rotation", 0, &extra);
            self.write_raw_chained(&anchor)?;
            return self.write_raw_chained(body);
        }
        self.write_with(line, h)
    }

    fn write_raw_chained(&mut self, body: &str) -> std::io::Result<()> {
        let prev = self.last_hash.clone().unwrap_or_else(|| ZERO_HASH.to_string());
        let (line, h) = chain_line(body, &prev);
        self.write_with(line, h)
    }

    fn write_with(&mut self, line: String, h: String) -> std::io::Result<()> {
        let f = self.file.as_mut().ok_or_else(|| std::io::Error::other("not open"))?;
        // One write call per line, so a reader tailing the file never sees half of one.
        f.write_all(line.as_bytes())?;
        f.flush()?;
        self.size += line.len() as u64;
        self.last_hash = Some(h);
        self.ok();
        Ok(())
    }
}

/// Open for append (mode 0600 on creation) and report the size. A non-empty file that
/// does not end in a newline is finished off with one first.
fn open(path: &Path, mode: u32) -> std::io::Result<(File, u64)> {
    // The log may live in a directory of its own (a volume apart from the data, ACTIVITY_LOG):
    // made when missing, never assumed to be the data directory.
    if let Some(d) = path.parent().filter(|d| !d.as_os_str().is_empty() && !d.exists()) {
        std::fs::create_dir_all(d)?;
    }
    let mut o = OpenOptions::new();
    o.create(true).append(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    let mut f = o.open(path)?;
    // Set explicitly: the mode given at creation is narrowed by the process umask, and a file an
    // init step chmodded is put back. 0640 in the audit directory lets the shipper's group read.
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        f.set_permissions(std::fs::Permissions::from_mode(mode))?;
    }
    #[cfg(not(unix))]
    let _ = mode;
    let mut size = std::fs::metadata(path).map(|m| m.len()).unwrap_or(0);
    if size > 0 {
        let mut last = [0u8; 1];
        let mut r = File::open(path)?;
        r.seek(SeekFrom::Start(size - 1))?;
        r.read_exact(&mut last)?;
        if last[0] != b'\n' {
            f.write_all(b"\n")?;
            f.flush()?;
            size += 1;
        }
    }
    Ok((f, size))
}

fn numbered(path: &Path, n: usize) -> PathBuf {
    let mut s = path.as_os_str().to_os_string();
    s.push(format!(".{n}"));
    PathBuf::from(s)
}

/// activity.jsonl -> .1 -> .2 ... -> .keep, and whatever was in .keep is gone. Returns the age
/// in days of the file that was deleted to make room, if one was.
fn rotate(path: &Path, keep: usize) -> std::io::Result<Option<u64>> {
    if keep == 0 {
        note_removed(path, path, "rotation");
        std::fs::remove_file(path)?;
        return Ok(Some(0));
    }
    let last = numbered(path, keep);
    let evicted = std::fs::metadata(&last).ok().and_then(|m| m.modified().ok())
        .map(|t| std::time::SystemTime::now().duration_since(t).unwrap_or_default().as_secs() / 86_400);
    if evicted.is_some() {
        note_removed(path, &last, "rotation");
    }
    let _ = std::fs::remove_file(&last);
    for n in (1..keep).rev() {
        let from = numbered(path, n);
        if from.exists() {
            std::fs::rename(&from, numbered(path, n + 1))?;
        }
    }
    std::fs::rename(path, numbered(path, 1))?;
    Ok(evicted)
}

/// A rotated copy of the log that housekeeping found, or would delete.
#[derive(Clone, Debug, PartialEq)]
pub struct Rotated {
    pub path: PathBuf,
    pub bytes: u64,
    pub age_days: u64,
}

/// Whether `name` is `{base}.{n}` — the exact shape `rotate` produces, a counter from 1 up.
fn is_rotated_name(name: &str, base: &str) -> bool {
    name.strip_prefix(base).and_then(|r| r.strip_prefix('.')).is_some_and(|n| {
        !n.is_empty() && n.len() <= 4 && !n.starts_with('0') && n.bytes().all(|b| b.is_ascii_digit())
    })
}

/// Housekeeping: delete rotated copies of the activity log (`activity.jsonl.1`, `.2` …) that
/// were last written more than `keep_days` ago. The live file is never touched, nor is
/// anything that is not a plain file named exactly `{log name}.{number}` beside it — a
/// symlink with such a name included. `keep_days` of 0 does nothing: size rotation alone
/// decides, as it always has. With `dry_run` it only lists. Returns what went, oldest first.
pub fn prune_rotated(live: &Path, keep_days: u64, now: std::time::SystemTime, dry_run: bool) -> std::io::Result<Vec<Rotated>> {
    if keep_days == 0 {
        return Ok(vec![]);
    }
    let (Some(dir), Some(base)) = (live.parent(), live.file_name().and_then(|n| n.to_str())) else { return Ok(vec![]) };
    let dir = if dir.as_os_str().is_empty() { Path::new(".") } else { dir };
    let max = Duration::from_secs(keep_days.saturating_mul(86_400));
    let mut out = vec![];
    for e in std::fs::read_dir(dir)? {
        let Ok(e) = e else { continue };
        let name = e.file_name();
        let Some(name) = name.to_str() else { continue };
        if !is_rotated_name(name, base) {
            continue;
        }
        let Ok(md) = std::fs::symlink_metadata(e.path()) else { continue };
        if !md.file_type().is_file() {
            continue;
        }
        let age = md.modified().ok().and_then(|m| now.duration_since(m).ok()).unwrap_or_default();
        if age <= max {
            continue;
        }
        if !dry_run {
            note_removed(live, &e.path(), "housekeeping");
            if let Err(err) = std::fs::remove_file(e.path()) {
                tracing::warn!(target: "audit", file = %e.path().display(), error = %err, "housekeeping: could not delete a rotated activity log");
                continue;
            }
        }
        out.push(Rotated { path: e.path(), bytes: md.len(), age_days: age.as_secs() / 86_400 });
    }
    out.sort_by(|a, b| b.age_days.cmp(&a.age_days).then(a.path.cmp(&b.path)));
    Ok(out)
}

/// RFC 3339, UTC, milliseconds. No date library in this crate and one is not worth adding
/// for a format this fixed.
fn rfc3339_now() -> String {
    let d = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    rfc3339(d.as_secs() as i64, d.subsec_millis())
}

fn rfc3339(secs: i64, ms: u32) -> String {
    let (days, rem) = (secs.div_euclid(86_400), secs.rem_euclid(86_400));
    // Days since 1970-01-01 to a civil date (Hinnant's algorithm).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!("{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}.{ms:03}Z", rem / 3600, rem % 3600 / 60, rem % 60)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn caller(name: &str, role: crate::auth::Role) -> Caller {
        Caller { name: name.into(), role, must_change: false, scope: None, play: None }
    }

    fn ev(msg: Value, c: Option<&Caller>, reply: Value) -> Option<ActivityEvent> {
        ActivityEvent::from_exchange(&msg, c, "session", Some("10.1.2.3".parse().unwrap()), &reply, Edition::Hosted)
    }

    fn tmp(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("ep-activity-{tag}-{}-{}", std::process::id(), crate::auth::random_hex(4)));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn cfg(path: Option<PathBuf>, max_bytes: u64, keep: usize) -> ActivityConfig {
        ActivityConfig { path, max_bytes, keep, stdout: false, fail_closed: false, keep_days: DEFAULT_KEEP_DAYS, mode: 0o600 }
    }

    #[test]
    fn timestamp_is_rfc3339_utc() {
        assert_eq!(rfc3339(0, 0), "1970-01-01T00:00:00.000Z");
        assert_eq!(rfc3339(1_709_210_096, 42), "2024-02-29T12:34:56.042Z");
    }

    #[test]
    fn an_es_read_carries_the_ecs_keys() {
        let c = caller("asha", crate::auth::Role::User);
        let v = ev(json!({ "type": "ES", "clusterId": "prod", "method": "get", "path": "/_cat/indices?v=true" }), Some(&c), json!({ "ok": true }))
            .unwrap().to_json();
        assert!(v["@timestamp"].as_str().unwrap().ends_with('Z'));
        assert_eq!(v["event"]["kind"], "event");
        assert_eq!(v["event"]["category"], json!(["database"]));
        assert_eq!(v["event"]["action"], "es");
        assert_eq!(v["event"]["outcome"], "success");
        assert_eq!(v["user"]["name"], "asha");
        assert_eq!(v["user"]["roles"], json!(["user"]));
        assert_eq!(v["source"]["ip"], "10.1.2.3");
        assert_eq!(v["elasticpro"]["cluster"], "prod");
        assert_eq!(v["elasticpro"]["via"], "session");
        assert_eq!(v["http"]["request"]["method"], "GET");
        assert_eq!(v["url"]["path"], "/_cat/indices");
        assert_eq!(v["url"]["query"], "v=true");
        assert_eq!(v["service"]["name"], "elasticpro");
        assert_eq!(v["service"]["version"], env!("CARGO_PKG_VERSION"));
        assert!(v["event"].get("reason").is_none(), "absent fields are left out, not null");
    }

    #[test]
    fn a_failed_login_keeps_the_name_and_never_the_password() {
        let msg = json!({ "type": "LOGIN", "name": "  mallory  ", "password": "hunter2-secret", "session": "tok-abc", "text": "t", "secret": "s" });
        let e = ev(msg, None, json!({ "ok": false, "kind": "bad_credentials", "message": "no (E-AUTH)", "errorCode": "E-AUTH" })).unwrap();
        let line = e.to_json().to_string();
        assert!(!line.contains("hunter2") && !line.contains("tok-abc"), "{line}");
        let v: Value = serde_json::from_str(&line).unwrap();
        assert_eq!(v["user"]["name"], "mallory");
        assert_eq!(v["event"]["category"], json!(["authentication"]));
        assert_eq!(v["event"]["outcome"], "failure");
        assert_eq!(v["error"]["code"], "E-AUTH");
        assert!(v["event"]["reason"].as_str().unwrap().contains("no"));
    }

    #[test]
    fn user_changes_are_iam_and_name_the_target_not_the_password() {
        let c = caller("root", crate::auth::Role::Admin);
        let v = ev(json!({ "type": "USER_ADD", "name": "bob", "password": "pw-pw-pw-pw-pw", "role": "user" }), Some(&c), json!({ "ok": true })).unwrap().to_json();
        assert_eq!(v["event"]["category"], json!(["iam"]));
        assert_eq!(v["user"]["target"]["name"], "bob");
        assert!(!v.to_string().contains("pw-pw"));
    }

    #[test]
    fn every_message_type_is_a_read_or_a_change() {
        // Every type auth.rs knows: each is either on an explicit read list (or a sign-in), or a
        // change — and every name that looks like a read is on the list, so a read is never
        // refused by fail-closed for want of a listing.
        let src = include_str!("auth.rs");
        let body = &src[src.find("pub fn required_role").unwrap()..];
        let body = &body[..body.find("\n}\n").unwrap()];
        let types: std::collections::BTreeSet<&str> = body.split('"').skip(1).step_by(2)
            .filter(|t| t.len() > 1 && t.chars().all(|c| c.is_ascii_uppercase() || c.is_ascii_digit() || c == '_'))
            .collect();
        assert!(types.len() > 150, "parsed only {} types", types.len());
        let looks_read = |t: &str| ["_GET", "_LIST", "_STATUS", "_PREVIEW", "_VIEW", "_LOGINS", "_TEST", "_STATE", "_DOWNLOAD",
                                     "_HISTORY", "_BOARD", "_SEARCH", "_SUMMARY", "_DETAIL", "_CHECK"].iter().any(|s| t.ends_with(s));
        for t in &types {
            let msg = json!({ "type": t, "method": "GET", "path": "/" });
            let listed_read = READS.contains(t) || POLLS.contains(t) || SIGN_INS.contains(t);
            if looks_read(t) && !CHANGES.contains(t) {
                assert!(listed_read, "{t} looks like a read: list it in READS (or POLLS)");
            }
            if *t != "ES" && !BY_CONTENT.contains(t) {
                assert_eq!(refuses_when_unwritable(&msg), CHANGES.contains(t) || !listed_read, "{t}");
            }
        }
        for t in READS.iter().chain(POLLS).chain(SIGN_INS) {
            assert!(!CHANGES.contains(t), "{t} is both a read and a change");
        }
        // A type nobody listed is a change: refused while the log cannot be written.
        assert!(refuses_when_unwritable(&json!({ "type": "SOMETHING_NEW_SET" })));
        assert!(refuses_when_unwritable(&json!({ "type": "HOUSEKEEPING_RUN" })), "a change, though a timer reads its sibling");
        assert!(!refuses_when_unwritable(&json!({ "type": "ES", "method": "POST", "path": "/l/_search" })));
        assert!(refuses_when_unwritable(&json!({ "type": "ES", "method": "DELETE", "path": "/l" })));
        // A jump host's secret is a change; so is a PRIME that carries any credential.
        assert!(refuses_when_unwritable(&json!({ "type": "TUNNEL_SECRET", "jumpId": "j", "password": "x" })));
        assert!(!refuses_when_unwritable(&json!({ "type": "PRIME", "clusters": [{ "id": "a", "url": "https://a:9200" }] })),
                "a page load without secrets: the core compares the list");
        for carrying in [
            json!({ "type": "PRIME", "clusters": [{ "id": "a", "url": "https://a:9200", "authHeader": "Basic eDp5" }] }),
            json!({ "type": "PRIME", "clusters": [], "sharedAuthHeader": "ApiKey abc" }),
            json!({ "type": "PRIME", "clusters": [], "jumpHosts": [{ "id": "j", "host": "h", "user": "u", "passphrase": "p" }] }),
            json!({ "type": "PRIME", "clusters": [], "dropAnonymous": ["a"] }),
        ] {
            assert!(refuses_when_unwritable(&carrying), "{carrying}");
        }
        // An explicit empty header ("none, on purpose") carries no secret.
        assert!(!refuses_when_unwritable(&json!({ "type": "PRIME", "clusters": [{ "id": "a", "url": "u", "authHeader": "" }], "sharedAuthHeader": "" })));
    }

    #[test]
    fn polls_that_succeed_are_not_recorded() {
        for t in POLLS {
            assert!(ev(json!({ "type": t }), None, json!({ "ok": true })).is_none(), "{t}");
        }
        assert!(ev(json!({ "type": "REFRESH" }), None, json!({ "ok": true })).is_some());
    }

    #[test]
    fn a_poll_that_failed_is_recorded() {
        let c = caller("asha", crate::auth::Role::User);
        for t in ["CLUSTER_DATASET", "ZABBIX_METRICS", "FLEET_STATE"] {
            let e = ev(json!({ "type": t }), Some(&c), json!({ "ok": false, "kind": "forbidden", "message": "no (EP-110)", "errorCode": "EP-110" }))
                .unwrap_or_else(|| panic!("{t} refused must be recorded"));
            assert!(!e.ok);
            assert_eq!(e.action, t.to_ascii_lowercase());
            assert_eq!(e.error_code.as_deref(), Some("EP-110"));
        }
    }

    #[test]
    fn ring_is_capped_and_newest_first() {
        let log = ActivityLog::new(cfg(None, 1 << 20, 1));
        for i in 0..(RING + 5) {
            log.record(ActivityEvent { action: "es".into(), ok: true, user: Some(format!("u{i}")), ..Default::default() });
        }
        let all = log.list(usize::MAX, None, false);
        let cover = log.coverage();
        assert_eq!((cover["held"].as_u64(), cover["rolledOut"].as_u64()), (Some(RING as u64), Some(5)), "{cover}");
        assert!(cover["since"].as_u64() > Some(0) && cover["oldest"] == all[RING - 1]["@timestamp"], "{cover}");
        assert_eq!(all.len(), RING);
        assert_eq!(all[0]["user"]["name"], format!("u{}", RING + 4));
        assert_eq!(all[RING - 1]["user"]["name"], "u5");
        assert_eq!(log.list(3, Some("U10"), false).len(), 3);
    }

    #[test]
    fn failures_only_filter() {
        let log = ActivityLog::new(cfg(None, 1 << 20, 1));
        log.record(ActivityEvent { action: "es".into(), ok: true, ..Default::default() });
        log.record(ActivityEvent { action: "es".into(), ok: false, ..Default::default() });
        assert_eq!(log.list(10, None, true).len(), 1);
    }

    #[test]
    fn rotation_keeps_n_files_and_the_file_is_private() {
        let d = tmp("rot");
        let p = d.join(FILE_NAME);
        let log = ActivityLog::new(cfg(Some(p.clone()), 600, 2));
        for i in 0..40 {
            log.record(ActivityEvent { action: "es".into(), ok: true, user: Some(format!("u{i}")), ..Default::default() });
        }
        log.flush();
        assert!(p.exists() && numbered(&p, 1).exists() && numbered(&p, 2).exists());
        assert!(!numbered(&p, 3).exists(), "only two rotated files are kept");
        for f in [p.clone(), numbered(&p, 1)] {
            for l in std::fs::read_to_string(&f).unwrap().lines() {
                serde_json::from_str::<Value>(l).expect("every line is whole JSON");
            }
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(std::fs::metadata(&p).unwrap().permissions().mode() & 0o777, 0o600);
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn an_unwritable_path_does_not_stop_recording() {
        let d = tmp("bad");
        let log = ActivityLog::new(cfg(Some(d.join("no-such-dir").join(FILE_NAME)), 1 << 20, 1));
        log.record(ActivityEvent { action: "es".into(), ok: true, ..Default::default() });
        log.flush();
        assert_eq!(log.list(10, None, false).len(), 1);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_reopened_file_with_a_half_line_gets_its_newline_first() {
        let d = tmp("repair");
        let p = d.join(FILE_NAME);
        std::fs::write(&p, "{\"half\":\"written").unwrap();
        let log = ActivityLog::new(cfg(Some(p.clone()), 1 << 20, 1));
        log.record(ActivityEvent { action: "es".into(), ok: true, user: Some("whole".into()), ..Default::default() });
        log.flush();
        let text = std::fs::read_to_string(&p).unwrap();
        let lines: Vec<&str> = text.lines().collect();
        assert_eq!(lines.len(), 3, "{text}");
        assert!(serde_json::from_str::<Value>(lines[0]).is_err(), "the broken line stays on its own");
        assert_eq!(serde_json::from_str::<Value>(lines[1]).unwrap()["event"]["action"], ANCHOR_ACTION, "the start anchor");
        assert_eq!(serde_json::from_str::<Value>(lines[2]).unwrap()["user"]["name"], "whole");
        // A file that already ends in a newline is left alone: another start anchor, one event.
        drop(log);
        let log = ActivityLog::new(cfg(Some(p.clone()), 1 << 20, 1));
        log.record(ActivityEvent { action: "es".into(), ok: true, ..Default::default() });
        log.flush();
        assert_eq!(std::fs::read_to_string(&p).unwrap().lines().count(), 5);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_full_queue_drops_and_counts_without_blocking() {
        let d = tmp("full");
        let (tx, rx) = sync_channel::<Msg>(2);
        let log = ActivityLog::with_sender(cfg(Some(d.join(FILE_NAME)), 1 << 20, 1), Some(tx));
        for _ in 0..5 {
            log.record(ActivityEvent { action: "es".into(), ok: true, ..Default::default() });
        }
        assert_eq!(log.dropped(), 3);
        assert_eq!(log.list(10, None, false).len(), 5, "the ring still has every event");
        assert_eq!(rx.try_iter().count(), 2);
        let _ = std::fs::remove_dir_all(d);
    }

    fn aged(path: &Path, age_days: u64) {
        let f = OpenOptions::new().write(true).open(path).unwrap();
        f.set_modified(std::time::SystemTime::now() - Duration::from_secs(age_days * 86_400)).unwrap();
    }

    #[test]
    fn rotated_logs_older_than_the_keep_days_go_and_nothing_else() {
        let d = tmp("keepdays");
        let live = d.join(FILE_NAME);
        let write = |name: &str, age: u64| {
            let p = d.join(name);
            std::fs::write(&p, b"{}\n").unwrap();
            aged(&p, age);
        };
        write(FILE_NAME, 400); // the live file: old by mtime, never touched
        write("activity.jsonl.1", 5);
        write("activity.jsonl.2", 40);
        write("activity.jsonl.3", 100);
        // Not the exact shape `rotate` makes: all left alone, however old.
        for foreign in ["activity.jsonl.bak", "activity.jsonl.0", "activity.jsonl.01", "activity.jsonl.1.gz", "activity.jsonl.", "activity.jsonl.12345",
                        "other.jsonl.1", "activity.jsonl1", "activity.jsonl.1x", "notes.txt"] {
            write(foreign, 400);
        }
        let now = std::time::SystemTime::now();
        let dry = prune_rotated(&live, 30, now, true).unwrap();
        assert_eq!(dry.iter().map(|r| r.path.file_name().unwrap().to_str().unwrap()).collect::<Vec<_>>(), vec!["activity.jsonl.3", "activity.jsonl.2"]);
        assert!(d.join("activity.jsonl.3").exists(), "a dry run deletes nothing");
        let gone = prune_rotated(&live, 30, now, false).unwrap();
        assert_eq!(gone.len(), 2);
        assert_eq!((gone[0].age_days, gone[0].bytes), (100, 3));
        for kept in ["activity.jsonl", "activity.jsonl.1", "activity.jsonl.bak", "activity.jsonl.0", "activity.jsonl.01", "activity.jsonl.1.gz",
                     "activity.jsonl.", "activity.jsonl.12345", "other.jsonl.1", "activity.jsonl1", "activity.jsonl.1x", "notes.txt"] {
            assert!(d.join(kept).exists(), "{kept} must stay");
        }
        assert!(!d.join("activity.jsonl.2").exists() && !d.join("activity.jsonl.3").exists());
        // Off by default: 0 days is size rotation alone.
        assert!(prune_rotated(&live, 0, now, false).unwrap().is_empty());
        std::fs::remove_dir_all(&d).ok();
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_named_like_a_rotation_is_not_followed_or_deleted() {
        let d = tmp("keepdays-link");
        let victim = d.join("precious.db");
        std::fs::write(&victim, b"keep me").unwrap();
        aged(&victim, 400);
        std::os::unix::fs::symlink(&victim, d.join("activity.jsonl.1")).unwrap();
        let gone = prune_rotated(&d.join(FILE_NAME), 1, std::time::SystemTime::now(), false).unwrap();
        assert!(gone.is_empty());
        assert!(victim.exists() && d.join("activity.jsonl.1").symlink_metadata().is_ok());
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_housekeeping_event_carries_its_counts_under_elasticpro_detail() {
        let ev = ActivityEvent { action: "housekeeping_run".into(), ok: true, user: Some("system".into()), via: "schedule".into(),
            detail: Some(json!({ "items": 3 })), ..Default::default() };
        let v = ev.to_json();
        assert_eq!(v["event"]["action"], "housekeeping_run");
        assert_eq!(v["elasticpro"]["detail"]["items"], 3);
        let plain = ActivityEvent { action: "es".into(), ..Default::default() }.to_json();
        assert!(plain["elasticpro"].get("detail").is_none(), "absent is absent");
        // Reading the housekeeping card is a poll; a run writes its own event instead.
        let ok = ActivityEvent::from_exchange(&json!({ "type": "HOUSEKEEPING_GET" }), None, "session", None, &json!({ "ok": true }), Edition::Hosted);
        assert!(ok.is_none());
        let run = ActivityEvent::from_exchange(&json!({ "type": "HOUSEKEEPING_RUN" }), None, "session", None, &json!({ "ok": true }), Edition::Hosted);
        assert!(run.is_none(), "the run records itself, with counts");
        let refused = ActivityEvent::from_exchange(&json!({ "type": "HOUSEKEEPING_RUN" }), None, "session", None, &json!({ "ok": false, "kind": "forbidden" }), Edition::Hosted);
        assert!(refused.is_some(), "a refusal is somebody probing, and is recorded");
    }

    #[test]
    fn the_emergency_stop_is_recorded_under_the_callers_name_with_the_policy_changes() {
        let op = Caller { name: "olga".into(), role: crate::auth::Role::Operator, must_change: false, scope: None, play: None };
        for t in ["POLICY_PAUSE", "POLICY_RESUME"] {
            let ev = ActivityEvent::from_exchange(&json!({ "type": t, "minutes": 15 }), Some(&op), "session", None, &json!({ "ok": true }), Edition::Hosted)
                .expect("a stop is something a person did, not a poll");
            assert_eq!(ev.user.as_deref(), Some("olga"), "{t}");
            assert_eq!(ev.role.as_deref(), Some("operator"), "{t}");
            assert_eq!(category(&ev.action), category("policy_set"), "{t}: the same category as the rest of the policy");
            assert_eq!(category(&ev.action), "configuration");
        }
    }

    fn es(user: &str) -> ActivityEvent {
        ActivityEvent { action: "es".into(), ok: true, user: Some(user.into()), ..Default::default() }
    }

    #[test]
    fn every_line_is_chained_and_the_chain_verifies() {
        let d = tmp("chain");
        let p = d.join(FILE_NAME);
        // Two lines an older version wrote: legacy, before the chain.
        std::fs::write(&p, "{\"old\":1}\n{\"old\":2}\n").unwrap();
        let log = ActivityLog::new(cfg(Some(p.clone()), 1 << 20, 1));
        for i in 0..5 { log.record(es(&format!("u{i}"))); }
        let v = log.verify_now().unwrap();
        assert!(v.ok, "{v:?}");
        assert_eq!((v.lines, v.legacy, v.chained, v.anchors), (8, 2, 6, 1), "{v:?}");
        assert_eq!(v.starts_from.as_deref(), Some(ZERO_HASH));
        assert_eq!(log.status()["lastVerify"]["ok"], true);
        for l in std::fs::read_to_string(&p).unwrap().lines().skip(2) {
            let j: Value = serde_json::from_str(l).expect("still one JSON object a line");
            assert!(is_hex64(j["hash"].as_str().unwrap()) && is_hex64(j["prev_hash"].as_str().unwrap()));
        }
        // A restart continues the chain from the last line.
        drop(log);
        let log = ActivityLog::new(cfg(Some(p.clone()), 1 << 20, 1));
        log.record(es("after"));
        let v = log.verify_now().unwrap();
        assert!(v.ok && v.anchors == 2 && v.chained == 8, "{v:?}");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn an_edited_removed_or_inserted_line_is_named() {
        let d = tmp("tamper");
        let p = d.join(FILE_NAME);
        let log = ActivityLog::new(cfg(Some(p.clone()), 1 << 20, 1));
        for i in 0..4 { log.record(es(&format!("u{i}"))); }
        log.flush();
        let good = std::fs::read_to_string(&p).unwrap();
        let lines: Vec<String> = good.lines().map(String::from).collect();
        let write = |ls: &[String]| std::fs::write(&p, ls.join("\n") + "\n").unwrap();
        // Edited: the user's name changed on line 3.
        let mut edited = lines.clone();
        edited[2] = edited[2].replace("\"u1\"", "\"zz\"");
        write(&edited);
        let v = verify_file(&p);
        assert_eq!(v.first_broken.as_ref().map(|b| b.0), Some(3), "{v:?}");
        assert!(!v.ok && v.first_broken.unwrap().1.contains("edited"));
        // Removed: line 3 gone, so line 4 no longer follows line 2.
        let mut removed = lines.clone();
        removed.remove(2);
        write(&removed);
        let v = verify_file(&p);
        assert_eq!(v.first_broken.as_ref().map(|b| b.0), Some(3), "{v:?}");
        assert!(v.first_broken.unwrap().1.contains("removed"));
        // Inserted: a plain line in the middle of the chain.
        let mut inserted = lines.clone();
        inserted.insert(3, "{\"user\":{\"name\":\"ghost\"}}".into());
        write(&inserted);
        assert_eq!(verify_file(&p).first_broken.map(|b| b.0), Some(4));
        // Untouched: fine.
        write(&lines);
        assert!(verify_file(&p).ok);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_cut_head_a_replaced_file_and_lines_without_the_chain_are_all_named() {
        let d = tmp("headcut");
        let p = d.join(FILE_NAME);
        let log = ActivityLog::new(cfg(Some(p.clone()), 1 << 20, 1));
        for i in 0..5 { log.record(es(&format!("u{i}"))); }
        log.flush();
        drop(log);
        let good = std::fs::read_to_string(&p).unwrap();
        let lines: Vec<&str> = good.lines().collect();
        assert_eq!(lines.len(), 6, "a start anchor and five events");
        let text = |ls: &[&str]| ls.join("\n") + "\n";
        let broken_at = |t: &str, prev: Option<&str>| verify_text(t, "x", prev).first_broken.map(|b| b.0);
        // Whole: fine, with or without the previous file's last hash being unknown.
        assert!(verify_text(&good, "x", None).ok);
        // Head cut: the first two lines gone; the new first line continues from a line that is
        // not here and is no start or rotation.
        assert_eq!(broken_at(&text(&lines[2..]), None), Some(1));
        // A deleted middle line.
        let mut mid = lines.clone();
        mid.remove(3);
        assert_eq!(broken_at(&text(&mid), None), Some(4));
        // Replaced: a fresh file that starts from zero where the rotated file before it ended
        // with a real hash.
        let rotated_last = unchain(lines[5]).unwrap().1;
        assert_eq!(broken_at(&good, Some(&rotated_last)), Some(1), "a start from zero after a rotated file is a replacement");
        let v = verify_text(&good, "x", Some(&rotated_last));
        assert_eq!(v.continues_previous, Some(false));
        // Replaced by a file with no chain at all.
        assert_eq!(broken_at("{\"user\":{\"name\":\"a\"}}\n{\"user\":{\"name\":\"b\"}}\n", None), Some(1));
        // Unchained lines after the chain had begun.
        let mut after = lines.clone();
        after.push("{\"user\":{\"name\":\"ghost\"}}");
        assert_eq!(broken_at(&text(&after), None), Some(7));
        // Unchained lines before a chain that does not begin with a start from zero: put in front.
        let mut front = vec!["{\"old\":1}"];
        front.extend_from_slice(&lines[2..]);
        assert_eq!(broken_at(&text(&front), None), Some(2));
        // Unchained lines before a start from zero: what an older version wrote. Fine.
        let mut older = vec!["{\"old\":1}"];
        older.extend_from_slice(&lines);
        assert!(verify_text(&text(&older), "x", None).ok);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_file_cut_down_to_a_later_start_is_a_cut_head() {
        let d = tmp("cutstart");
        let p = d.join(FILE_NAME);
        let log = ActivityLog::new(cfg(Some(p.clone()), 1 << 20, 1));
        for i in 0..3 { log.record(es(&format!("u{i}"))); }
        log.flush();
        drop(log);
        // A restart: a second start anchor, continuing from the last line.
        let log = ActivityLog::new(cfg(Some(p.clone()), 1 << 20, 1));
        log.record(es("after"));
        log.flush();
        drop(log);
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(verify_text(&text, "x", None).ok);
        let lines: Vec<&str> = text.lines().collect();
        let second_start = lines.iter().enumerate().skip(1)
            .find(|(_, l)| anchor_facts(l).is_some_and(|(why, _)| why == "start")).map(|(i, _)| i).unwrap();
        let cut = lines[second_start..].join("\n") + "\n";
        let v = verify_text(&cut, "x", None);
        assert_eq!(v.first_broken.as_ref().map(|b| b.0), Some(1), "{v:?}");
        assert!(v.first_broken.unwrap().1.contains("head was cut"));
        // A dropped or write_error anchor at the head, continuing from nothing here: the same.
        let shared = Arc::new(Shared::default());
        let q = d.join("dropped.jsonl");
        let mut w = Writer::new(cfg(Some(q.clone()), 1 << 20, 1), q.clone(), shared.clone());
        w.write_pending();
        shared.dropped.store(2, Ordering::Relaxed);
        w.line(&es("b").to_json().to_string());
        let t = std::fs::read_to_string(&q).unwrap();
        let from_dropped = t.lines().skip(1).collect::<Vec<_>>().join("\n") + "\n";
        assert!(anchor_facts(from_dropped.lines().next().unwrap()).is_some_and(|(why, _)| why == "dropped"));
        assert_eq!(verify_text(&from_dropped, "x", None).first_broken.map(|b| b.0), Some(1));
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_rotated_file_that_vanished_is_named_unless_the_server_noted_removing_it() {
        let d = tmp("prevgone");
        let p = d.join(FILE_NAME);
        let log = ActivityLog::new(cfg(Some(p.clone()), 2000, 3));
        for i in 0..30 { log.record(es(&format!("u{i}"))); }
        log.flush();
        drop(log);
        assert!(verify_file(&p).ok);
        // Deleted by hand: the live file still begins with a rotation, from a file that is gone.
        let one = numbered(&p, 1);
        let kept = std::fs::read(&one).unwrap();
        std::fs::remove_file(&one).unwrap();
        let v = verify_file(&p);
        assert!(!v.ok && v.previous_missing, "{v:?}");
        assert!(v.first_broken.unwrap().1.contains("gone"));
        // Removed by housekeeping: it notes the last hash first, and the chain still holds.
        std::fs::write(&one, &kept).unwrap();
        let old = std::time::SystemTime::now() + Duration::from_secs(400 * 86_400);
        let gone = prune_rotated(&p, 30, old, false).unwrap();
        assert!(gone.iter().any(|r| r.path == one), "{gone:?}");
        assert!(link_path(&p).exists());
        let v = verify_file(&p);
        assert!(v.ok && !v.previous_missing && v.continues_previous == Some(true), "{v:?}");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn with_no_rotated_files_kept_the_chain_continues_through_the_note() {
        let d = tmp("keep0");
        let p = d.join(FILE_NAME);
        let log = ActivityLog::new(cfg(Some(p.clone()), 1500, 0));
        for i in 0..20 { log.record(es(&format!("u{i}"))); }
        log.flush();
        assert!(!numbered(&p, 1).exists() && link_path(&p).exists(), "keep 0: nothing rotated is kept, the last hash is");
        let v = log.verify_now().unwrap();
        assert!(v.ok && v.continues_previous == Some(true), "{v:?}");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_rotation_starts_the_new_file_with_an_anchor_that_continues_the_old_one() {
        let d = tmp("rotchain");
        let p = d.join(FILE_NAME);
        let log = ActivityLog::new(cfg(Some(p.clone()), 2000, 3));
        for i in 0..30 { log.record(es(&format!("u{i}"))); }
        let v = log.verify_now().unwrap();
        assert!(v.ok, "{v:?}");
        assert_eq!(v.continues_previous, Some(true), "the live file's first line chains onto .1's last: {v:?}");
        let first: Value = serde_json::from_str(std::fs::read_to_string(&p).unwrap().lines().next().unwrap()).unwrap();
        assert_eq!(first["elasticpro"]["detail"]["reason"], "rotation");
        assert!(verify_file(&numbered(&p, 1)).ok);
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn lines_dropped_by_a_full_queue_are_stated_in_the_file() {
        let d = tmp("dropanchor");
        let p = d.join(FILE_NAME);
        let shared = Arc::new(Shared::default());
        let mut w = Writer::new(cfg(Some(p.clone()), 1 << 20, 1), p.clone(), shared.clone());
        assert!(w.write_pending(), "the start anchor");
        w.line(&es("a").to_json().to_string());
        shared.dropped.store(3, Ordering::Relaxed);
        w.line(&es("b").to_json().to_string());
        w.line(&es("c").to_json().to_string());
        let v = verify_file(&p);
        assert!(v.ok, "{v:?}");
        assert_eq!((v.anchors, v.stated_lost, v.chained), (2, 3, 5), "{v:?}");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn a_failed_write_is_counted_stated_and_a_torn_line_is_not_tampering() {
        let d = tmp("torn");
        let p = d.join(FILE_NAME);
        let log = ActivityLog::new(cfg(Some(p.clone()), 1 << 20, 1));
        log.record(es("a"));
        log.flush();
        drop(log);
        // A crash cut the next line short.
        let mut f = OpenOptions::new().append(true).open(&p).unwrap();
        f.write_all(b"{\"@timestamp\":\"2026").unwrap();
        drop(f);
        let log = ActivityLog::new(cfg(Some(p.clone()), 1 << 20, 1));
        log.record(es("b"));
        let v = log.verify_now().unwrap();
        assert!(v.ok, "{v:?}");
        assert_eq!(v.torn, 1);
        // A writer whose file cannot be opened counts what it could not write, then says so.
        // (A plain file where its directory belongs: no directory can be made there.)
        let gone = d.join("later");
        std::fs::write(&gone, "").unwrap();
        let q = gone.join(FILE_NAME);
        let shared = Arc::new(Shared::default());
        let mut w = Writer::new(cfg(Some(q.clone()), 1 << 20, 1), q.clone(), shared.clone());
        assert!(!w.write_pending());
        w.line(&es("lost").to_json().to_string());
        assert_eq!(shared.write_failed.load(Ordering::Relaxed), 1);
        assert!(shared.failing.load(Ordering::Relaxed));
        std::fs::remove_file(&gone).unwrap();
        std::fs::create_dir_all(&gone).unwrap();
        w.line(&es("back").to_json().to_string());
        assert!(!shared.failing.load(Ordering::Relaxed));
        let v = verify_file(&q);
        assert!(v.ok && v.stated_lost == 1, "{v:?}");
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn fail_closed_refuses_changes_but_never_reads_or_sign_ins_while_the_file_is_unwritable() {
        let d = tmp("closed");
        // Under a plain file: no directory can be made there, so the log cannot be written.
        std::fs::write(d.join("blocker"), "").unwrap();
        let mut c = cfg(Some(d.join("blocker").join(FILE_NAME)), 1 << 20, 1);
        c.fail_closed = true;
        let log = ActivityLog::new(c);
        log.record(es("x"));
        log.flush();
        assert!(!log.writable());
        let refused = |m: Value| log.refuse(&m);
        assert!(refused(json!({ "type": "ES", "method": "DELETE", "path": "/logs-1" })));
        assert!(refused(json!({ "type": "USER_ADD", "name": "bob" })));
        assert!(refused(json!({ "type": "CONFIG_WRITE" })));
        assert!(refused(json!({ "type": "CLUSTER_SAVE" })));
        assert!(refused(json!({ "type": "SECRET_KEY_ROTATE" })));
        assert!(!refused(json!({ "type": "ES", "method": "GET", "path": "/_cat/indices" })));
        assert!(!refused(json!({ "type": "ES", "method": "POST", "path": "/logs-*/_search" })));
        assert!(!refused(json!({ "type": "LOGIN", "name": "a" })));
        assert!(!refused(json!({ "type": "USER_LIST" })));
        assert!(!refused(json!({ "type": "ACTIVITY_VERIFY" })));
        assert_eq!(log.security_figures()["refusedAuditUnwritable"], 5);
        // A jump host's secret, and a PRIME carrying a credential, are changes.
        assert!(refused(json!({ "type": "TUNNEL_SECRET", "jumpId": "j", "passphrase": "p" })));
        assert!(refused(json!({ "type": "PRIME", "clusters": [{ "id": "a", "url": "https://a", "authHeader": "Basic eDp5" }] })));
        // A PRIME without one goes through when it repeats what is held, not when the core found
        // that it changes the list (bridge.rs, prime_changes_state).
        let plain = json!({ "type": "PRIME", "clusters": [{ "id": "a", "url": "https://a" }] });
        assert!(log.refusing_changes());
        assert!(!log.refuse_with(&plain, false));
        assert!(log.refuse_with(&plain, true));
        assert_eq!(log.security_figures()["refusedAuditUnwritable"], 8);
        // Open (the default) never refuses.
        let open_log = ActivityLog::new(cfg(Some(d.join("blocker").join(FILE_NAME)), 1 << 20, 1));
        open_log.record(es("x"));
        open_log.flush();
        assert!(!open_log.refuse(&json!({ "type": "USER_ADD" })));
        std::fs::remove_dir_all(&d).ok();
    }

    #[test]
    fn hosted_defaults_keep_a_year_mirror_to_stdout_and_fail_open() {
        let none = |_: &str| None::<String>;
        let c = ActivityConfig::from_lookup(Some(Path::new("/app/data")), Edition::Hosted, none);
        assert_eq!(c.path.as_deref(), Some(Path::new("/app/data/activity.jsonl")));
        assert!(c.stdout && !c.fail_closed);
        assert_eq!((c.keep, c.keep_days, c.max_bytes), (DEFAULT_KEEP, 365, 50 * 1024 * 1024));
        let set = |k: &str| match k {
            "ELASTICPRO_ACTIVITY_STDOUT" => Some("0".into()),
            "ELASTICPRO_ACTIVITY_LOG_FAIL" => Some("closed".into()),
            "ELASTICPRO_ACTIVITY_LOG_KEEP_DAYS" => Some("400".into()),
            _ => None,
        };
        let c = ActivityConfig::from_lookup(Some(Path::new("/d")), Edition::Hosted, set);
        assert!(!c.stdout && c.fail_closed && c.keep_days == 400);
        assert!(!ActivityConfig::from_lookup(None, Edition::Portable, none).stdout, "the portable build stays quiet");
    }

    #[test]
    fn the_log_can_live_in_a_directory_of_its_own() {
        let d = tmp("own-dir");
        let file = d.join("audit-volume").join("activity.jsonl");
        let at = file.display().to_string();
        let c = ActivityConfig::from_lookup(Some(Path::new("/app/data")), Edition::Hosted,
                                            |k: &str| (k == "ELASTICPRO_ACTIVITY_LOG").then(|| at.clone()));
        assert_eq!(c.path.as_deref(), Some(file.as_path()), "ACTIVITY_LOG names the file, wherever it is");
        let (_, size) = open(&file, 0o600).unwrap();
        assert_eq!(size, 0);
        assert!(file.exists(), "its directory is made when missing");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    #[cfg(unix)]
    fn in_the_audit_directory_every_file_is_group_readable_rotation_included() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let d = tmp("audit-dir");
        let audit = d.join("activity");
        std::fs::create_dir_all(&audit).unwrap();
        std::fs::set_permissions(&audit, std::fs::Permissions::from_mode(0o2750)).unwrap();
        // Unset ACTIVITY_LOG on hosted with the audit volume there: the log goes into it, 0640.
        let c = ActivityConfig::from_lookup_in(Some(&d.join("data")), Edition::Hosted, &audit, |_: &str| None);
        let file = audit.join(FILE_NAME);
        assert_eq!(c.path.as_deref(), Some(file.as_path()));
        assert_eq!(c.mode, 0o640);
        assert_eq!(mode_for(Some(&d.join("x.jsonl")), &audit, None), 0o600, "anywhere else stays private");
        assert_eq!(mode_for(Some(&file), &audit, Some("600")), 0o600, "ACTIVITY_LOG_MODE decides");
        assert_eq!(mode_for(Some(&file), &audit, Some("0777")), 0o640, "never world-readable or group-writable");
        assert!(ActivityConfig::from_lookup_in(Some(&d.join("data")), Edition::Hosted, &d.join("absent"), |_: &str| None)
            .path.unwrap().starts_with(d.join("data")), "no audit volume: the data directory, as before");

        // Created 0600 (OpenOptions), so 0640 below proves the mode is set explicitly afterwards,
        // which no umask can narrow.
        let mut cfg = c.clone();
        cfg.max_bytes = 600;
        cfg.keep = 3;
        let log = ActivityLog::new(cfg);
        for i in 0..12 {
            log.record(ActivityEvent { action: format!("test_{i}"), ok: true, ..ActivityEvent::default() });
        }
        log.flush();
        assert!(numbered(&file, 1).exists(), "a rotation happened");
        let mode = |p: &Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o7777;
        assert_eq!(mode(&file), 0o640, "the file made after the rotation is group-readable");
        assert_eq!(mode(&numbered(&file, 1)), 0o640);
        let dir_gid = std::fs::metadata(&audit).unwrap().gid();
        assert_eq!(std::fs::metadata(&file).unwrap().gid(), dir_gid, "the setgid directory's group is the file's");
        let text = std::fs::read_to_string(&file).unwrap();
        let first: Value = serde_json::from_str(text.lines().next().unwrap()).unwrap();
        assert_eq!(first["event"]["action"], ANCHOR_ACTION, "the new file starts with the rotation anchor");
        assert_eq!(first["elasticpro"]["detail"]["reason"], "rotation");
        assert!(verify_file(&file).ok, "and its chain holds");
        std::fs::remove_dir_all(d).ok();
    }

    #[test]
    fn the_audit_line_comes_from_the_event_and_names_sign_in_methods() {
        let c = caller("root", crate::auth::Role::Admin);
        let del = ev(json!({ "type": "ES", "clusterId": "p", "method": "DELETE", "path": "/old?x=1" }), Some(&c), json!({ "ok": true })).unwrap();
        assert!(del.audited());
        let read = ev(json!({ "type": "ES", "method": "POST", "path": "/l/_search" }), Some(&c), json!({ "ok": true })).unwrap();
        assert!(!read.audited(), "a search sent as POST is a read");
        assert!(ev(json!({ "type": "CLUSTER_SAVE" }), Some(&c), json!({ "ok": false, "kind": "forbidden" })).unwrap().audited());
        let login = ev(json!({ "type": "LOGIN", "name": "root" }), None, json!({ "ok": true, "caller": { "name": "root", "role": "admin" } })).unwrap();
        assert!(login.audited());
        assert_eq!(login.to_json()["elasticpro"]["auth_method"], "password");
        let sso = ActivityEvent::from_exchange(&json!({ "type": "SSO_ZABBIX" }), None, "sso", None, &json!({ "ok": true }), Edition::Hosted).unwrap();
        assert_eq!(sso.auth_method.as_deref(), Some("zabbix-sso"));
        let proxied = ActivityEvent::from_exchange(&json!({ "type": "REFRESH" }), Some(&c), "proxy", None, &json!({ "ok": true }), Edition::Hosted).unwrap();
        assert_eq!(proxied.auth_method.as_deref(), Some("proxy"));
        let tok = ActivityEvent::from_exchange(&json!({ "type": "TOKEN_CREATE", "name": "zbx", "secret": "nope" }), Some(&c), "session", None,
            &json!({ "ok": true, "secret": "s3cr3t" }), Edition::Hosted).unwrap();
        assert!(tok.audited() && tok.token.as_deref() == Some("zbx"));
        assert!(!tok.to_json().to_string().contains("s3cr3t"));
        // The changes that were once filed as polls are recorded now.
        for t in ["NOTIFY_PUT", "PLAY_SHARE_PUT", "ABORT_REQUESTS"] {
            assert!(ev(json!({ "type": t }), Some(&c), json!({ "ok": true })).is_some(), "{t}");
        }
    }

    #[test]
    fn security_counts_follow_the_events() {
        let log = ActivityLog::new(cfg(None, 1 << 20, 1));
        let c = caller("root", crate::auth::Role::Admin);
        log.record(ev(json!({ "type": "LOGIN", "name": "x" }), None, json!({ "ok": false, "kind": "bad_credentials" })).unwrap());
        log.record(ev(json!({ "type": "LOGIN", "name": "x" }), None, json!({ "ok": false, "kind": "locked" })).unwrap());
        log.record(ev(json!({ "type": "USER_SET_ROLE", "name": "bob" }), Some(&c), json!({ "ok": true })).unwrap());
        log.record(ev(json!({ "type": "WRITE_UNLOCK" }), Some(&c), json!({ "ok": true })).unwrap());
        log.record(ev(json!({ "type": "HISTORY_STORE_ARM" }), Some(&c), json!({ "ok": true })).unwrap());
        let f = log.security_figures();
        assert_eq!((f["failedLogins"].as_u64(), f["lockouts"].as_u64(), f["roleChanges"].as_u64(), f["writeUnlocks"].as_u64(), f["arms"].as_u64()),
                   (Some(2), Some(1), Some(1), Some(1), Some(1)), "{f}");
        assert!(f.get("auditChainOk").is_none_or(Value::is_null), "not checked is unknown, not zero");
    }
}
