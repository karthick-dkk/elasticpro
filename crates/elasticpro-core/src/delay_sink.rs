//! The log-delay measurement job, run by the core on a timer.
//!
//! This is the first thing in the product that talks to a cluster without a person
//! pressing something, and the first that writes without one. Both are deliberate, both
//! are narrow, and the shape of the exception matters more than the feature does:
//!
//! * **Hosted only.** `Edition::Hosted` is the bridge running as a daemon — the only
//!   edition still there at three in the morning. A timer in the page would tick only
//!   while somebody had a tab open, which on a server is nobody, so "every two hours"
//!   would be a promise the implementation could not keep. Portable and Installed do
//!   not schedule at all; the Log delay page is how they measure.
//! * **Still gated twice.** `guard.rs` says a write leaves this process only when the
//!   config permits writes, or when an operator unlocked the session and asked for that
//!   one request by hand. The session unlock is deliberately never persisted, so a
//!   background task can never hold it. This job therefore takes the other gate: it
//!   refuses to run while the config is read-only, and it refuses to run until an
//!   admin has armed it. Two decisions, both made by a person, neither of them here.
//! * **It measures; it does not judge.** The document carries `delay_minutes` and the
//!   two timestamps it came from. Whether 41 minutes is DELAYED is a threshold, and
//!   thresholds are presentation: they live in `ui/js/core/log-delay.js`, once, and are
//!   applied when the data is read back. Porting `classify()` here would put one rule
//!   in two languages, which is this codebase's named recurring failure.
//! * **It borrows credentials; it does not keep any.** Both the clusters measured and
//!   the cluster written to are ids of clusters the core can reach (Zabbix hosts or primed),
//!   with the same secrets, the same jump hosts and the same pinned certificates. A
//!   sealed config that nobody has opened yet has no credentials to lend, so the run is
//!   skipped and says so. An unmeasured cluster is unknown, not zero.
//!
//! ```text
//!   tick (60s)
//!     └── due? ──no──▶ nothing
//!          │yes
//!          ├── armed? primed? writes allowed? ──no──▶ record why, try again next tick
//!          │
//!          ├── for each target cluster (logdelay::collect)
//!          │     ├── composite(device) + top_hits(1)    page by page, after_key, nothing cut
//!          │     ├── delay = arrival − event            per device
//!          │     └── either timestamp unreadable ──▶ "can't measure", never 0
//!          │
//!          └── built-in store; bulk into the destination, _id = cluster|device|hour
//! ```
//!
//! The `_id` is deterministic on purpose. A run that repeats — a short interval, a
//! restart, an admin pressing the button twice — overwrites its own rows instead of
//! adding new ones, so the index cannot fill with duplicates of one measurement.

use crate::http::EsRequest;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

/// How the job is described. Set by an admin through `DELAY_SINK_SET`, stored next to
/// the other core state in the data directory.
#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct SinkConfig {
    /// False — the default — means the timer looks at this, finds it disarmed, and does
    /// nothing. An upgrade cannot start writing on its own.
    #[serde(default)]
    pub enabled: bool,
    /// Which cluster (Zabbix host or primed) receives the measurements. Naming a cluster rather than a
    /// URL is what keeps this from inventing a second place to store a password.
    #[serde(default)]
    pub sink_cluster_id: String,
    /// Which clusters to measure (`targets`). Empty means every cluster the core can reach
    /// (Zabbix hosts and primed ones) except the sink itself.
    #[serde(default)]
    pub clusters: Vec<String>,
    /// Indices are `<prefix>-YYYY.MM`, matching the tool this is ported from.
    #[serde(default = "default_prefix")]
    pub index_prefix: String,
    #[serde(default = "default_hours")]
    pub every_hours: u64,
    /// The indices to measure, and the fields to measure them by. Same names the UI
    /// resolves in `log-delay.js`; left unset, the same defaults apply.
    #[serde(default = "default_pattern")]
    pub index_pattern: String,
    #[serde(default = "default_device_field")]
    pub device_field: String,
    #[serde(default = "default_event_fields")]
    pub event_time_fields: Vec<String>,
    #[serde(default = "default_arrival_field")]
    pub arrival_field: String,
    /// A bound on devices per cluster per run (*Max devices per run*, 1–100 000). The devices
    /// are read in composite pages of at most 1000, so the bound is on the run's length and
    /// what it keeps, not on one request; reaching it is said in the run log and on the page.
    #[serde(default = "default_max_devices")]
    pub max_devices: u64,
    /// Where the measurements go: a monitored cluster (`sink_cluster_id`, as before 0.3.53)
    /// or the history store (`<history prefix>-delay-YYYY.MM`, under the store's own two
    /// gates). Absent in a file written before it: a monitored cluster, unchanged.
    #[serde(default, skip_serializing_if = "Destination::is_cluster")]
    pub destination: Destination,
}

/// Where the scheduled measurement writes.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Destination {
    #[default]
    Cluster,
    History,
    /// Nowhere but the built-in store (0.3.57): the server keeps the measurements, periods and
    /// daily totals in its data directory and writes to no cluster at all. Needs only arming
    /// and a cluster to read (a Zabbix host or a primed one).
    Builtin,
}

impl Destination {
    pub fn is_cluster(&self) -> bool {
        *self == Destination::Cluster
    }
}

fn default_prefix() -> String { "elasticpro-log-delay".into() }
fn default_hours() -> u64 { 2 }
fn default_pattern() -> String { "logstash-*".into() }
fn default_device_field() -> String { "src_hostname.keyword".into() }
fn default_arrival_field() -> String { "@timestamp".into() }
fn default_event_fields() -> Vec<String> {
    vec!["ingested_time".into(), "event_created".into(), "event.created".into()]
}
fn default_max_devices() -> u64 { 20_000 }

impl Default for SinkConfig {
    fn default() -> SinkConfig {
        SinkConfig {
            enabled: false,
            sink_cluster_id: String::new(),
            clusters: Vec::new(),
            index_prefix: default_prefix(),
            every_hours: default_hours(),
            index_pattern: default_pattern(),
            device_field: default_device_field(),
            event_time_fields: default_event_fields(),
            arrival_field: default_arrival_field(),
            max_devices: default_max_devices(),
            destination: Destination::Cluster,
        }
    }
}

impl SinkConfig {
    /// What an admin sent, with the parts that must be sane made sane. The interval is
    /// clamped rather than rejected: an hour is the floor because this writes, and a day
    /// is the ceiling because beyond that the tail window stops overlapping.
    pub fn normalised(mut self) -> SinkConfig {
        self.every_hours = self.every_hours.clamp(1, 24);
        self.max_devices = self.max_devices.clamp(1, crate::logdelay::measure::MAX_DEVICES_PER_RUN);
        if self.index_prefix.trim().is_empty() {
            self.index_prefix = default_prefix();
        }
        if self.index_pattern.trim().is_empty() {
            self.index_pattern = default_pattern();
        }
        if self.arrival_field.trim().is_empty() {
            self.arrival_field = default_arrival_field();
        }
        if self.device_field.trim().is_empty() {
            self.device_field = default_device_field();
        }
        self.event_time_fields.retain(|f| !f.trim().is_empty());
        if self.event_time_fields.is_empty() {
            self.event_time_fields = default_event_fields();
        }
        self
    }

    /// Why this configuration cannot run, if it cannot. Checked when an admin arms it,
    /// so the refusal lands on the person who can fix it rather than in a log at 3am.
    pub fn refusal(&self) -> Option<String> {
        if !self.enabled {
            return None;
        }
        // The history store is not a cluster: what it needs is checked against its own gates.
        // The built-in store needs no cluster at all.
        if self.destination != Destination::Cluster {
            return None;
        }
        if self.sink_cluster_id.trim().is_empty() {
            return Some("no sink cluster: name the cluster the measurements are written to".into());
        }
        if self.clusters.len() == 1 && self.clusters[0] == self.sink_cluster_id {
            return Some("the only cluster to measure is the sink itself".into());
        }
        None
    }

    /// The clusters a full run measures, out of `known`: every cluster the core can reach —
    /// Zabbix hosts and primed clusters alike (`Core::all_specs`), one definition for the timer,
    /// `DELAY_SINK_RUN` and the refusal. The config's list when it names any (those it knows,
    /// in the list's order), else every known cluster but the sink when the destination is a
    /// cluster, sorted. Before 0.3.84 this read the primed clusters alone, so a cluster that
    /// came from Zabbix was never measured and the run said "ok, 0 measured".
    pub fn targets(&self, known: &[String]) -> Vec<String> {
        if self.clusters.is_empty() {
            let to_cluster = self.destination == Destination::Cluster;
            let mut ids: Vec<String> = known.iter().filter(|id| !to_cluster || **id != self.sink_cluster_id).cloned().collect();
            ids.sort();
            ids.dedup();
            return ids;
        }
        self.clusters.iter().filter(|id| known.contains(id)).cloned().collect()
    }
}

/// What a run measures: every target (the timer, `DELAY_SINK_RUN`), or what a person narrowed
/// *Fetch now* to (`JOB_RUN {jobId: "logdelay.measure", clusterIds?, device?}`). The query is
/// the same either way; a scoped run leaves the schedule's own state (last run, next due,
/// back-off) as it was.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct MeasureScope {
    /// The one cluster a person's *Fetch now* measures; `None` = every target (the timer's run,
    /// `DELAY_SINK_RUN`).
    pub clusters: Option<Vec<String>>,
    pub device: Option<String>,
    /// Which of the cluster's devices: its late ones (the default for a person's run) or all.
    pub devices: Devices,
    /// The timer's retry of the clusters its slot's run could not read
    /// (`CLUSTER_RETRY_WAITS_MS`, `Schedule::retries`).
    pub retry: bool,
}

/// Which devices a person's *Fetch now* measures again (docs/LOGDELAY.md "Fetch now").
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Devices {
    /// Those whose stored state at the run's start is late — delay or critical, by the cluster's
    /// own levels (`levels.rs`, the one definition) on the time-zone-corrected delay. Silent
    /// devices are not among them: only a whole-cluster run can hear from them.
    Late,
    /// Every device of the cluster, as the automatic run reads it.
    #[default]
    All,
}

impl Devices {
    pub fn as_str(self) -> &'static str {
        match self {
            Devices::Late => "late",
            Devices::All => "all",
        }
    }
}

impl MeasureScope {
    pub fn is_full(&self) -> bool {
        self.clusters.is_none() && self.device.is_none()
    }

    /// From a `JOB_RUN` message — a person's *Fetch now*: `clusterIds` names exactly one cluster
    /// (a person never runs every cluster by hand; that is the timer's every-2-hours run),
    /// `devices` is `late` (the default) or `all`, and `device` one device name as the
    /// aggregation returns it. Refused by name when odd.
    pub fn from_msg(msg: &Value) -> Result<MeasureScope, String> {
        let clusters = match msg.get("clusterIds") {
            Some(Value::Array(a)) => {
                let ids: Vec<String> = a.iter().map(|v| v.as_str().map(|s| s.trim().to_string()).filter(|s| !s.is_empty())
                    .ok_or_else(|| "clusterIds: cluster ids (text) only".to_string())).collect::<Result<_, _>>()?;
                match ids.len() {
                    1 => Some(ids),
                    0 => return Err("clusterIds: name the one cluster to measure — Fetch now measures one cluster at a time; the scheduled run measures every cluster".into()),
                    _ => return Err("clusterIds: exactly one cluster — Fetch now measures one cluster at a time; the scheduled run measures every cluster".into()),
                }
            }
            None | Some(Value::Null) => return Err("clusterIds: name the one cluster to measure — Fetch now measures one cluster at a time; the scheduled run measures every cluster".into()),
            Some(_) => return Err("clusterIds must be a list with one cluster id".into()),
        };
        let device = match msg.get("device") {
            None | Some(Value::Null) => None,
            Some(Value::String(s)) if crate::auth::device_name(s) => Some(s.clone()),
            Some(_) => return Err("device: one device name, as the measurement lists it (no wildcard, at most 256 characters)".into()),
        };
        let devices = match msg.get("devices") {
            None | Some(Value::Null) => Devices::Late,
            Some(Value::String(s)) if s.eq_ignore_ascii_case("late") => Devices::Late,
            Some(Value::String(s)) if s.eq_ignore_ascii_case("all") => Devices::All,
            Some(_) => return Err("devices: late (the devices delayed or critical at the run's start — the default) or all (the whole cluster)".into()),
        };
        Ok(MeasureScope { clusters, device, devices, retry: false })
    }

    pub fn to_json(&self) -> Value {
        json!({ "clusterIds": self.clusters, "device": self.device, "devices": self.devices.as_str() })
    }
}

/// Which half of a run a note is about: reading a measured cluster, or writing the result.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Phase {
    Read,
    Write,
}

/// One run error or skip reason, with the clusters it is about recorded when it happened
/// (never read back from the config, which may have changed since).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SinkNote {
    /// The cluster the note is about; `None` for one about no cluster (read-only, unprimed).
    pub cluster_id: Option<String>,
    pub phase: Phase,
    /// For a write: the cluster written to, when the destination is a cluster.
    pub sink_id: Option<String>,
    /// The reason, without the cluster's id (`text` adds it).
    pub message: String,
}

impl SinkNote {
    /// A note about no cluster.
    pub fn general(message: impl Into<String>) -> SinkNote {
        SinkNote { cluster_id: None, phase: Phase::Read, sink_id: None, message: message.into() }
    }

    /// Reading cluster `id` failed.
    pub fn read(id: &str, message: impl Into<String>) -> SinkNote {
        SinkNote { cluster_id: Some(id.to_string()), phase: Phase::Read, sink_id: None, message: message.into() }
    }

    /// Writing failed: cluster `id`'s result (if about one), into `sink` (if a cluster).
    pub fn write(id: Option<&str>, sink: Option<&str>, message: impl Into<String>) -> SinkNote {
        SinkNote { cluster_id: id.map(String::from), phase: Phase::Write, sink_id: sink.map(String::from), message: message.into() }
    }

    /// The words an admin who sees every cluster reads: `"{id}: {message}"`.
    pub fn text(&self) -> String {
        match &self.cluster_id {
            Some(id) => format!("{id}: {}", self.message),
            None => self.message.clone(),
        }
    }

    /// Whether a caller who sees the clusters `sees` says yes to may read it: the cluster it
    /// is about, by exact id, and for a write the cluster written to as well.
    pub fn readable_by(&self, sees: impl Fn(&str) -> bool) -> bool {
        self.cluster_id.as_deref().is_none_or(&sees) && (self.phase == Phase::Read || self.sink_id.as_deref().is_none_or(&sees))
    }
}

/// What a caller limited to some clusters reads in place of a note about one outside them.
pub const NOTE_OUTSIDE_VIEW: &str = "about a cluster outside your view; an administrator who sees every cluster can read it";

/// What the last run did, so "it is scheduled" is something an admin can see rather than
/// something they have to believe. Not serialised as is: every answer goes through
/// `SinkView`, which knows who is asking.
#[derive(Clone, Debug, Default)]
pub struct SinkState {
    pub runs: u64,
    pub last_run_at: Option<i64>,
    pub last_ok: bool,
    /// Why the last attempt did nothing — disarmed, not primed, config is read-only.
    /// Distinct from `last_error`, which is a run that tried and failed.
    pub last_skipped: Option<SinkNote>,
    pub last_error: Option<SinkNote>,
    pub last_measured: usize,
    pub last_failed: usize,
    pub consecutive_failures: u32,
    pub next_due_at: Option<i64>,
    /// While the timer's run spreads its clusters (`jobs::spread`): when its last cluster may
    /// start, epoch ms — what a person refused as "already running" is told. Never stored.
    pub pacing_until: Option<i64>,
    /// When the first run since the core started began to wait for the cluster list.
    pub list_wait_since: Option<i64>,
    /// The wall-clock schedule (0.3.103), as kept in `SCHEDULE_FILE`.
    pub schedule: Schedule,
}

/// What one caller may read of the scheduled measurement: the one place its notes, state and
/// config become an answer (DELAY_SINK_*, LOGDELAY_SETTINGS_GET, LOGDELAY_SUMMARY).
/// `visible: None` sees every cluster and reads everything.
#[derive(Clone, Debug, Default)]
pub struct SinkView {
    pub visible: Option<std::collections::HashSet<String>>,
}

impl SinkView {
    pub fn sees(&self, id: &str) -> bool {
        self.visible.as_ref().is_none_or(|v| v.contains(id))
    }

    pub fn note(&self, n: &SinkNote) -> String {
        if n.readable_by(|id| self.sees(id)) { n.text() } else { NOTE_OUTSIDE_VIEW.to_string() }
    }

    pub fn note_opt(&self, n: Option<&SinkNote>) -> Value {
        n.map(|n| json!(self.note(n))).unwrap_or(Value::Null)
    }

    pub fn state(&self, s: &SinkState) -> Value {
        json!({ "runs": s.runs, "lastRunAt": s.last_run_at, "lastOk": s.last_ok,
                "lastSkipped": self.note_opt(s.last_skipped.as_ref()), "lastError": self.note_opt(s.last_error.as_ref()),
                "lastMeasured": s.last_measured, "lastFailed": s.last_failed, "consecutiveFailures": s.consecutive_failures,
                "nextDueAt": s.next_due_at })
    }

    /// The config without the clusters the caller does not see: the measured list narrowed,
    /// the sink cluster blank when it is not theirs.
    pub fn config(&self, c: &SinkConfig) -> Value {
        let mut c = c.clone();
        if self.visible.is_some() {
            c.clusters.retain(|id| self.sees(id));
            if !self.sees(&c.sink_cluster_id) {
                c.sink_cluster_id = String::new();
            }
        }
        serde_json::to_value(&c).unwrap_or(Value::Null)
    }
}

/// One cluster's read may take this long; what was read by then is kept, the rest not measured
/// this run. With the spread (at most 10 min) a run still ends inside the shortest interval.
pub const CLUSTER_READ_MAX: std::time::Duration = std::time::Duration::from_secs(20 * 60);

/// The clusters read at the same time when the job has no lane of its own.
pub const CLUSTERS_AT_ONCE: usize = 4;

/// How many clusters a run reads at the same time: its governor lane's limit (docs/JOBS.md
/// "Governor"), never none.
pub fn clusters_at_once(lane_limit: Option<u32>) -> usize {
    lane_limit.map_or(CLUSTERS_AT_ONCE, |n| n as usize).max(1)
}

/// The longest the first run since the core started waits for its cluster list: past it, what is
/// known is measured (Zabbix may be down, or a named cluster gone).
pub const LIST_WAIT_MAX_MS: i64 = 10 * 60_000;

/// Whether that first run still waits: the list is not whole, and it has not waited too long.
pub fn wait_for_list(partial: bool, since_ms: i64, now_ms: i64) -> bool {
    partial && now_ms - since_ms < LIST_WAIT_MAX_MS
}

/// One cluster's read on its way: what `measure_delay_sink` needs when it ends.
#[derive(Clone, Debug)]
pub struct ClusterRead {
    pub id: String,
    /// When its part of the run began (docs/JOBS.md "Run details").
    pub part_at: u64,
    pub filter: crate::logdelay::measure::DeviceFilter,
}

/// Whether a run counts as failed in the run log: it wrote nothing it read (the store or the sink
/// refused), or it read nothing at all while something failed. Some clusters failing to read is a
/// run that worked — those clusters are named in the run's note and log. Since 0.3.103 this no
/// longer moves the schedule: only a write failure does (`Schedule::end`), and a cluster that
/// could not be read is read again on its own.
pub fn backs_off(measured: usize, failed: usize, write_failed: usize) -> bool {
    write_failed > 0 || (measured == 0 && failed > 0)
}

pub(crate) fn bucket_key(b: &Value) -> Option<String> {
    match b.get("key") {
        Some(Value::String(s)) if !s.is_empty() => Some(s.clone()),
        Some(Value::Number(n)) => Some(n.to_string()),
        _ => None,
    }
}

/// `a.b.c` against a `_source`, which may nest it or may hold it under the dotted name.
pub(crate) fn dotted<'a>(v: &'a Value, path: &str) -> Option<&'a Value> {
    if let Some(flat) = v.get(path) {
        return Some(flat);
    }
    let mut cur = v;
    for part in path.split('.') {
        cur = cur.get(part)?;
    }
    Some(cur)
}

/// Elasticsearch renders a date field as RFC3339, unless the mapping asked for epoch
/// millis, in which case it is a number. Anything else is unreadable, and unreadable is
/// `None` all the way up.
pub(crate) fn to_ms(v: Option<&Value>) -> Option<i64> {
    match v? {
        Value::String(s) => parse_rfc3339_ms(s),
        Value::Number(n) => n.as_i64().or_else(|| n.as_f64().map(|f| f as i64)),
        _ => None,
    }
}

/// The one search a run sends, page by page: the cluster's own pattern, a body from
/// `logdelay::measure::page_body` (the device composite, the newest document of each with the
/// extra columns). Never a write. `timeout_ms` is the client's limit for the page; the body
/// carries the cluster's, a little under it (`EsRequest::with_search_timeout`), so a page the
/// cluster cannot finish in time comes back `timed_out` (asked again, `measure::read_page`)
/// instead of running on after we gave up.
pub fn search_request_for(cluster_id: &str, pattern: &str, body: Value, timeout_ms: u64) -> EsRequest {
    EsRequest {
        cluster_id: cluster_id.to_string(),
        url: None,
        method: "POST".into(),
        path: format!("/{pattern}/_search?ignore_unavailable=true&allow_no_indices=true"),
        body: Some(body.to_string()),
        auth_header: None,
        timeout_ms: Some(timeout_ms),
        allow_writes: false,
        origin: Some("delay-sink".into()),
        class: crate::gate::Class::Background,
        ..Default::default()
    }
    .with_search_timeout()
}

/// The one write this job sends, to the sink cluster.
pub fn bulk_request(cfg: &SinkConfig, ndjson: String) -> EsRequest {
    EsRequest {
        cluster_id: cfg.sink_cluster_id.clone(),
        url: None,
        method: "POST".into(),
        path: "/_bulk".into(),
        body: Some(ndjson),
        auth_header: None,
        timeout_ms: Some(60_000),
        // The guard still decides. This says only that the request is meant to write;
        // `Writes::decide` refuses it unless the config permits writes at all.
        allow_writes: true,
        origin: Some("delay-sink".into()),
        class: crate::gate::Class::Background,
        ..Default::default()
    }
}

/// `<prefix>-YYYY.MM`.
pub fn index_name(prefix: &str, year: i64, month: i64) -> String {
    format!("{prefix}-{year:04}.{month:02}")
}

/// `ok:false`, or an `errors:true` bulk response, rendered as one line an admin can read.
pub fn bulk_failure(res: &Value) -> Option<String> {
    if res.get("ok").and_then(|v| v.as_bool()) != Some(true) {
        let kind = res.get("kind").and_then(|v| v.as_str()).unwrap_or("error");
        let msg = res.get("message").and_then(|v| v.as_str()).unwrap_or("no message");
        return Some(format!("{kind}: {msg}"));
    }
    let body = res.get("json")?;
    if body.get("errors").and_then(|v| v.as_bool()) != Some(true) {
        return None;
    }
    let Some(items) = body.get("items").and_then(|v| v.as_array()) else {
        return Some("documents were rejected, and the answer does not say which".into());
    };
    let first = items.iter().find_map(|it| {
        it.get("index")?
            .get("error")?
            .get("reason")
            .and_then(|r| r.as_str())
            .map(|s| s.to_string())
    });
    let failed = items
        .iter()
        .filter(|it| it.pointer("/index/error").is_some())
        .count();
    Some(format!(
        "{failed} of {} documents rejected: {}",
        items.len(),
        first.unwrap_or_else(|| "no reason given".into())
    ))
}

/// A bulk that was taken, some documents of it rejected: how many, and why the first was. The
/// others of it are written, and so may the next requests be.
pub fn bulk_rejected(res: &Value) -> Option<(usize, String)> {
    let taken = res.get("ok").and_then(|v| v.as_bool()) == Some(true) && res.pointer("/json/errors").and_then(|v| v.as_bool()) == Some(true);
    let items = res.pointer("/json/items").and_then(|v| v.as_array()).filter(|_| taken)?;
    let bad: Vec<&Value> = items.iter().filter_map(|it| it.pointer("/index/error")).collect();
    let why = bad.first().and_then(|e| e.get("reason")).and_then(|r| r.as_str()).unwrap_or("no reason given");
    (!bad.is_empty() && bad.len() < items.len()).then(|| (bad.len(), why.to_string()))
}

/* ------------------------------- time, locally ------------------------------- */
// The crate has no date dependency and this needs four things from one: now, a parser
// for what Elasticsearch emits, the month for an index name, and the hour for a
// document id. Hinnant's civil-date algorithms are exact for any Gregorian date, which
// is a smaller commitment than another dependency in the tree.

pub fn now_ms() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// Parse the RFC3339 shapes Elasticsearch emits, in UTC or with an offset. `None` for
/// anything else, which every caller treats as "unreadable" and never as zero.
pub fn parse_rfc3339_ms(s: &str) -> Option<i64> {
    let b = s.as_bytes();
    if b.len() < 19 || b[4] != b'-' || b[7] != b'-' || (b[10] != b'T' && b[10] != b' ') {
        return None;
    }
    let n = |a: usize, z: usize| s.get(a..z)?.parse::<i64>().ok();
    let (y, mo, d) = (n(0, 4)?, n(5, 7)?, n(8, 10)?);
    let (h, mi, sec) = (n(11, 13)?, n(14, 16)?, n(17, 19)?);
    if !(1..=12).contains(&mo) || !(1..=31).contains(&d) || h > 23 || mi > 59 || sec > 60 {
        return None;
    }
    let mut ms = days_from_civil(y, mo, d) * 86_400_000 + (h * 3600 + mi * 60 + sec) * 1000;
    let mut rest = &s[19..];
    if let Some(frac) = rest.strip_prefix('.') {
        let digits: String = frac.chars().take_while(|c| c.is_ascii_digit()).collect();
        rest = &rest[1 + digits.len()..];
        if !digits.is_empty() {
            let millis: String = format!("{digits:0<3}").chars().take(3).collect();
            ms += millis.parse::<i64>().unwrap_or(0);
        }
    }
    // A trailing offset moves the instant; Z and an absent offset both mean UTC.
    let off = rest.as_bytes();
    if !off.is_empty() && (off[0] == b'+' || off[0] == b'-') && rest.len() >= 5 {
        let sign = if off[0] == b'+' { 1 } else { -1 };
        let hh = rest.get(1..3)?.parse::<i64>().ok()?;
        let mm = rest.get(4..6).or_else(|| rest.get(3..5))?.parse::<i64>().ok()?;
        ms -= sign * (hh * 3600 + mm * 60) * 1000;
    }
    Some(ms)
}

pub fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (m + 9) % 12;
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146_097 + doe - 719_468
}

pub fn civil_from_days(z: i64) -> (i64, i64, i64) {
    let z = z + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// The year and month the index is named for, and the hour the document id is keyed on.
pub fn month_and_hour_bucket(ms: i64) -> (i64, i64, String) {
    let (y, m, d) = civil_from_days(ms.div_euclid(86_400_000));
    let hour = ms.rem_euclid(86_400_000) / 3_600_000;
    (y, m, format!("{y:04}-{m:02}-{d:02}T{hour:02}:00:00Z"))
}

/* ------------------------------- wall-clock slots (0.3.103) ------------------------------- */
//
// Before 0.3.103 the next run was "the last run's start + everyHours", doubled after a failed run
// up to a day, and held only in memory: a restart ran at once (a duplicate), a run of daytime
// timeouts pushed the next one 4 h, 8 h, 16 h out — production measured only from 04:00 to 08:00.
// Now the runs sit on the server clock (every `everyHours` from midnight: 00:00, 02:00, …), the
// last slot begun is kept on disk, a cluster that could not be read is read again on its own
// (+5 min, then +30 min), and only a failure to write the measurements slows the schedule — to
// every other slot at most.

/// `<data>/delay-sink-state.json`, beside the config: the schedule's own state.
pub const SCHEDULE_FILE: &str = "delay-sink-state.json";
/// A cluster the scheduled run could not read is read again this long after it, then after each
/// next wait; what still fails waits for the next slot. 0.3.106: 5, 30 and 90 min (was 5, 30), so
/// a cluster slow for an hour is still read the same day.
pub const CLUSTER_RETRY_WAITS_MS: [i64; 3] = [5 * 60_000, 30 * 60_000, 90 * 60_000];

/// The waits in force: `ELASTICPRO_LOGDELAY_RETRY_MINUTES` (`5,30,90`; each 1–120 min, at most
/// four) when set, else `CLUSTER_RETRY_WAITS_MS`. With the slot's own run that is four tries a
/// slot by default (Log Delay › Reports says how many of a day's tries worked).
pub fn cluster_retry_waits_ms() -> &'static [i64] {
    &retry_setting().0
}

/// What the setting had that could not be used, said in each measurement run's note (Jobs) so a
/// typo is seen, not silently replaced. Empty when the setting is unset or all of it was used.
pub fn cluster_retry_warnings() -> &'static [String] {
    &retry_setting().1
}

fn retry_setting() -> &'static (Vec<i64>, Vec<String>) {
    static W: std::sync::OnceLock<(Vec<i64>, Vec<String>)> = std::sync::OnceLock::new();
    W.get_or_init(|| retry_waits_parse(std::env::var("ELASTICPRO_LOGDELAY_RETRY_MINUTES").ok().as_deref()))
}

/// `cluster_retry_waits_ms` from the setting's text; anything unusable is the default.
pub fn retry_waits_from(v: Option<&str>) -> Vec<i64> {
    retry_waits_parse(v).0
}

/// The waits, and a warning for each entry left out (not a number, outside 1–120, past the fourth).
pub fn retry_waits_parse(v: Option<&str>) -> (Vec<i64>, Vec<String>) {
    let Some(text) = v.filter(|t| !t.trim().is_empty()) else { return (CLUSTER_RETRY_WAITS_MS.to_vec(), vec![]) };
    let mut out = vec![];
    let mut warn = vec![];
    for part in text.split(',').map(str::trim) {
        match part.parse::<i64>() {
            Ok(m) if (1..=120).contains(&m) && out.len() < 4 => out.push(m * 60_000),
            Ok(m) if (1..=120).contains(&m) => warn.push(format!("{m} left out (at most four waits)")),
            Ok(m) => warn.push(format!("{m} left out (each wait is 1–120 minutes)")),
            Err(_) => warn.push(format!("{part:?} left out (not a number of minutes)")),
        }
    }
    if out.is_empty() {
        warn.push(format!("none usable: the default {} is used", CLUSTER_RETRY_WAITS_MS.iter().map(|w| (w / 60_000).to_string()).collect::<Vec<_>>().join(",")));
        out = CLUSTER_RETRY_WAITS_MS.to_vec();
    }
    if !warn.is_empty() {
        warn.insert(0, format!("ELASTICPRO_LOGDELAY_RETRY_MINUTES={text:?}:"));
    }
    (out, warn)
}

/// The waits in words: "5, 30 and 90 min".
pub fn retry_waits_text(w: &[i64]) -> String {
    let m: Vec<String> = w.iter().map(|x| (x / 60_000).to_string()).collect();
    match m.split_last() {
        Some((last, rest)) if !rest.is_empty() => format!("{} and {last} min", rest.join(", ")),
        Some((last, _)) => format!("{last} min"),
        None => "no wait".into(),
    }
}
/// Destination write failures in a row before the schedule takes every other slot (2× the
/// interval, never more).
pub const WRITE_FAILURES_TO_SLOW: u32 = 2;

/// The slot `local` falls in: the last whole multiple of `every_hours` since local midnight. A day
/// that 24 does not divide by the interval starts again at midnight (every 5 h: 00, 05, 10, 15, 20).
pub fn slot_start(local: chrono::NaiveDateTime, every_hours: u64) -> chrono::NaiveDateTime {
    use chrono::Timelike;
    let e = every_hours.clamp(1, 24) as u32;
    let h = local.hour() / e * e;
    local.date().and_hms_opt(h, 0, 0).unwrap_or(local)
}

/// The slot after the one `local` falls in.
pub fn next_slot_start(local: chrono::NaiveDateTime, every_hours: u64) -> chrono::NaiveDateTime {
    let s = slot_start(local, every_hours);
    let n = s + chrono::Duration::hours(every_hours.clamp(1, 24) as i64);
    if n.date() != s.date() { (s.date() + chrono::Duration::days(1)).and_hms_opt(0, 0, 0).unwrap_or(n) } else { n }
}

/// One cluster the scheduled run could not read, to be read again.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClusterRetry {
    pub id: String,
    /// When (epoch ms).
    pub at: i64,
    /// Which retry this is: 1 (5 min after the run) or 2 (30 min after the first retry).
    pub attempt: u32,
    /// Why the last read failed, as the run said it.
    pub reason: String,
}

/// The schedule's state, kept on disk so a restart neither loses a slot nor runs one twice.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Schedule {
    /// The slot whose scheduled run last began: its start, epoch ms.
    #[serde(default)]
    pub slot: Option<i64>,
    /// That run ended. False after a restart while it ran: the slot is run again, once.
    #[serde(default)]
    pub ended: bool,
    /// The unfinished slot has had its one run again.
    #[serde(default)]
    pub resumed: bool,
    /// Runs in a row that could not write their measurements (the destination or the built-in
    /// store refused): the only thing that slows the schedule.
    #[serde(default)]
    pub write_failures: u32,
    /// No slot starting before this (epoch ms) is run: arming (the first run is an interval out)
    /// and the write back-off.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub not_before: Option<i64>,
    /// Clusters to read again soon.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub retries: Vec<ClusterRetry>,
}

/// A slot due now: its start, and whether it is an unfinished one run again after a restart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SlotRun {
    pub slot: i64,
    pub resume: bool,
}

impl Schedule {
    /// Whether the slot starting at `slot` (the current one, epoch ms) is to be run now. A slot
    /// already begun is not run again, unless its run never ended (the process stopped while it
    /// ran: once). Missed slots are not run one by one: the current slot measures the last
    /// interval, which is what a catch-up would have read.
    pub fn due(&self, slot: i64) -> Option<SlotRun> {
        if self.not_before.is_some_and(|nb| slot < nb) {
            return None;
        }
        match self.slot {
            Some(s) if s == slot => (!self.ended && !self.resumed).then_some(SlotRun { slot, resume: true }),
            // The clock went back: wait for it.
            Some(s) if s > slot => None,
            _ => Some(SlotRun { slot, resume: false }),
        }
    }

    /// The slot's run begins: kept before anything is sent. It reads every cluster, so the retries
    /// still waiting are its now.
    pub fn begin(&mut self, run: SlotRun) {
        self.slot = Some(run.slot);
        self.ended = false;
        self.resumed = run.resume;
        self.retries.clear();
    }

    /// The slot's run ended. `write_failed`: it could not write what it read. `unread`: the
    /// clusters it could not read, with why; read again `CLUSTER_RETRY_WAITS_MS[0]` after `now`
    /// when `may_retry` (not cancelled, disarmed or stopped).
    pub fn end(&mut self, write_failed: bool, every_ms: i64, unread: &[(String, String)], may_retry: bool, now: i64) {
        self.ended = true;
        self.write_failures = if write_failed { self.write_failures + 1 } else { 0 };
        self.not_before = match (self.write_failures >= WRITE_FAILURES_TO_SLOW, self.slot) {
            (true, Some(s)) => Some(s + 2 * every_ms),
            _ => None,
        };
        self.retries = if may_retry {
            unread.iter().map(|(id, why)| ClusterRetry { id: id.clone(), at: now + cluster_retry_waits_ms()[0], attempt: 1, reason: why.clone() }).collect()
        } else {
            vec![]
        };
    }

    /// The clusters whose retry has come at `now`, and which retry it is for each.
    pub fn retries_due(&self, now: i64) -> Vec<(String, u32)> {
        self.retries.iter().filter(|r| r.at <= now).map(|r| (r.id.clone(), r.attempt)).collect()
    }

    /// A retry run of `tried` ended at `now`: what read is done; what failed again (`unread`) is
    /// tried again after the next wait (`cluster_retry_waits_ms`), and after the last one waits for
    /// the next slot.
    pub fn after_retry(&mut self, tried: &[String], unread: &[(String, String)], now: i64) {
        self.retries.retain_mut(|r| {
            if !tried.contains(&r.id) {
                return true;
            }
            match unread.iter().find(|(id, _)| *id == r.id) {
                Some((_, why)) if (r.attempt as usize) < cluster_retry_waits_ms().len() => {
                    r.at = now + cluster_retry_waits_ms()[r.attempt as usize];
                    r.attempt += 1;
                    r.reason = why.clone();
                    true
                }
                _ => false,
            }
        });
    }

    /// Arming (or changing) the schedule: nothing runs before an interval from `now`, the
    /// slot after that is the first; no retry or back-off of the old schedule carries over.
    pub fn armed(&mut self, now: i64, every_ms: i64) {
        self.not_before = Some(now + every_ms);
        self.write_failures = 0;
        self.retries.clear();
        self.ended = true;
    }

    /// When the timer next starts a run (epoch ms): now while a slot is due, else the next slot
    /// start the back-off and arming allow, or the earliest retry when that is sooner. `to_ms`
    /// turns a local time into epoch ms (`volume::schedule::local_to_ms`).
    pub fn next_due(&self, local_now: chrono::NaiveDateTime, now: i64, every_hours: u64,
                    to_ms: &dyn Fn(chrono::NaiveDateTime) -> Option<i64>) -> i64 {
        let cur = to_ms(slot_start(local_now, every_hours)).unwrap_or(now);
        if self.due(cur).is_some() {
            return now;
        }
        let mut t = local_now;
        let mut next = now + (every_hours.clamp(1, 24) as i64) * 3_600_000;
        // At most two days of slots: the back-off is two intervals, arming one.
        for _ in 0..(48 / every_hours.clamp(1, 24) + 2) {
            t = next_slot_start(t, every_hours);
            let Some(ms) = to_ms(t) else { continue };
            if self.not_before.is_none_or(|nb| ms >= nb) {
                next = ms;
                break;
            }
        }
        self.retries.iter().map(|r| r.at.max(now)).min().map_or(next, |r| r.min(next))
    }
}

/// The schedule's file: hosted only, like the config (`bridge::sink_path`).
pub fn read_schedule(path: Option<&std::path::Path>) -> Schedule {
    path.and_then(|p| std::fs::read(p).ok()).and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn targets_are_every_known_cluster_zabbix_ones_included() {
        // Known = Zabbix hosts and primed clusters together (Core::all_specs).
        let known: Vec<String> = ["zbx-local", "primed-a", "kibana"].iter().map(|s| s.to_string()).collect();
        // No list: every known cluster, sorted; the sink is left out only when it is written to.
        let to_builtin = SinkConfig { destination: Destination::Builtin, sink_cluster_id: "kibana".into(), ..SinkConfig::default() };
        assert_eq!(to_builtin.targets(&known), vec!["kibana", "primed-a", "zbx-local"]);
        let to_cluster = SinkConfig { destination: Destination::Cluster, sink_cluster_id: "kibana".into(), ..SinkConfig::default() };
        assert_eq!(to_cluster.targets(&known), vec!["primed-a", "zbx-local"]);
        // A list: the clusters it names that exist, in its order — a Zabbix one included.
        let listed = SinkConfig { clusters: vec!["zbx-local".into(), "gone".into(), "primed-a".into()], ..SinkConfig::default() };
        assert_eq!(listed.targets(&known), vec!["zbx-local", "primed-a"]);
        assert!(listed.targets(&[]).is_empty(), "nothing known, nothing measured");
    }

    #[test]
    fn a_note_is_read_by_exact_cluster_id_and_a_write_also_by_the_sink() {
        let limited = SinkView { visible: Some(["one".to_string(), "two".to_string()].into()) };
        let all = SinkView::default();
        let hidden_read = SinkNote::read("one-b", "search failed");
        assert_eq!(limited.note(&hidden_read), NOTE_OUTSIDE_VIEW, "a visible id's prefix is not that id");
        assert_eq!(all.note(&hidden_read), "one-b: search failed");
        assert_eq!(limited.note(&SinkNote::read("two", "search failed")), "two: search failed");
        // A write from a visible cluster into a hidden sink carries the sink's answer: hidden.
        assert_eq!(limited.note(&SinkNote::write(Some("one"), Some("secret"), "rejected by secret")), NOTE_OUTSIDE_VIEW);
        assert_eq!(limited.note(&SinkNote::write(Some("one"), None, "the built-in store could not be written")), "one: the built-in store could not be written");
        assert_eq!(limited.note(&SinkNote::write(Some("one"), Some("two"), "x")), "one: x");
        assert_eq!(limited.note(&SinkNote::general("the config is read-only")), "the config is read-only");
        let c = SinkConfig { sink_cluster_id: "secret".into(), clusters: vec!["one".into(), "secret".into()], ..SinkConfig::default() };
        let shown = limited.config(&c);
        assert_eq!((shown["sinkClusterId"].clone(), shown["clusters"].clone()), (json!(""), json!(["one"])));
        assert_eq!(all.config(&c)["sinkClusterId"], json!("secret"));
    }

    fn cfg() -> SinkConfig {
        SinkConfig { sink_cluster_id: "kibana".into(), ..SinkConfig::default() }
    }

    #[test]
    fn dates_round_trip() {
        for (s, want) in [
            ("1970-01-01T00:00:00Z", 0i64),
            ("2026-09-19T12:30:00Z", 1789821000000),
            ("2026-09-19T12:30:00.500Z", 1789821000500),
            ("2024-02-29T00:00:00Z", 1709164800000), // a leap day
        ] {
            assert_eq!(parse_rfc3339_ms(s), Some(want), "{s}");
        }
    }

    #[test]
    fn an_offset_moves_the_instant() {
        let utc = parse_rfc3339_ms("2026-09-19T12:30:00Z").unwrap();
        assert_eq!(parse_rfc3339_ms("2026-09-19T18:00:00+05:30"), Some(utc));
        assert_eq!(parse_rfc3339_ms("2026-09-19T07:30:00-05:00"), Some(utc));
    }

    #[test]
    fn unreadable_is_none_not_zero() {
        for s in ["", "not a date", "2026-13-01T00:00:00Z", "2026-09-19", "2026-09-19T25:00:00Z"] {
            assert_eq!(parse_rfc3339_ms(s), None, "{s:?} should not parse");
        }
    }

    #[test]
    fn index_and_bucket_come_from_one_instant() {
        let ms = parse_rfc3339_ms("2026-09-19T14:47:11Z").unwrap();
        let (y, m, bucket) = month_and_hour_bucket(ms);
        assert_eq!(index_name("elasticpro-log-delay", y, m), "elasticpro-log-delay-2026.09");
        // The hour, not the minute: every run inside one hour writes the same ids.
        assert_eq!(bucket, "2026-09-19T14:00:00Z");
    }

    #[test]
    fn a_persons_scope_names_one_cluster_and_late_or_all_devices() {
        let one = MeasureScope::from_msg(&json!({ "clusterIds": ["prod"] })).unwrap();
        assert_eq!((one.clusters.as_deref(), one.device.as_deref(), one.devices), (Some(&["prod".to_string()][..]), None, Devices::Late), "late is the default");
        assert!(!one.is_full());
        let all = MeasureScope::from_msg(&json!({ "clusterIds": ["prod"], "devices": "ALL" })).unwrap();
        assert_eq!(all.devices, Devices::All);
        assert_eq!(all.to_json(), json!({ "clusterIds": ["prod"], "device": null, "devices": "all" }));
        assert_eq!(MeasureScope::from_msg(&all.to_json()).unwrap(), all, "a retry is the same scope");
        let dev = MeasureScope::from_msg(&json!({ "clusterIds": ["prod"], "device": "fw-7" })).unwrap();
        assert_eq!(dev.device.as_deref(), Some("fw-7"));
        for (bad, why) in [(json!({}), "one cluster"), (json!({ "clusterIds": [] }), "one cluster"), (json!({ "clusterIds": ["a", "b"] }), "exactly one"),
                           (json!({ "clusterIds": "prod" }), "list"), (json!({ "clusterIds": ["prod"], "devices": "some" }), "late"),
                           (json!({ "clusterIds": ["prod"], "device": "fw-*" }), "device")] {
            let e = MeasureScope::from_msg(&bad).unwrap_err();
            assert!(e.contains(why), "{bad}: {e}");
        }
        assert!(MeasureScope::default().is_full(), "the timer's and DELAY_SINK_RUN's: every cluster, every device");
        assert_eq!(MeasureScope::default().devices, Devices::All);
    }

    #[test]
    fn the_search_never_asks_to_write() {
        let r = search_request_for("prod", "logstash-*", json!({ "size": 0 }), 30_000);
        assert!(!r.allow_writes);
        assert!(r.path.starts_with("/logstash-*/_search"));
        assert!(!r.path.contains("request_cache"), "the window ends now: never cached");
        // The cluster stops a page a little before we stop waiting for it; no count is cut short.
        assert_eq!(r.body.as_deref(), Some(r#"{"size":0,"timeout":"25000ms"}"#));
        let page = search_request_for("prod", "logstash-*", json!({}), crate::logdelay::collect::PAGE_TIMEOUT_MS);
        let ceiling = crate::gate::Limits::default().max_timeout_ms.min(crate::logdelay::collect::PAGE_TIMEOUT_MS);
        assert_eq!(page.body, Some(format!(r#"{{"timeout":"{}ms"}}"#, crate::http::search_timeout_ms(ceiling))));
        assert!(bulk_request(&cfg(), String::new()).allow_writes);
    }

    #[test]
    fn one_unreadable_cluster_does_not_back_the_schedule_off() {
        assert!(!backs_off(16_238, 4, 0), "67 of 71 clusters measured, 4 unreadable: the next run at the normal interval");
        assert!(!backs_off(10, 0, 0));
        assert!(backs_off(16_000, 1, 1), "a write that failed backs off: the sink may be down");
        assert!(backs_off(0, 3, 0), "nothing read at all: back off");
        assert!(!backs_off(0, 0, 0), "nothing to measure and nothing failed is not a failure");
    }

    #[test]
    fn the_first_run_waits_for_the_cluster_list_but_not_for_ever() {
        assert!(wait_for_list(true, 0, 0) && wait_for_list(true, 0, LIST_WAIT_MAX_MS - 1));
        assert!(!wait_for_list(true, 0, LIST_WAIT_MAX_MS), "what is known is measured");
        assert!(!wait_for_list(false, 0, 0), "the list is whole: at once");
    }

    #[test]
    fn a_run_reads_as_many_clusters_at_once_as_its_lane_allows() {
        assert_eq!(clusters_at_once(None), CLUSTERS_AT_ONCE);
        assert_eq!(clusters_at_once(Some(2)), 2);
        assert_eq!(clusters_at_once(Some(0)), 1, "never none: the run would not end");
    }

    #[test]
    fn a_configuration_that_cannot_work_is_refused_when_it_is_armed() {
        let mut c = SinkConfig { enabled: true, ..SinkConfig::default() };
        assert!(c.refusal().unwrap().contains("no sink cluster"));
        c.sink_cluster_id = "kibana".into();
        assert_eq!(c.refusal(), None);
        c.clusters = vec!["kibana".into()];
        assert!(c.refusal().unwrap().contains("sink itself"));
        // Disarmed, nothing is refused — an admin may save a half-finished setting.
        c.enabled = false;
        assert_eq!(c.refusal(), None);
    }

    #[test]
    fn an_old_file_keeps_its_cluster_and_the_history_store_needs_no_sink_cluster() {
        let old: SinkConfig = serde_json::from_value(json!({ "enabled": true, "sinkClusterId": "kibana" })).unwrap();
        assert_eq!(old.destination, Destination::Cluster);
        assert!(serde_json::to_value(&old).unwrap().get("destination").is_none(), "an existing setup saves as before");
        let h: SinkConfig = serde_json::from_value(json!({ "enabled": true, "destination": "history" })).unwrap();
        assert_eq!(h.destination, Destination::History);
        assert_eq!(h.refusal(), None);
    }

    #[test]
    fn the_interval_is_clamped_not_rejected() {
        let c = SinkConfig { every_hours: 0, max_devices: 0, ..SinkConfig::default() }.normalised();
        assert_eq!(c.every_hours, 1);
        assert_eq!(c.max_devices, 1);
        let c = SinkConfig { every_hours: 999, ..SinkConfig::default() }.normalised();
        assert_eq!(c.every_hours, 24);
        // Above 20 000 devices is a setting, not an error: kept up to the run's own bound.
        assert_eq!(SinkConfig { max_devices: 25_000, ..SinkConfig::default() }.normalised().max_devices, 25_000);
        assert_eq!(SinkConfig { max_devices: 10_000_000, ..SinkConfig::default() }.normalised().max_devices, 100_000);
        assert_eq!(SinkConfig::default().max_devices, 20_000);
    }

    #[test]
    fn a_rejected_bulk_is_reported_rather_than_counted_as_success() {
        assert_eq!(bulk_failure(&json!({ "ok": true, "json": { "errors": false } })), None);
        let refused = bulk_failure(&json!({ "ok": false, "kind": "blocked_readonly", "message": "no" }));
        assert!(refused.unwrap().contains("blocked_readonly"));
        let partial = bulk_failure(&json!({ "ok": true, "json": { "errors": true, "items": [
            { "index": { "status": 201 } },
            { "index": { "status": 400, "error": { "reason": "mapper_parsing_exception" } } },
        ] } }));
        let partial = partial.unwrap();
        let of = |items: Value| json!({ "ok": true, "json": { "errors": true, "items": items } });
        let (ok, bad) = (json!({ "index": { "status": 201 } }), json!({ "index": { "status": 400, "error": { "reason": "mapper_parsing_exception" } } }));
        assert_eq!(bulk_rejected(&of(json!([ok, bad, bad]))), Some((2, "mapper_parsing_exception".into())), "the one that was taken is not lost with them");
        assert_eq!(bulk_rejected(&of(json!([bad]))), None, "none taken: the write failed");
        assert_eq!(bulk_rejected(&json!({ "ok": false, "kind": "http" })), None);
        assert!(partial.contains("1 of 2"), "{partial}");
        assert!(partial.contains("mapper_parsing_exception"), "{partial}");
    }

    fn local(s: &str) -> chrono::NaiveDateTime {
        chrono::NaiveDateTime::parse_from_str(s, "%Y-%m-%d %H:%M").unwrap()
    }
    fn utc(t: chrono::NaiveDateTime) -> Option<i64> {
        Some(t.and_utc().timestamp_millis())
    }
    fn ms(s: &str) -> i64 {
        local(s).and_utc().timestamp_millis()
    }
    const H2: i64 = 2 * 3_600_000;

    /// 0.3.103: slots on the server clock, every interval from midnight.
    #[test]
    fn slots_are_wall_clock_from_midnight() {
        assert_eq!(slot_start(local("2026-11-29 03:59"), 2), local("2026-11-29 02:00"));
        assert_eq!(slot_start(local("2026-11-29 04:00"), 2), local("2026-11-29 04:00"));
        assert_eq!(next_slot_start(local("2026-11-29 23:10"), 2), local("2026-11-30 00:00"));
        // 24 is not a multiple of 5: the day starts again at midnight.
        assert_eq!(slot_start(local("2026-11-29 23:10"), 5), local("2026-11-29 20:00"));
        assert_eq!(next_slot_start(local("2026-11-29 23:10"), 5), local("2026-11-30 00:00"));
    }

    /// A restart neither loses a slot nor runs one twice; a run cut short by the restart is run
    /// again once.
    #[test]
    fn slots_survive_a_restart_without_loss_or_duplicate() {
        let mut s = Schedule::default();
        let two = ms("2026-11-29 02:00");
        let run = s.due(two).expect("never run: due");
        assert_eq!(run, SlotRun { slot: two, resume: false });
        s.begin(run);
        s.end(false, H2, &[], true, ms("2026-11-29 02:20"));
        // The process restarts at 03:10: the file says 02:00 ran.
        let back: Schedule = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        assert_eq!(back.due(two), None, "02:00 ran: not again");
        assert_eq!(back.due(ms("2026-11-29 04:00")).map(|r| r.resume), Some(false), "04:00 comes as usual");
        // Down from 03:00 to 07:30: the 04:00 and 06:00 slots were missed; one run, for 06:00.
        assert!(back.due(ms("2026-11-29 06:00")).is_some());
        // Stopped while 04:00 ran: run again once after the restart, not every restart.
        let mut s = back;
        s.begin(s.due(ms("2026-11-29 04:00")).unwrap());
        let restarted: Schedule = serde_json::from_str(&serde_json::to_string(&s).unwrap()).unwrap();
        let again = restarted.due(ms("2026-11-29 04:00")).expect("unfinished: once more");
        assert!(again.resume);
        let mut s = restarted;
        s.begin(again);
        assert_eq!(s.due(ms("2026-11-29 04:00")), None, "and only once");
        // The clock going back does not re-run a slot.
        assert_eq!(s.due(ms("2026-11-29 02:00")), None);
    }

    /// A cluster that could not be read is read again on its own, +5, +30 then +90 min; the
    /// schedule itself is not moved.
    #[test]
    fn the_retry_waits_can_be_set_and_nonsense_is_the_default() {
        assert_eq!(retry_waits_from(None), vec![5 * 60_000, 30 * 60_000, 90 * 60_000]);
        assert_eq!(retry_waits_from(Some("10, 20,40")), vec![600_000, 1_200_000, 2_400_000]);
        assert_eq!(retry_waits_from(Some("0,abc,999")), vec![5 * 60_000, 30 * 60_000, 90 * 60_000]);
        assert!(retry_waits_parse(None).1.is_empty() && retry_waits_parse(Some("5,30,90")).1.is_empty());
        // What is left out is said, not silently dropped.
        let (w, warn) = retry_waits_parse(Some("5,200,x,10,20,30,40"));
        assert_eq!(w, vec![300_000, 600_000, 1_200_000, 1_800_000]);
        let said = warn.join(" ");
        assert!(said.contains("200 left out (each wait is 1–120 minutes)") && said.contains("\"x\" left out") && said.contains("40 left out (at most four"), "{said}");
        let (w, warn) = retry_waits_parse(Some("0,abc,999"));
        assert_eq!(w.len(), 3);
        assert!(warn.join(" ").contains("the default 5,30,90 is used"));
        assert_eq!(retry_waits_text(&w), "5, 30 and 90 min");
    }

    #[test]
    fn a_failed_cluster_is_retried_on_its_own() {
        let mut s = Schedule::default();
        let two = ms("2026-11-29 02:00");
        s.begin(s.due(two).unwrap());
        let ended = ms("2026-11-29 02:12");
        s.end(false, H2, &[("slow".into(), "the request timed out".into())], true, ended);
        assert_eq!((s.write_failures, s.not_before), (0, None), "a read failure never slows the schedule");
        assert!(s.retries_due(ended + 4 * 60_000).is_empty());
        assert_eq!(s.retries_due(ended + 5 * 60_000), vec![("slow".to_string(), 1)]);
        assert_eq!(s.next_due(local("2026-11-29 02:12"), ended, 2, &utc), ended + 5 * 60_000, "the retry is the next thing the timer does");
        // The first retry fails again: +30 min.
        let r1 = ended + 5 * 60_000;
        s.after_retry(&["slow".into()], &[("slow".into(), "the request timed out".into())], r1 + 60_000);
        assert_eq!(s.retries_due(r1 + 60_000 + 30 * 60_000), vec![("slow".to_string(), 2)]);
        // The second fails too: +90 min (0.3.106).
        let r2 = r1 + 32 * 60_000;
        s.after_retry(&["slow".into()], &[("slow".into(), "the request timed out".into())], r2);
        assert_eq!(s.retries_due(r2 + 90 * 60_000), vec![("slow".to_string(), 3)]);
        // The third fails too: it waits for the next slot.
        s.after_retry(&["slow".into()], &[("slow".into(), "the request timed out".into())], r2 + 60_000);
        assert!(s.retries.is_empty());
        assert_eq!(s.next_due(local("2026-11-29 02:50"), ms("2026-11-29 02:50"), 2, &utc), ms("2026-11-29 04:00"));
        // A retry that reads is done.
        s.end(false, H2, &[("x".into(), "refused".into())], true, ended);
        s.after_retry(&["x".into()], &[], ended + 5 * 60_000);
        assert!(s.retries.is_empty());
        // A cancelled or stopped run asks for none.
        s.end(false, H2, &[("x".into(), "refused".into())], false, ended);
        assert!(s.retries.is_empty());
    }

    /// Only a failure to write the measurements slows the schedule, and to every other slot at
    /// most (2× the interval), however long it lasts.
    #[test]
    fn a_write_failure_backs_off_to_twice_the_interval_at_most() {
        let mut s = Schedule::default();
        let t0 = ms("2026-11-29 00:00");
        s.begin(s.due(t0).unwrap());
        s.end(true, H2, &[], true, t0 + 60_000);
        assert_eq!(s.write_failures, 1);
        let t1 = t0 + H2;
        s.begin(s.due(t1).expect("one failure: the next slot as usual"));
        s.end(true, H2, &[], true, t1 + 60_000);
        assert_eq!(s.due(t1 + H2), None, "two in a row: the next slot is skipped");
        let t3 = t1 + 2 * H2;
        s.begin(s.due(t3).expect("2x the interval at most"));
        s.end(true, H2, &[], true, t3 + 60_000);
        assert_eq!(s.due(t3 + H2), None);
        assert!(s.due(t3 + 2 * H2).is_some(), "however long it lasts, never more than 2x");
        assert_eq!(s.next_due(local("2026-11-29 06:01"), t3 + 60_000, 2, &utc), t3 + 2 * H2);
        // A run that writes ends the back-off.
        s.begin(s.due(t3 + 2 * H2).unwrap());
        s.end(false, H2, &[], true, t3 + 2 * H2 + 60_000);
        assert_eq!((s.write_failures, s.not_before), (0, None));
    }

    /// Arming: never immediately — the first slot an interval out.
    #[test]
    fn arming_waits_an_interval() {
        let mut s = Schedule::default();
        let now = ms("2026-11-29 01:59");
        s.armed(now, H2);
        assert_eq!(s.due(ms("2026-11-29 00:00")), None);
        assert_eq!(s.due(ms("2026-11-29 02:00")), None, "a minute later is not an interval out");
        assert!(s.due(ms("2026-11-29 04:00")).is_some());
        assert_eq!(s.next_due(local("2026-11-29 01:59"), now, 2, &utc), ms("2026-11-29 04:00"));
    }
}
