//! The one message API the UI uses. Same message types as the extension's service
//! worker (PING / PRIME / FORGET / ES …) plus the desktop-only ones (tunnels, trust
//! decisions, config file, vault).

use crate::auth::{self, Caller, Edition, Role, Sessions, TokenStore, UserStore};
use crate::delay_sink::{self, SinkConfig, SinkNote, SinkState};
use crate::fleet::events::Reauth;
use crate::guard::Writes;
use crate::jobs::detail::PartStatus;
use crate::gate::Class;
use crate::http::{BodyLimit, ClusterSpec, EsRequest, Route, Transport};
use crate::socks::{self, SocksServer};
use crate::ssh::{JumpSpec, Tunnel};
use crate::tls::{PinStore, TlsMode};
use crate::zbx_sso::{self, ZabbixSso};
use crate::zabbix_api::{PasswordRef, Zabbix};
use crate::hcvault::Vault;
use parking_lot::RwLock;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

/// JOBS_LIST (docs/JOBS.md): the job registry, the run log and each job's next run.
mod governor_api;
mod job_controls;
mod jobs_api;
mod request_cost_api;
mod repo_size_api;
mod slow_searches;
/// SYSTEM_HEALTH and the minute task (docs/HEALTH.md); a child module so it reads what the core
/// holds without widening any field.
mod system_health;
pub(crate) mod worker_api;

struct Primed {
    clusters: HashMap<String, ClusterSpec>,
    read_only: bool,
    /// The config's shared credential as a ready header, built by the browser from the
    /// same `authHeaderFor` every cluster's is — so this core never re-derives one. Used
    /// for Zabbix clusters when the config says to connect with ElasticPro's credentials.
    shared_auth: Option<String>,
}

/// What the config's `zabbix:` block says. Read from the server's own config file at each
/// sync — never from a request — so only whoever can edit that file (an admin, on the
/// Config page) can change it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ZbxOptions {
    /// Connect Zabbix clusters with ElasticPro's credentials instead of Vault's.
    pub use_elasticpro_credentials: bool,
    /// Create a Zabbix host for each config cluster Zabbix does not have yet.
    pub create_hosts: bool,
    /// The host group created hosts go in, besides their client's.
    pub host_group: String,
    /// Limit a Zabbix User's sign-in to the clusters their Zabbix user groups are mapped to.
    /// Off by default: everyone who signs in through Zabbix reads every cluster, which is
    /// what a team that already decides access in Zabbix expects.
    pub scope_users_by_group: bool,
    /// Which Zabbix role becomes which ElasticPro role at sign-in (`zabbix.roleMap`).
    pub role_map: zbx_sso::RoleMap,
}

impl ZbxOptions {
    /// The config file's options, with whatever config.txt manages laid over them — here,
    /// once, so every caller (the sync, the sign-in scope) gets the same answer.
    pub fn from_config(raw: &Value) -> ZbxOptions {
        ZbxOptions::from_config_with(raw, crate::settings::get())
    }

    pub fn from_config_with(raw: &Value, managed: &crate::settings::Settings) -> ZbxOptions {
        let z = raw.get("zabbix").cloned().unwrap_or(Value::Null);
        let flag = |a: &str, b: &str| z.get(a).or_else(|| z.get(b)).and_then(|v| v.as_bool()).unwrap_or(false);
        ZbxOptions {
            use_elasticpro_credentials: managed.flag("ZABBIX_USE_ELASTICPRO_CREDENTIALS")
                .unwrap_or_else(|| flag("useElasticProCredentials", "use_elasticpro_credentials")),
            create_hosts: managed.flag("ZABBIX_CREATE_HOSTS").unwrap_or_else(|| flag("createHosts", "create_hosts")),
            host_group: managed.text("ZABBIX_HOST_GROUP").map(String::from).unwrap_or_else(|| {
                z.get("hostGroup").or_else(|| z.get("host_group")).and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty()).unwrap_or("Elasticsearch clusters").to_string()
            }),
            scope_users_by_group: managed.flag("ZABBIX_SCOPE_USERS_BY_GROUP")
                .unwrap_or_else(|| flag("scopeUsersByGroup", "scope_users_by_group")),
            role_map: zbx_sso::RoleMap::from_config(&z),
        }
    }
}

/// A config as a file: JSON in the order the UI writes it (`serializeConfig` in
/// core/config.js — version, credentials, defaults, jump_hosts, clusters, then the rest),
/// so a save from here and a save from the Config page diff cleanly against each other.
/// `yaml` keeps a YAML file YAML.
pub fn serialize_config(raw: &Value, yaml: bool) -> String {
    if yaml {
        return serde_yaml::to_string(raw).unwrap_or_default();
    }
    let Some(m) = raw.as_object() else { return serde_json::to_string_pretty(raw).unwrap_or_default() + "\n" };
    let mut keys: Vec<&String> = vec![];
    for k in ["version", "credentials", "defaults", "jump_hosts", "clusters"] {
        if let Some((k, _)) = m.get_key_value(k) {
            keys.push(k);
        }
    }
    let rest: Vec<&String> = m.keys().filter(|k| !keys.contains(k)).collect();
    keys.extend(rest);
    let mut out = String::from("{\n");
    for (i, k) in keys.iter().enumerate() {
        let text = serde_json::to_string_pretty(&m[*k]).unwrap_or_default().replace('\n', "\n  ");
        out.push_str(&format!("  {}: {}{}\n", serde_json::to_string(k).unwrap_or_default(), text, if i + 1 < keys.len() { "," } else { "" }));
    }
    out.push_str("}\n");
    out
}

/// Write `text` to `p` by way of a temporary file and a rename, so a reader never sees
/// half a file. 0600 for a file being created, but never a downgrade of one that already
/// exists: forcing it unconditionally once locked the operator out of their own config
/// file — the hosted stack deliberately shares it between the container and the host user.
///
/// The temp file has its final mode before a byte is written (no window in which it is
/// readable per the umask), a failure to set that mode fails the save, and a failed save leaves
/// no temp file: `cluster_secrets::write_atomic_mode`, the one private writer.
pub(crate) async fn write_text_atomic(p: &std::path::Path, text: &str) -> Result<(), String> {
    if let Some(dir) = p.parent() {
        let _ = tokio::fs::create_dir_all(dir).await;
    }
    #[cfg(unix)]
    let mode = {
        use std::os::unix::fs::PermissionsExt;
        std::fs::metadata(p).map(|m| m.permissions().mode() & 0o777).unwrap_or(0o600)
    };
    #[cfg(not(unix))]
    let mode = 0o600;
    let (path, bytes) = (p.to_path_buf(), text.as_bytes().to_vec());
    tokio::task::spawn_blocking(move || crate::cluster_secrets::write_atomic_mode(&path, &bytes, mode))
        .await
        .map_err(|e| format!("cannot replace {}: {e}", p.display()))?
        .map_err(|e| format!("cannot replace {}: {e}", p.display()))
}

/// The server's config file, found and parsed (`Core::locate_config`).
pub(crate) struct LocatedConfig {
    pub(crate) path: PathBuf,
    /// The file is YAML, and a save keeps it so.
    pub(crate) yaml: bool,
    pub(crate) raw: Value,
}

pub(crate) struct Route1 {
    pub(crate) tunnel: Arc<Tunnel>,
    socks: SocksServer,
}

/// The answer to `GET /sso/zabbix/role`: the status, the exact body bytes, and the
/// `X-ElasticPro-Signature` over them (present only when the question verified).
#[derive(Debug, Clone)]
pub struct RoleReply {
    pub status: u16,
    pub body: Vec<u8>,
    pub signature: Option<String>,
}

/// Every account with the Zabbix accounts' facts as current as they can be had
/// (`Core::zabbix_people`): `from` says whether the groups came from Zabbix now (`"zabbix"`) or
/// from each person's last sign-in (`"lastSignIn"`), and `error` why not Zabbix.
struct ZbxPeople {
    accounts: Vec<auth::Account>,
    from: &'static str,
    error: Option<String>,
}

/// What one sync's role re-check found (`Core::lower_roles_at_sync`).
#[derive(Default)]
struct SyncRoles {
    /// One entry per role lowered: the account's `SyncChange` plus `account` and `username`.
    changes: Vec<Value>,
    /// Whether Zabbix's user list named everybody (the token's user is a Super admin).
    complete: bool,
    /// Usernames a partial list did not name: role kept, not vouched for.
    unverifiable: Vec<String>,
    /// Usernames a complete list did not name: deleted in Zabbix; sessions ended.
    deleted: Vec<String>,
    /// Accounts more than one Zabbix user folds to (names differing only in case): not judged.
    ambiguous: Vec<String>,
}

impl ZbxPeople {
    /// The people whose role in force would change under `draft` — at their next sign-in —
    /// against what they hold now. A pinned person (No access included) never changes: the pin
    /// wins over any map. A person whose groups were never recorded cannot be judged and is
    /// left out (the table marks them `known: false`).
    fn changes(&self, draft: &zbx_sso::RoleMap) -> Vec<Value> {
        let mut out: Vec<Value> = self.accounts.iter()
            .filter(|a| a.source.as_deref() == Some(zbx_sso::SOURCE) && !a.role_pinned && !a.no_access)
            .filter_map(|a| {
                let z = a.zabbix.as_ref()?;
                let res = draft.resolve_claim(z.role.as_deref(), z.user_type, &z.groups);
                let to = res.role.map(Role::as_str).unwrap_or("none");
                (to != a.role_in_force()).then(|| json!({
                    "account": a.name,
                    "username": a.name.strip_suffix(zbx_sso::SUFFIX).unwrap_or(&a.name),
                    "from": a.role_in_force(),
                    "to": to,
                    "source": res.source.as_str(),
                    "via": match &res.source { zbx_sso::Source::Group(g) => Some(g.clone()), _ => None },
                    "groups": z.groups.iter().map(|g| g.name.clone()).collect::<Vec<_>>(),
                    "disabled": a.disabled,
                }))
            })
            .collect();
        out.sort_by(|a, b| a["username"].as_str().cmp(&b["username"].as_str()));
        out
    }
}

pub struct Core {
    pub(crate) pins: Arc<PinStore>,
    transport: Transport,
    primed: RwLock<Primed>,
    pub(crate) tunnels: tokio::sync::RwLock<HashMap<String, Route1>>,
    data_dir: Option<PathBuf>,
    /// What people did, for a SIEM and for the Accounts page. Owned here rather than by a
    /// transport so the desktop app, the bridge and the tests all feed the same record.
    activity: crate::activity::ActivityLog,
    /// Why this core must not serve: set when the first account could not be made the way the
    /// operator asked (an unusable ELASTICPRO_INITIAL_ADMIN_PASSWORD_FILE). The hosted binary
    /// exits on it before opening its port.
    startup_refusal: Option<String>,
    /// `--config <path>` or ELASTICPRO_CONFIG: a config file to offer when none is remembered.
    config_hint: Option<String>,
    /// When the authenticating proxy last vouched for each name (lower case, unix seconds):
    /// an event stream opened on the proxy's word closes once this is older than
    /// `IdentityConfig::proxy_stream_secs` (`proxy_vouch_fresh`).
    proxy_vouched: parking_lot::Mutex<HashMap<String, u64>>,
    /// When a proxy sign-in was last refused, per name and reason (`record_proxy_refusal`): a
    /// page that keeps asking as a refused person is one activity event per vouch window.
    proxy_refused: parking_lot::Mutex<HashMap<String, u64>>,
    /// The operator's write unlock. Session-only on purpose: never written to disk and
    /// never surviving a restart, so the app always starts read-only.
    writes_unlocked: std::sync::atomic::AtomicBool,
    /// When each request left for each cluster, so "how hard are we hitting it" is a
    /// number rather than a guess. Trimmed to the reporting window on every read.
    request_log: parking_lot::Mutex<HashMap<String, std::collections::VecDeque<std::time::Instant>>>,
    requests: parking_lot::Mutex<RequestLog>,
    /// In-flight page requests by abort key (person + origin), with how many are running:
    /// `ABORT_REQUESTS` wakes a key's waiters and each of them answers "aborted" instead
    /// of waiting out the cluster. The poller and the schedules are never in here.
    aborts: parking_lot::Mutex<HashMap<String, AbortSlot>>,
    /// A short id for this core, so its requests can be told from another install's.
    instance: String,
    started: std::time::Instant,
    /// Which build this is. Portable has no accounts and never asks anyone to log in.
    edition: Edition,
    pub(crate) users: UserStore,
    pub(crate) sessions: Sessions,
    tokens: TokenStore,
    pub(crate) keys: crate::vault_files::KeyStore,
    pub(crate) history: crate::vault_files::ConfigHistory,
    /// The scheduled log-delay measurement. Hosted only, disarmed until an admin says
    /// otherwise, and the only thing in this process that acts without being asked.
    delay_sink: RwLock<Sink>,
    /// Backup and restore: the schedule and one restore at a time. See `backup`.
    pub(crate) backup: crate::backup::core::BackupState,
    /// Signing in from Zabbix. Hosted only; off until a secret is configured.
    zbx: ZabbixSso,
    /// Elasticsearch passwords the Zabbix module handed over (`POST /sso/zabbix/cluster-secret`),
    /// encrypted at rest. The Zabbix sync takes a cluster's from here when Zabbix keeps it as a
    /// Secret macro, which the API never returns. See `cluster_secrets`.
    pub(crate) cluster_secrets: crate::cluster_secrets::ClusterSecrets,
    /// Clusters that are Zabbix hosts, and the Zabbix API and Vault that describe them.
    /// Hosted only; off until both are configured. Rebuilt whenever the link changes —
    /// see `rebuild_zbx_api` — so it sits behind a lock and is handed out as an `Arc`.
    zbx_api: RwLock<Arc<Zabbix>>,
    /// The Zabbix connection as configured from the UI, under the server's own settings.
    /// See `zbx_link`.
    pub(crate) zbx_link: crate::zbx_link::ZbxLink,
    vault: Vault,
    zbx_sync: RwLock<ZbxSync>,
    /// One build of the Zabbix cluster list at a time: a sync, or an edit's rebuild from what the
    /// last sync read (`zabbix_rebuild`), never two writing the list from different readings.
    zbx_build: tokio::sync::Mutex<()>,
    /// What operators and admins changed about Zabbix clusters in ElasticPro (hosted). See
    /// `zbx_overlay`.
    pub(crate) zbx_overlay: crate::zbx_overlay::Overlays,
    /// Zabbix hosts at the address of a cluster that exists already: held for an administrator's
    /// review, and what was decided (hosted). See `zbx_conflicts`.
    pub(crate) zbx_conflicts: crate::zbx_conflicts::Conflicts,
    /// The two writers, used for nothing but `zabbix.createHosts`. Separate credentials, so
    /// the sync that runs every few minutes can read and never write.
    zbx_writer: Zabbix,
    vault_writer: Vault,
    /// Latest Zabbix values per host, for thirty seconds. See `zabbix_metrics`.
    zbx_metrics_cache: parking_lot::Mutex<HashMap<String, (std::time::Instant, Value)>>,
    /// One Zabbix call per host and key set at a time; the others wait for its answer.
    zbx_metrics_flights: parking_lot::Mutex<HashMap<String, tokio::sync::watch::Receiver<Option<Value>>>>,
    /// The fleet cache and its poller. See `fleet`.
    pub(crate) fleet: crate::fleet::Fleet,
    /// Every request to Elasticsearch waits here for a slot. See `gate`.
    pub(crate) gate: Arc<crate::gate::Gate>,
    /// The gate's limits, the read cache, the response caps and the task reaper.
    req_cfg: RwLock<crate::gate::RequestConfig>,
    /// A person's reads, kept for a few seconds; and the ones on their way, shared.
    read_cache: crate::inflight::ReadCache,
    flights: Arc<crate::inflight::Flights>,
    /// Response bytes being read at once, all requests together.
    body_budget: crate::http::ByteBudget,
    /// The instance id of the run before this one, from the data dir, and the clusters it
    /// still had reads out on: the task reaper looks there once for what it left running.
    previous_instance: Option<String>,
    restart_suspects: parking_lot::Mutex<Vec<String>>,
    /// The clusters last written to the instance file, so it is rewritten only on change.
    instance_written: parking_lot::Mutex<Vec<String>>,
    reaper_started: std::sync::atomic::AtomicBool,
    task_reaper_busy: std::sync::atomic::AtomicBool,
    /// What the task reaper last did, for the Request Centre.
    task_reaper_last: parking_lot::Mutex<Value>,
    /// Each person's notification history. See `notify`.
    notify: crate::notify::NotifyStore,
    silences: crate::silences::Silences,
    /// People's comments on log availability periods. See `logmap_notes`.
    logmap_notes: crate::logmap_notes::LogmapNotes,
    /// Each cluster's type, ULM bucket and whether SLM is expected (hosted). See `cluster_meta`.
    pub(crate) cluster_meta: crate::cluster_meta::ClusterMeta,
    saved_queries: crate::saved_queries::SavedQueries,
    /// Each person's "Your settings": menu position, theme, what opens first. See `user_prefs`.
    user_prefs: crate::user_prefs::UserPrefs,
    /// Reports › Planning's templates, shared by everyone (hosted: a file). See `plan_templates`.
    pub(crate) plan_templates: crate::plan_templates::PlanTemplates,
    /// The housekeeping scheduler's settings and what it last did. See `housekeeping`.
    pub(crate) housekeeping: crate::housekeeping::Housekeeping,
    /// Whether the request figures are pushed to Zabbix, and how that last went. See
    /// `zbx_push`.
    pub(crate) zbx_push: parking_lot::Mutex<crate::zbx_push::PushStatus>,
    /// The daily index-volume record: its files and the runs in progress. See `volume`.
    pub(crate) volume: crate::volume::Volume,
    /// The space the snapshot repositories use, measured when a person presses Measure. See `repo_size`.
    pub(crate) repo_size: crate::repo_size::RepoSize,
    /// Volume reports: the job queue, its files, the mail server and the mailed schedule.
    /// See `report`.
    pub(crate) reports: crate::report::Reports,
    /// Play, the NOC wall display: display links, its settings, node-name history, shared
    /// acknowledgements and the shared measurement cache. See `play`.
    pub(crate) play: crate::play::Play,
    /// The history store: its settings, its queue and what it last did. See `history_store`.
    pub(crate) history_store: crate::history_store::HistoryStore,
    /// Where each kind of record is kept — built-in, a copy on the history store, or the store
    /// only (Data › Backend). See `data_routing`.
    pub(crate) data_routing: crate::data_routing::DataRouting,
    /// ElasticPro's own health: message timing, the self monitor and its ring, what the minute
    /// task holds. See `health` and `system_health`.
    pub(crate) health: crate::health::Health,
    /// What this process is (docs/WORKER.md): `core`, `worker` or `all`. Fixed at start.
    pub(crate) role: crate::worker::Role,
    /// The other side of the core/worker split: the token, what is watched for reloads, the
    /// worker's requests ring. See `worker_api`.
    pub(crate) worker: worker_api::WorkerSide,
    /// Every job's runs and the one-run-at-a-time guard (docs/JOBS.md). See `jobs`.
    pub(crate) jobs: Arc<crate::jobs::Jobs>,
    /// What this process saw of each cluster's load (`jobs::load`): busy clusters defer
    /// background work, never a person's request.
    pub(crate) load: crate::jobs::load::LoadView,
    /// The running jobs' lanes and the rule that sizes them (docs/JOBS.md "Governor"). See
    /// `jobs::governor` and `governor_api`.
    pub(crate) governor: Arc<crate::jobs::governor::Governor>,
    /// *Slow searches now* (docs/JOBS.md "Slow searches"): each cluster's last task list read,
    /// kept `slow_searches::READ_EVERY_MS` so several open pages read a cluster once.
    pub(crate) slow_cache: parking_lot::Mutex<HashMap<String, slow_searches::SlowRead>>,
    /// Role worker: the quiet hours as the core last wrote them (`jobs::quiet`), with the file's
    /// modification time, read again when it changes.
    pub(crate) quiet_file: parking_lot::Mutex<Option<(Option<std::time::SystemTime>, crate::jobs::quiet::QuietBook)>>,
}

/// What the last Zabbix sync found. The specs carry credentials and never leave the core;
/// `view` is the same list with every credential taken out, for the pages.
#[derive(Default)]
struct ZbxSync {
    specs: HashMap<String, ClusterSpec>,
    view: Vec<Value>,
    last_ok: Option<u64>,
    error: Option<String>,
    skipped: Vec<String>,
    options: ZbxOptions,
    /// What the last run of `createHosts` did or could not do.
    provisioned: Vec<String>,
    /// Roles the last sync lowered from live group membership (`lower_roles_at_sync`), newest
    /// run only — the Zabbix page's recent changes; each account keeps its own last change.
    role_changes: Vec<Value>,
    /// Whether the last sync's user list was complete (the token's user is a Super admin), and
    /// the accounts it could not vouch for (absent from a partial list).
    user_list_complete: bool,
    unverifiable: Vec<String>,
    /// Each cluster template the last sync read, with how many hosts it held.
    templates: Vec<Value>,
    /// The type each Zabbix cluster's host tag `elasticpro:type` names, by cluster id —
    /// what CLUSTER_META_GET answers for a cluster with no entry of its own.
    kinds: HashMap<String, String>,
    /// The hosts the last successful read of Zabbix found — what an edit made in ElasticPro is
    /// laid over again at once (`zabbix_rebuild`), without asking Zabbix.
    found: Vec<crate::zabbix_api::ZbxCluster>,
    /// Where each Zabbix cluster's requests go (address from Zabbix, route, certificate setting),
    /// by cluster id — polled or not: what a credential of its own is bound to (CREDENTIAL_SET).
    dests: HashMap<String, String>,
    /// Whether each Zabbix cluster signs in with a credential of its own (`zbx_overlay::signs_in_with_own`),
    /// by cluster id: then only an administrator changes where its requests go.
    own_cred: HashMap<String, bool>,
    /// Hosts at the address of a cluster that exists already, as the last build resolved them
    /// (`zbx_conflicts`): waiting, skipped, or let in — the review's list.
    held: Vec<Value>,
}

/// One build of the Zabbix clusters (`zabbix_assemble`), kept by `zabbix_build` or compared by a
/// dry run.
struct ZbxBuilt {
    specs: HashMap<String, ClusterSpec>,
    view: Vec<Value>,
    kinds: HashMap<String, String>,
    dests: HashMap<String, String>,
    own_cred: HashMap<String, bool>,
    problems: usize,
    review: Vec<Value>,
}

/// What the review shows of a Zabbix host, and — with no overlay — what its fingerprint is made
/// of (`zbx_conflicts::fingerprint`): Zabbix's own values. With the overlay laid over: the cluster
/// as it is in use, for the side another host conflicts with.
fn review_values(c: &crate::zabbix_api::ZbxCluster, ov: Option<&crate::zbx_overlay::Overlay>) -> Value {
    use crate::zbx_overlay as overlay;
    let via = c.jump.clone().or_else(|| c.jump_addr.as_ref().map(|(h, p)| format!("{h}:{p}")));
    let tags = ov.and_then(|o| o.get("tags").cloned()).unwrap_or_else(|| json!(overlay::zabbix_tags(c.client.as_deref())));
    json!({ "name": overlay::name(ov, &c.name), "url": crate::zbx_conflicts::without_credential(&c.url), "host": c.host,
            "macros": c.address_macros,
            "via": via, "username": c.username, "client": c.client, "tags": tags,
            "tls": overlay::tls(ov), "enabled": overlay::enabled(ov) })
}

/// What the job is set to do, and what it last did. Kept together because an admin
/// reading one always wants the other: "every two hours" means nothing without "and the
/// last four attempts were refused because the config is read-only".
#[derive(Default)]
struct Sink {
    config: SinkConfig,
    state: SinkState,
}

/// How long `ZABBIX_SYNC` waits for a sync already going before answering `already_running`.
const ZBX_SYNC_WAIT_PERSON: std::time::Duration = std::time::Duration::from_secs(60);
/// How long the sync after a link change waits for one already going.
const ZBX_SYNC_WAIT_FOLLOW_UP: std::time::Duration = std::time::Duration::from_secs(120);

/// The window the request counter reports over.
pub const REQUEST_WINDOW: std::time::Duration = std::time::Duration::from_secs(5 * 60);

/// How many finished requests the core remembers for the Request Centre.
pub const REQUEST_LOG_KEEP: usize = 2000;
/// The most of a request path a record keeps, in characters.
pub const REQUEST_PATH_KEEP: usize = 600;
/// The most late devices *Fetch now* names in one `terms` filter; above it the whole cluster is
/// read instead (docs/LOGDELAY.md "Fetch now").
pub const LATE_FILTER_MAX: usize = 10_000;

/// One cluster's part of a log delay measurement's details (docs/JOBS.md "Run details"):
/// measured in full (`err: None`), partly, or not at all — the error's code, retry and what to
/// do worked out once, in `jobs::detail`.
fn ld_part(run: Option<&crate::jobs::Run>, cluster: &str, started: u64, records: u64, err: Option<(PartStatus, &str)>) {
    let Some(r) = run else { return };
    let elapsed = Some(crate::fleet::now_ms().saturating_sub(started));
    r.part(match err {
        None => crate::jobs::detail::Part::ok(cluster, Some(records), elapsed),
        Some((status, why)) => crate::jobs::detail::Part::not_ok(crate::jobs::LOGDELAY_MEASURE, cluster, status, why, Some(records), elapsed),
    });
}
/// The most in-flight records kept; beyond it the oldest is dropped.
pub const REQUEST_INFLIGHT_KEEP: usize = 1000;

/// One request to a cluster, as the Request Centre shows it: who asked, what, how long it
/// took and how it ended. Kept for every request the core sends — the poller's and the
/// pages' alike — since both go through `es_req`; and for every request answered without
/// going to the cluster (shared with one already on its way, from the read cache, refused
/// at the gate), so what people asked for and what the clusters were sent can both be read.
#[derive(Clone, Debug, serde::Serialize)]
#[serde(rename_all = "camelCase")]
pub struct RequestRecord {
    pub id: u64,
    pub cluster: String,
    pub origin: String,
    pub method: String,
    pub path: String,
    /// Unix milliseconds.
    pub started_at: u64,
    pub ms: Option<u64>,
    pub ok: Option<bool>,
    /// HTTP status, or the core's own kind when there was no answer (`timeout`,
    /// `unreachable`, `overloaded`, `queue_timeout`, `aborted`, `client_gone`, `reaped`).
    pub status: Option<String>,
    pub via: Option<String>,
    /// The signed-in person behind a page's request; none for the poller and the schedules.
    pub user: Option<String>,
    /// `interactive`, `prompted` or `background`: who the gate served it as.
    pub class: &'static str,
    /// `queued` (waiting for a slot), `running` (sent), `shared` (waiting on another's
    /// request), `done`.
    pub state: &'static str,
    /// How long it waited for a slot, once it had one.
    pub queued_ms: Option<u64>,
    /// Answered by a request somebody else had already sent; `leader` is that one's id.
    pub shared: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub leader: Option<u64>,
    /// Answered from the read cache; `ageMs` is how old the answer was.
    pub cached: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub age_ms: Option<u64>,
    /// Size of the answer's body, when one was read.
    pub bytes: Option<u64>,
    pub timeout_ms: u64,
    /// Whether it reached the cluster, and whether it only read: an abandoned read that did
    /// is what the ES task reaper looks for.
    #[serde(skip)]
    pub sent: bool,
    #[serde(skip)]
    pub read: bool,
    #[serde(skip)]
    pub begun: std::time::Instant,
    #[serde(skip)]
    pub running_since: Option<std::time::Instant>,
}

/// A record about to be begun.
pub struct NewRecord<'a> {
    pub cluster: &'a str,
    pub origin: &'a str,
    pub method: &'a str,
    pub path: &'a str,
    pub via: Option<&'a str>,
    pub user: Option<&'a str>,
    pub class: crate::gate::Class,
    pub state: &'static str,
    pub timeout_ms: u64,
    pub read: bool,
}

/// Outcomes that leave a read possibly still running on the cluster.
const ABANDONED: &[&str] = &["aborted", "client_gone", "reaped", "timeout"];

/// In-flight requests by id, and the most recent finished ones, newest last.
#[derive(Default)]
pub struct RequestLog {
    next: u64,
    pub inflight: HashMap<u64, RequestRecord>,
    pub recent: std::collections::VecDeque<RequestRecord>,
    /// Clusters where a read we sent was let go of before its answer, and when: where the
    /// ES task reaper looks.
    pub abandoned: HashMap<String, u64>,
    /// What the finished requests cost, per cluster and kind, over the last day (Jobs ›
    /// Requests › Cost, `REQUEST_COST`): bounded, in memory only (request_cost.rs).
    pub cost: crate::request_cost::CostBook,
    /// Each cluster's quiet hours, learned from the poller's answers (`jobs::quiet`): 24 slots a
    /// cluster, written to `<data>/job-runs/quiet.json` by the minute task.
    pub quiet: crate::jobs::quiet::QuietBook,
}

impl RequestLog {
    pub fn begin(&mut self, n: NewRecord<'_>) -> u64 {
        self.next += 1;
        let id = self.next;
        // A path is kept for the operator to recognise a request by, not reproduced in full:
        // a console request can carry kilobytes of query string, and the log keeps thousands
        // of records. The wire request is untouched.
        let path: String = if n.path.chars().count() > REQUEST_PATH_KEEP {
            format!("{}…", n.path.chars().take(REQUEST_PATH_KEEP).collect::<String>())
        } else { n.path.to_string() };
        // In flight is bounded by the gate's queue; this is the backstop for a transport
        // that never answers, so the map cannot grow without limit.
        if self.inflight.len() >= REQUEST_INFLIGHT_KEEP {
            if let Some(oldest) = self.inflight.values().min_by_key(|r| r.started_at).map(|r| r.id) {
                self.inflight.remove(&oldest);
            }
        }
        let started_at = crate::fleet::now_ms();
        self.inflight.insert(id, RequestRecord {
            id, cluster: n.cluster.to_string(), origin: n.origin.to_string(), method: n.method.to_string(),
            path, started_at, ms: None, ok: None, status: None, via: n.via.map(String::from), user: n.user.map(String::from),
            class: n.class.as_str(), state: n.state, queued_ms: None, shared: false, leader: None, cached: false, age_ms: None,
            bytes: None, timeout_ms: n.timeout_ms, sent: false, read: n.read, begun: std::time::Instant::now(), running_since: None,
        });
        id
    }

    /// It has its slot and is on its way to the cluster.
    pub fn running(&mut self, id: u64, queued_ms: u64) {
        if let Some(r) = self.inflight.get_mut(&id) {
            r.state = "running";
            r.queued_ms = Some(queued_ms);
            r.sent = true;
            r.running_since = Some(std::time::Instant::now());
        }
    }

    /// Change an in-flight record before it finishes.
    pub fn amend(&mut self, id: u64, f: impl FnOnce(&mut RequestRecord)) {
        if let Some(r) = self.inflight.get_mut(&id) {
            f(r);
        }
    }

    pub fn finish(&mut self, id: u64, ms: u64, ok: bool, status: String) {
        self.finish_with(id, ms, ok, status, None);
    }

    /// Finish a record. Unknown or already finished ids are left alone: whoever finishes
    /// first — the request, its abort, its drop guard, the reaper — says how it ended.
    pub fn finish_with(&mut self, id: u64, ms: u64, ok: bool, status: String, bytes: Option<u64>) -> Option<&RequestRecord> {
        let mut r = self.inflight.remove(&id)?;
        r.ms = Some(ms);
        r.ok = Some(ok);
        r.state = "done";
        if bytes.is_some() {
            r.bytes = bytes;
        }
        if r.sent && r.read && !r.shared && !r.cached && r.origin != TASK_REAPER_ORIGIN && ABANDONED.contains(&status.as_str()) {
            self.abandoned.insert(r.cluster.clone(), crate::fleet::now_ms());
        }
        r.status = Some(status);
        let now = crate::fleet::now_ms();
        self.cost.add(&crate::request_cost::Sample {
            cluster: &r.cluster, origin: &r.origin, method: &r.method, path: &r.path, started_at: r.started_at, ms,
            bytes: r.bytes, status: r.status.as_deref().unwrap_or(""), sent: r.sent, cached: r.cached, shared: r.shared,
        }, now);
        // The poller's own light answers teach the cluster's quiet hours (jobs::quiet).
        // Only a 2xx: a cluster in maintenance that refuses fast is not quiet.
        let answered_2xx = ok && r.status.as_deref().and_then(|s| s.parse::<u16>().ok()).is_some_and(|s| (200..300).contains(&s));
        if answered_2xx && r.sent && !r.cached && !r.shared && crate::jobs::quiet::learns_from(&r.origin) {
            if let Some(h) = crate::jobs::quiet::local_hour(r.started_at) {
                self.quiet.add_answer(&r.cluster, h, ms);
            }
        }
        self.recent.push_back(r);
        while self.recent.len() > REQUEST_LOG_KEEP {
            self.recent.pop_front();
        }
        self.recent.back()
    }
}

/// The status a reply is recorded under: its HTTP status, or the core's own kind.
pub fn status_of(out: &Value) -> (bool, String) {
    let ok = out.get("ok") == Some(&json!(true));
    let status = match out.get("status").and_then(|s| s.as_u64()) {
        Some(s) if s > 0 => s.to_string(),
        _ => out.get("kind").and_then(|k| k.as_str()).unwrap_or(if ok { "ok" } else { "error" }).to_string(),
    };
    (ok, status)
}

/// The opaque id a request carries to Elasticsearch. Under 256 bytes, no spaces: the
/// install's short id, who asked, which cluster, and the record number.
pub fn opaque_id(instance: &str, origin: &str, cluster: &str, id: u64) -> String {
    use crate::tasks::clean;
    format!("{}{}/{}/{}/{}", crate::tasks::OPAQUE_PREFIX, clean(instance), clean(origin), clean(cluster), id)
}

/// The file holding this install's instance id between runs: `{current, clusters}`.
const INSTANCE_FILE: &str = "instance.json";

/// The worker keeps its own instance file: the core's records the core's searches.
fn instance_file(role: crate::worker::Role) -> &'static str {
    if role == crate::worker::Role::Worker { "instance-worker.json" } else { INSTANCE_FILE }
}

/// This run's instance id, the last run's, and the clusters the last run still had reads
/// out on. The file is rewritten with the new id at once.
fn instance_ids(data_dir: Option<&std::path::Path>, role: crate::worker::Role) -> (String, Option<String>, Vec<String>) {
    let current = crate::auth::random_hex(4);
    let Some(path) = data_dir.map(|d| d.join(instance_file(role))) else { return (current, None, vec![]) };
    let before: Value = std::fs::read_to_string(&path).ok().and_then(|t| serde_json::from_str(&t).ok()).unwrap_or(Value::Null);
    let previous = before.get("current").and_then(Value::as_str).filter(|p| crate::tasks::clean(p) == *p && !p.is_empty()).map(String::from);
    let clusters: Vec<String> = before.get("clusters").and_then(Value::as_array).into_iter().flatten()
        .filter_map(|c| c.as_str().map(String::from)).take(10_000).collect();
    write_instance_file(&path, &current, &[]);
    (current, previous, clusters)
}

fn write_instance_file(path: &std::path::Path, current: &str, clusters: &[String]) {
    let text = json!({ "current": current, "clusters": clusters }).to_string();
    let tmp = path.with_extension("json.tmp");
    if std::fs::write(&tmp, text).and_then(|_| std::fs::rename(&tmp, path)).is_err() {
        tracing::warn!(path = %path.display(), "could not record this run's instance id; after a restart its orphaned searches will not be recognised");
    }
}

/// `--config <path>` / `--config=<path>` on the command line, else $ELASTICPRO_CONFIG.
fn config_hint_from_env() -> Option<String> {
    let args: Vec<String> = std::env::args().collect();
    for (i, a) in args.iter().enumerate() {
        if let Some(v) = a.strip_prefix("--config=") {
            return Some(v.to_string());
        }
        if a == "--config" {
            if let Some(v) = args.get(i + 1) {
                return Some(v.clone());
            }
        }
    }
    std::env::var("ELASTICPRO_CONFIG").ok().filter(|s| !s.trim().is_empty())
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct PrimeMsg {
    #[serde(default)]
    clusters: Vec<ClusterSpec>,
    #[serde(default)]
    jump_hosts: Vec<JumpSpec>,
    #[serde(default)]
    read_only: Option<bool>,
    /// False when the config this came from holds sealed secrets: those were unlocked by
    /// a person with the master password, and writing them to disk in the clear would
    /// undo the sealing. Absent means yes.
    #[serde(default)]
    persist: Option<bool>,
    /// Absent keeps the one held; "" clears it; anything else replaces it.
    #[serde(default)]
    shared_auth_header: Option<String>,
    /// Ids of clusters connected without a credential on purpose ("Continue without
    /// credentials") whose decision an admin has just withdrawn by giving them one — the
    /// default, or their own. Without it the core would keep the "none, on purpose" it holds.
    #[serde(default)]
    drop_anonymous: Vec<String>,
    /// `defaults.tls` is `insecure` in the config this came from. Used only by a core with no
    /// config file of its own (the desktop build, where the person at the keyboard opened
    /// the file); a core started with one reads the switch from it and ignores this.
    #[serde(default)]
    accept_all_certificates: Option<bool>,
}

/// Whether a config turns on `defaults.tls: insecure` — accept every certificate and SSH
/// host key, whatever a cluster's own `tls:` says.
pub fn accepts_all_certificates(raw: &Value) -> bool {
    raw.get("defaults").and_then(|d| d.get("tls")).and_then(|v| v.as_str())
        .is_some_and(|v| v.trim().eq_ignore_ascii_case("insecure"))
}

/// Where the hosted core keeps its last cluster setup, so a restart does not leave every
/// non-admin looking at "not primed" until an admin happens to open the app.
const PRIMED_FILE: &str = "primed.json";

/// Keys whose values are credentials, wherever they appear in a config. Compared
/// case-insensitively, at every depth. `CONFIG_VIEW` drops them; an admin still reads
/// the file itself.
const SECRET_KEYS: &[&str] = &[
    "password", "passphrase", "apikey", "api_key", "bearer", "authheader", "auth_header",
    "token", "secret", "secretaccesskey", "secret_access_key", "accesskeyid", "access_key_id",
    "sessiontoken", "session_token", "credentials", "credential", "keyfile", "key_file", "username",
];

/// A config with every credential taken out: secret-named keys dropped at any depth,
/// sealed values dropped, and `user:pass@` removed from URLs.
///
/// A denylist, which is normally the wrong shape for this — but the thing being filtered
/// is a document whose other keys the pages genuinely need (thresholds, index patterns,
/// alert rules), and every credential the config format accepts has one of these names.
/// The test pins that list against the parser's own field names.
pub fn redact_config(v: &mut Value) {
    match v {
        Value::Object(m) => {
            m.retain(|k, val| {
                let lk = k.to_ascii_lowercase();
                if SECRET_KEYS.contains(&lk.as_str()) {
                    return false;
                }
                !matches!(val, Value::String(s) if s.starts_with("enc:v1:"))
            });
            for val in m.values_mut() {
                redact_config(val);
            }
        }
        Value::Array(a) => a.iter_mut().for_each(redact_config),
        Value::String(s) => {
            if let Some((scheme, rest)) = s.split_once("://") {
                let host_end = rest.find('/').unwrap_or(rest.len());
                if let Some(at) = rest[..host_end].rfind('@') {
                    *s = format!("{scheme}://{}", &rest[at + 1..]);
                }
            }
        }
        _ => {}
    }
}

/// `("es.example", "es.example:9200")` from a cluster URL — both spellings a pin may be
/// stored under.
fn host_port(url: &str) -> Option<(String, String)> {
    let rest = url.split_once("://").map(|(_, r)| r).unwrap_or(url);
    let authority = rest.split('/').next()?.rsplit('@').next()?;
    if authority.is_empty() {
        return None;
    }
    let host = authority.rsplit_once(':').map(|(h, _)| h).unwrap_or(authority).to_string();
    Some((host, authority.to_string()))
}

/// A config file's text, JSON or YAML, as a value.
pub fn parse_config_text(text: &str) -> Result<Value, String> {
    let t = text.trim_start_matches('\u{feff}');
    if t.trim_start().starts_with('{') {
        serde_json::from_str(t).map_err(|e| e.to_string())
    } else {
        serde_yaml::from_str(t).map_err(|e| e.to_string())
    }
}

/// Whether a raw config lists at least one cluster, under either key the file may use.
fn config_has_clusters(raw: &Value) -> bool {
    ["clusters", "hosts"].iter().any(|k| raw.get(*k).and_then(Value::as_array).is_some_and(|a| !a.is_empty()))
}

/// The Zabbix groups a raw config entry names. Both spellings, one list.
fn raw_groups(c: &Value) -> Vec<String> {
    let v = c.get("zabbixGroups").or_else(|| c.get("zabbix_groups"));
    match v {
        Some(Value::Array(a)) => a.iter().filter_map(|x| x.as_str().map(|s| s.trim().to_string())).collect(),
        Some(Value::String(s)) => s.split(',').map(|x| x.trim().to_string()).filter(|x| !x.is_empty()).collect(),
        _ => vec![],
    }
}

impl Core {
    /// `data_dir`: where pins.json (and nothing secret) lives. `None` = in-memory only.
    ///
    /// `edition` is a parameter rather than something detected here because only the
    /// caller knows: the Tauri shell has already worked out whether it is portable, and
    /// the bridge binary is hosted by definition. There is deliberately no default — a
    /// forgotten edition should be a compile error, not a build that quietly has no
    /// accounts.
    ///
    /// The hosted binary's constructor: a hosted core with no accounts and no
    /// `ELASTICPRO_INITIAL_ADMIN_PASSWORD_FILE` makes none and refuses to start
    /// (`auth::FirstSeed::Refuse`, `startup_refusal`) unless it was told it is a throwaway
    /// instance (`ELASTICPRO_INSECURE_DEFAULT_ADMIN`).
    pub fn new(data_dir: Option<PathBuf>, edition: Edition) -> Arc<Core> {
        let server = if edition == Edition::Hosted { crate::zbx_link::ServerZbx::from_env() } else { Default::default() };
        let seed = if edition == Edition::Hosted { auth::FirstSeed::for_hosted_from_env() } else { auth::FirstSeed::DefaultForTests };
        Core::new_full(data_dir, edition, auth::ROUNDS, server, crate::worker::Role::from_env(), seed)
    }

    /// A core whose password hashing is deliberately cheap.
    ///
    /// Tests only. 600 000 PBKDF2 rounds in an unoptimised build is seconds per login,
    /// which turns a suite that signs in a few dozen times into one nobody runs — and the
    /// cost of the KDF is never what those tests are checking. `auth.rs` covers the real
    /// parameters on their own.
    #[doc(hidden)]
    pub fn new_with_rounds(data_dir: Option<PathBuf>, edition: Edition, rounds: u32) -> Arc<Core> {
        let server = if edition == Edition::Hosted { crate::zbx_link::ServerZbx::from_env() } else { Default::default() };
        Core::new_with_server_zbx(data_dir, edition, rounds, server)
    }

    /// A core whose "server configuration" for Zabbix is given rather than read from the
    /// environment. Tests only: the environment is one per process, and the precedence
    /// rules are exactly what the tests need to vary.
    #[doc(hidden)]
    pub fn new_with_server_zbx(data_dir: Option<PathBuf>, edition: Edition, rounds: u32,
                               server: crate::zbx_link::ServerZbx) -> Arc<Core> {
        Core::new_full(data_dir, edition, rounds, server, crate::worker::Role::from_env(), auth::FirstSeed::DefaultForTests)
    }

    /// A core in a given role (docs/WORKER.md) rather than `ELASTICPRO_ROLE`'s. Tests only: the
    /// environment is one per process.
    #[doc(hidden)]
    pub fn new_for_role(data_dir: Option<PathBuf>, edition: Edition, rounds: u32, role: crate::worker::Role) -> Arc<Core> {
        let server = if edition == Edition::Hosted { crate::zbx_link::ServerZbx::from_env() } else { Default::default() };
        Core::new_full(data_dir, edition, rounds, server, role, auth::FirstSeed::DefaultForTests)
    }

    /// A hosted core that seeds its first account the way the hosted binary does
    /// (`auth::FirstSeed`), for the tests of that rule.
    #[doc(hidden)]
    pub fn new_with_first_seed(data_dir: Option<PathBuf>, edition: Edition, rounds: u32, seed: auth::FirstSeed) -> Arc<Core> {
        Core::new_full(data_dir, edition, rounds, Default::default(), crate::worker::Role::All, seed)
    }

    fn new_full(data_dir: Option<PathBuf>, edition: Edition, rounds: u32,
                server: crate::zbx_link::ServerZbx, role: crate::worker::Role, seed: auth::FirstSeed) -> Arc<Core> {
        // The report worker serves nobody: it keeps no accounts, sessions or tokens, records no
        // activity and never makes the first account (the core does, once).
        let batch_only = role == crate::worker::Role::Worker;
        let pins = PinStore::open(data_dir.as_ref().map(|d| d.join("pins.json")));
        // Portable keeps no accounts file at all, even if a data dir exists.
        let auth_path = |name: &str| {
            data_dir.as_ref().filter(|_| edition.uses_accounts() && !batch_only).map(|d| d.join(name))
        };
        let users = UserStore::open_with_rounds(auth_path("users.json"), rounds);
        // The password rule for new and changed passwords (docs/SETTINGS.md "Passwords").
        users.set_policy(auth::PasswordPolicy::from_env());
        // Who signs in how: the IdP proxy's group header and role map, and LOCAL_LOGIN
        // (docs/OIDC.md).
        users.set_identity(auth::IdentityConfig::from_env());
        if edition.uses_accounts() && !batch_only && users.identity().local_login == auth::LocalLogin::BreakGlassOnly
            && users.break_glass_admins() == 0 && !users.is_empty() {
            tracing::error!(target: "audit", "ELASTICPRO_LOCAL_LOGIN=break-glass-only but no active administrator is flagged break-glass: \
                             nobody can sign in with a password, so an identity-provider outage locks everyone out — flag one on the Accounts page");
        }
        // A fresh install gets the first account rather than an empty state and a bootstrap
        // screen, with the password from the operator's file (deploy.sh makes a random one).
        // With no file a hosted core makes nothing and refuses to start; a file that cannot be
        // used stops the start too. See `auth::FirstSeed`.
        let mut startup_refusal = None;
        // The public default fenced at this start: its sessions from before end (below).
        let mut fenced_default = false;
        if edition.uses_accounts() && !batch_only {
            let override_file = std::env::var_os(auth::INITIAL_PASSWORD_ENV)
                .filter(|v| !v.is_empty())
                .map(PathBuf::from);
            if let Some(seeded) = auth::seed_first_account(&users, override_file.as_deref(), seed) {
                startup_refusal = Core::log_seeded(&seeded, override_file.as_deref());
            } else if users.default_unchanged() {
                // An install from before 0.3.113 whose first account still opens with the
                // public default: fenced, so that password signs in to a change-password screen
                // and nothing else. Said out loud on every start until it is changed.
                if seed.fences_default() && users.fence_default() {
                    fenced_default = true;
                    tracing::warn!(target: "audit", user = auth::DEFAULT_USER,
                                   "the first account still had the public default password: it must now be changed at its next sign-in");
                }
                tracing::warn!(
                    user = auth::DEFAULT_USER,
                    "the first account still has the shipped password; anyone who reaches the \
                     sign-in page can use it — sign in and set your own on the Accounts page"
                );
            }
        }
        let tokens = TokenStore::open(auth_path("tokens.json"));
        tokens.set_max_days(auth::token_max_days_from_lookup(|k| std::env::var(k).ok()));
        let hosted = edition == Edition::Hosted;
        // The key ring first: the Zabbix link, uploaded jump-host keys and the worker token are
        // sealed under it at rest (0.3.113), and plain copies an older version wrote are sealed now.
        let cluster_secrets = if hosted { crate::cluster_secrets::ClusterSecrets::open(data_dir.as_deref()) }
                              else { crate::cluster_secrets::ClusterSecrets::in_memory() };
        // A key that was configured (ELASTICPRO_CLUSTER_SECRET_KEY or _KEY_FILE) and cannot be
        // used stops the start: running on would keep Zabbix-handed passwords nowhere and leave
        // every sealed secret unreadable, silently. (Unset is the documented fall-back beside the
        // data, with its warning.)
        if startup_refusal.is_none() {
            let ring = cluster_secrets.ring();
            if matches!(ring.source(), crate::cluster_secrets::KeySource::File(_) | crate::cluster_secrets::KeySource::Env) {
                if let Some(why) = ring.problem() {
                    startup_refusal = Some(format!("the cluster secret key is configured but cannot be used: {why}"));
                }
            }
        }
        let sealer = cluster_secrets.sealer();
        // The UI-managed link lives next to the accounts, and like them only on hosted.
        let zbx_link = crate::zbx_link::ZbxLink::open_sealed(
            data_dir.as_ref().filter(|_| hosted).map(|d| d.join(crate::zbx_link::LINK_FILE)),
            if hosted { server } else { Default::default() },
            sealer.clone(),
        );
        let resolved = zbx_link.resolved();
        let zbx = ZabbixSso::default();
        if hosted {
            if let Some(sec) = &resolved.sso_secret {
                if let Err(why) = zbx.set_secret(sec) {
                    tracing::warn!("Zabbix sign-in left off: {why}");
                }
            }
        }
        let zbx_api = Arc::new(if hosted {
            Core::zabbix_from(&resolved, Some(pins.clone()))
        } else {
            Zabbix::new(None, String::new(), String::new())
        });
        let vault = if hosted { Vault::from_env() } else { Vault::new(None, String::new(), String::new()) };
        let zbx_writer = if hosted { Zabbix::writer_from_env() } else { Zabbix::new(None, String::new(), String::new()) };
        let vault_writer = if hosted { Vault::writer_from_env() } else { Vault::new(None, String::new(), String::new()) };
        if zbx.configured() {
            tracing::info!("Zabbix sign-in is on: /sso/zabbix accepts signed requests");
        }
        let data_dir_for_sink = data_dir.clone();
        let data_dir_for_fleet = data_dir.clone();
        let data_dir_for_notify = data_dir.clone();
        let data_dir_for_volume = data_dir.clone();
        let data_dir_for_reports = data_dir.clone();
        let data_dir_for_history = data_dir.clone();
        let data_dir_for_health = data_dir.clone();
        let data_dir_for_worker = data_dir.clone();
        let data_dir_for_jobs = data_dir.clone();
        let activity = crate::activity::ActivityLog::new(crate::activity::ActivityConfig::from_env(
            data_dir.as_deref().filter(|_| !batch_only), edition));
        let (instance, previous_instance, restart_suspects) = instance_ids(data_dir.as_deref(), role);
        let mut req_cfg = crate::gate::config().clone();
        // The worker's own gate: its caps (ELASTICPRO_WORKER_GATE_*), every request Background.
        if batch_only {
            req_cfg.limits = crate::worker::worker_limits(&req_cfg.limits, |k| std::env::var(k).ok());
        }
        let play = crate::play::Play::open(data_dir.as_deref(), edition);
        Arc::new(Core {
            edition,
            activity,
            startup_refusal,
            users,
            sessions: {
                let s = Sessions::open(auth_path("sessions.json"));
                s.set_limits(auth::SessionLimits::from_env());
                if fenced_default {
                    // Sessions the public default opened before it was fenced: anyone holding
                    // one got in with a password the whole world knows.
                    s.end_all_for(auth::DEFAULT_USER);
                }
                s
            },
            proxy_vouched: parking_lot::Mutex::new(HashMap::new()),
            proxy_refused: parking_lot::Mutex::new(HashMap::new()),
            tokens,
            keys: crate::vault_files::KeyStore::with_ring(data_dir.as_deref(), sealer.clone()),
            history: crate::vault_files::ConfigHistory::new(data_dir.as_deref()),
            transport: Transport::new(pins.clone()),
            pins,
            primed: RwLock::new(Primed { clusters: HashMap::new(), read_only: true, shared_auth: None }),
            tunnels: tokio::sync::RwLock::new(HashMap::new()),
            data_dir,
            config_hint: config_hint_from_env(),
            writes_unlocked: std::sync::atomic::AtomicBool::new(false),
            request_log: parking_lot::Mutex::new(HashMap::new()),
            requests: parking_lot::Mutex::new(RequestLog::default()),
            aborts: parking_lot::Mutex::new(HashMap::new()),
            instance,
            previous_instance,
            restart_suspects: parking_lot::Mutex::new(restart_suspects),
            instance_written: parking_lot::Mutex::new(Vec::new()),
            reaper_started: std::sync::atomic::AtomicBool::new(false),
            task_reaper_busy: std::sync::atomic::AtomicBool::new(false),
            task_reaper_last: parking_lot::Mutex::new(Value::Null),
            started: std::time::Instant::now(),
            delay_sink: RwLock::new(Sink {
                config: read_sink_config(data_dir_for_sink.as_deref(), edition),
                state: SinkState {
                    schedule: delay_sink::read_schedule(schedule_path(data_dir_for_sink.as_deref(), edition).as_deref()),
                    ..SinkState::default()
                },
            }),
            backup: crate::backup::core::BackupState::open(data_dir_for_sink.as_deref(), edition),
            zbx,
            cluster_secrets,
            zbx_api: RwLock::new(zbx_api),
            zbx_link,
            vault,
            zbx_sync: RwLock::new(ZbxSync::default()),
            zbx_build: tokio::sync::Mutex::new(()),
            zbx_overlay: crate::zbx_overlay::Overlays::open(
                data_dir_for_notify.as_ref().filter(|_| hosted).map(|d| d.join(crate::zbx_overlay::FILE))),
            zbx_conflicts: crate::zbx_conflicts::Conflicts::open(
                data_dir_for_notify.as_ref().filter(|_| hosted).map(|d| d.join(crate::zbx_conflicts::FILE))),
            zbx_writer,
            vault_writer,
            zbx_metrics_cache: parking_lot::Mutex::new(HashMap::new()),
            zbx_metrics_flights: parking_lot::Mutex::new(HashMap::new()),
            fleet: crate::fleet::Fleet::new(data_dir_for_fleet.as_deref()),
            gate: crate::gate::Gate::new(req_cfg.limits.clone()),
            body_budget: crate::http::ByteBudget::new(req_cfg.inflight_bytes),
            req_cfg: RwLock::new(req_cfg),
            read_cache: crate::inflight::ReadCache::default(),
            flights: Arc::new(crate::inflight::Flights::default()),
            silences: crate::silences::Silences::open(data_dir_for_notify.as_ref().map(|d| d.join("silences.json"))),
            logmap_notes: crate::logmap_notes::LogmapNotes::open(data_dir_for_notify.as_ref().map(|d| d.join(crate::logmap_notes::FILE))),
            cluster_meta: crate::cluster_meta::ClusterMeta::open(
                data_dir_for_notify.as_ref().filter(|_| hosted).map(|d| d.join(crate::cluster_meta::META_FILE))),
            plan_templates: Core::plan_templates_store(edition, data_dir_for_notify.as_deref()),
            saved_queries: crate::saved_queries::SavedQueries::open(data_dir_for_notify.as_ref().map(|d| d.join("saved-queries.json"))),
            user_prefs: crate::user_prefs::UserPrefs::open(data_dir_for_notify.as_ref().map(|d| d.join(crate::user_prefs::FILE))),
            notify: crate::notify::NotifyStore::open(data_dir_for_notify.map(|d| d.join("notifications.json"))),
            housekeeping: crate::housekeeping::Housekeeping::from_env(),
            zbx_push: parking_lot::Mutex::new(crate::zbx_push::PushStatus::default()),
            volume: crate::volume::Volume::open(data_dir_for_volume.as_deref()),
            repo_size: crate::repo_size::RepoSize::open(data_dir_for_volume.as_deref()),
            reports: crate::report::Reports::open(data_dir_for_reports.as_deref(), role.runs_batch()),
            play,
            data_routing: crate::data_routing::DataRouting::open(data_dir_for_history.as_deref(), hosted, role.serves_people()),
            history_store: crate::history_store::HistoryStore::open(data_dir_for_history.as_deref(), hosted),
            health: crate::health::Health::with_role(data_dir_for_health.as_deref(), crate::health::Sampler::default(), role.as_str()),
            role,
            worker: worker_api::WorkerSide::new(data_dir_for_worker.as_deref(), role, sealer),
            jobs: crate::jobs::Jobs::open(data_dir_for_jobs.as_deref(), role, crate::fleet::now_ms()),
            load: crate::jobs::load::LoadView::default(),
            governor: Arc::new(crate::jobs::governor::Governor::default()),
            slow_cache: parking_lot::Mutex::new(HashMap::new()),
            quiet_file: parking_lot::Mutex::new(None),
        })
    }

    /* ------------------------------ clusters, from both places ------------------------------ */

    /// One cluster by id — a Zabbix host first, because Zabbix wins, then what an admin
    /// primed. Every per-cluster lookup goes through here so the two sources cannot be
    /// consulted in different orders in different places.
    pub(crate) fn spec_for(&self, id: &str) -> Option<ClusterSpec> {
        if let Some(s) = self.zbx_sync.read().specs.get(id) {
            return Some(s.clone());
        }
        self.primed.read().clusters.get(id).cloned()
    }

    /// Every cluster the core can reach, once each.
    pub(crate) fn all_specs(&self) -> Vec<ClusterSpec> {
        let z = self.zbx_sync.read();
        let mut out: Vec<ClusterSpec> = z.specs.values().cloned().collect();
        out.extend(self.primed.read().clusters.values().filter(|s| !z.specs.contains_key(&s.id)).cloned());
        out
    }

    /// Every cluster in the cluster list now, polled or not (0.3.110): those the core reaches
    /// (`all_specs`), every row of the Zabbix sync's view — one switched off in ElasticPro, or
    /// whose password could not be read, is listed and not polled — and every entry of the
    /// server's config file, switched off or not (the browser primes only those switched on).
    pub(crate) async fn listed_ids(&self) -> std::collections::HashSet<String> {
        let mut out: std::collections::HashSet<String> = self.all_specs().into_iter().map(|s| s.id).collect();
        out.extend(self.zbx_sync.read().view.iter().filter_map(|v| v.get("_id").and_then(Value::as_str).map(String::from)));
        if let Ok(raw) = self.read_config_file().await {
            out.extend(crate::cluster_save::config_entries(&raw).iter().filter_map(|e| {
                e.get("_id").and_then(Value::as_str).map(String::from)
                    .or_else(|| e.get("name").and_then(Value::as_str).map(crate::cluster_save::cluster_id))
            }));
        }
        out
    }

    /// Whether the Zabbix cluster list could be read, one definition for `ZABBIX_CLUSTERS` and
    /// every `FLEET_STATE` answer (0.3.110: so an open page follows the sync both ways). That it
    /// could not is everyone's to know (a cluster they see may be missing because of it); why is
    /// an administrator's. `neverRead`: no sync has worked since the start — the list is kept in
    /// memory only, so it is empty, not the last one.
    pub(crate) fn zabbix_list_state(&self, caller: Option<&Caller>) -> Value {
        let admin = caller.is_none_or(|c| c.role >= Role::Admin);
        let z = self.zbx_sync.read();
        json!({
            "configured": self.zbx_api().configured(),
            "lastSync": z.last_ok,
            "error": if admin { json!(z.error) } else { Value::Null },
            "listFailed": z.error.is_some(),
            "neverRead": z.error.is_some() && z.last_ok.is_none(),
        })
    }

    /// The Zabbix sign-in, for tests and for the bridge binary's route.
    pub fn zabbix_sso(&self) -> &ZabbixSso {
        &self.zbx
    }

    /// Bring back the last cluster setup an admin applied. Hosted only, and called once
    /// at start-up by the bridge binary — the desktop app is primed by the person using
    /// it, every time, and has nobody else to serve.
    pub async fn restore_prime(self: &Arc<Self>) {
        if self.edition != Edition::Hosted {
            return;
        }
        let Some(p) = self.data_dir.as_ref().map(|d| d.join(PRIMED_FILE)) else { return };
        let Ok(text) = std::fs::read_to_string(&p) else { return };
        match serde_json::from_str::<Value>(&text) {
            Ok(v) => {
                // A primed.json written before 0.3.42 carries credentials in the clear: they are
                // kept encrypted now, and the file is rewritten without them by the prime below.
                // cluster-secrets.json is the core's too: only the core moves old credentials into it.
                let moved = if self.role == crate::worker::Role::Worker { 0 } else { self.keep_offered_credentials(&v, "primed.json") };
                if moved > 0 {
                    tracing::warn!(moved, "primed.json held credentials in the clear; they are kept encrypted now and the file no longer has them");
                }
                let out = self.prime(v).await;
                tracing::info!(clusters = out.get("count").and_then(|c| c.as_u64()).unwrap_or(0),
                               "restored the last cluster setup");
            }
            Err(e) => tracing::warn!("ignoring {}: {e}", p.display()),
        }
    }

    fn persist_prime(&self, msg: &Value, persist: bool) {
        // primed.json is the core's: the worker reads it, never writes it.
        if self.edition != Edition::Hosted || self.role == crate::worker::Role::Worker {
            return;
        }
        // `persist: false` meant "these were unlocked from sealed values; do not write them in
        // the clear". Nothing secret is written any more, so the setup is always kept — which
        // is what lets a restart come back without anyone typing a master password.
        let persist = persist || self.edition == Edition::Hosted;
        let Some(p) = self.data_dir.as_ref().map(|d| d.join(PRIMED_FILE)) else { return };
        if !persist {
            let _ = std::fs::remove_file(&p);
            return;
        }
        let mut keep = msg.clone();
        if let Some(m) = keep.as_object_mut() {
            m.remove("type");
            m.remove("session");
            // No credential is ever written here (0.3.42): they are kept encrypted in
            // cluster-secrets.json and resolved again at start. Only the decision "this
            // cluster needs none" (an explicit empty header) is kept, since it is not a secret.
            m.remove("sharedAuthHeader");
            m.remove("shared_auth_header");
            if let Some(list) = m.get_mut("clusters").and_then(|v| v.as_array_mut()) {
                for c in list.iter_mut().filter_map(|c| c.as_object_mut()) {
                    for k in ["authHeader", "auth_header"] {
                        if c.get(k).and_then(|v| v.as_str()) != Some("") {
                            c.remove(k);
                        }
                    }
                }
            }
        }
        if let Err(e) = crate::cluster_secrets::write_private(&p, keep.to_string().as_bytes()) {
            tracing::warn!("cannot keep the applied cluster setup in {}: {e}", p.display());
        }
    }

    fn forget_persisted_prime(&self) {
        if self.role == crate::worker::Role::Worker {
            return;
        }
        if let Some(p) = self.data_dir.as_ref().map(|d| d.join(PRIMED_FILE)) {
            let _ = std::fs::remove_file(p);
        }
    }

    /// Ids of the primed clusters this caller may see, or `None` for all of them.
    pub(crate) fn visible_ids(&self, caller: Option<&Caller>) -> Option<std::collections::HashSet<String>> {
        let c = caller?;
        if !c.limited() {
            return None;
        }
        Some(self.all_specs().into_iter().filter(|s| c.sees_cluster(&s.id, &s.zabbix_groups)).map(|s| s.id).collect())
    }

    /* -------------------------------- who is asking -------------------------------- */

    pub fn edition(&self) -> Edition {
        self.edition
    }

    /// Where this core keeps its files, if anywhere. Tests read the first password from
    /// here, the same place an operator does.
    #[doc(hidden)]
    pub fn data_dir(&self) -> Option<&std::path::Path> {
        self.data_dir.as_deref()
    }

    /// The one startup line that announces the first account. Its wording ("created the
    /// first one") is what the docs tell operators to grep for. Printed once, on the start
    /// that creates the account.
    /// Returns the reason to refuse to start, when there is one.
    fn log_seeded(s: &auth::Seeded, override_file: Option<&std::path::Path>) -> Option<String> {
        if let Some(why) = &s.override_error {
            let refusal = format!(
                "{} is set to {} but that file cannot be used ({why}); no account was created and \
                 the core will not start with the shipped password instead — put a password of at \
                 least {} characters, not a common one, on the file's first line (readable by the core), \
                 or run deploy/initial-admin.sh ensure to make one",
                auth::INITIAL_PASSWORD_ENV,
                override_file.map(|p| p.display().to_string()).unwrap_or_default(),
                auth::MIN_PASSWORD,
            );
            tracing::error!("{refusal}");
            return Some(refusal);
        }
        if s.refused {
            let refusal = format!(
                "no accounts exist and {} is not set, so the first administrator has no password of its \
                 own; this core will not open with the public default — make one with \
                 deploy/initial-admin.sh ensure (deploy.sh does this on a fresh install), or point {} at a \
                 file holding a password of at least {} characters, then start again. (A throwaway test \
                 instance may set {}=1 instead: it seeds the public default, fenced to a password change.)",
                auth::INITIAL_PASSWORD_ENV, auth::INITIAL_PASSWORD_ENV, auth::MIN_PASSWORD, auth::INSECURE_DEFAULT_ADMIN_ENV,
            );
            tracing::error!("{refusal}");
            return Some(refusal);
        }
        if let Some(why) = &s.save_error {
            tracing::error!("the first account could not be saved and lasts only until restart: {why}");
        }
        if s.from_override {
            tracing::warn!(
                user = auth::DEFAULT_USER,
                from = %override_file.map(|p| p.display().to_string()).unwrap_or_default(),
                "no accounts existed: created the first one, with the password from {}",
                auth::INITIAL_PASSWORD_ENV
            );
        } else {
            tracing::warn!(
                user = auth::DEFAULT_USER,
                password = auth::DEFAULT_PASSWORD,
                fenced = s.fenced,
                "no accounts existed: created the first one, with the shipped password. Anyone \
                 who reaches the sign-in page can use it until it is changed — sign in and set \
                 your own on the Accounts page"
            );
        }
        None
    }

    /// Why this core must not serve, if it must not (see the field). The hosted binary exits
    /// non-zero on it; tests read it.
    pub fn startup_refusal(&self) -> Option<&str> {
        self.startup_refusal.as_deref()
    }

    /// The account store, for tests that need an account the message API cannot make
    /// (one marked `must_change`).
    #[doc(hidden)]
    pub fn users_for_tests(&self) -> &UserStore {
        &self.users
    }

    /// True when accounts apply but none exist yet, so the app must ask for a first admin
    /// before it will do anything else.
    pub fn needs_bootstrap(&self) -> bool {
        self.edition.uses_accounts() && self.users.is_empty()
    }

    /// The caller a session token names, if the session is still live.
    pub fn caller_for_session(&self, token: &str) -> Option<Caller> {
        let s = self.sessions.resolve(token)?;
        self.caller_from_session(s)
    }

    /// The caller for a name a trusted reverse proxy has already authenticated.
    ///
    /// `None` means "authenticated by nginx, but not someone this deployment knows",
    /// which the gate turns into a refusal. Being past the proxy is not by itself an
    /// identity here: a name with no account gets no role, including before the first
    /// account exists, when the only thing available is the bootstrap.
    ///
    /// With an IdP group header configured (`auth::IdentityConfig::groups_header`) only an
    /// account the proxy made (`source: "proxy"`) answers to the name — never a local or Zabbix
    /// account of the same name — and its role is as last mapped (this is the event stream's
    /// re-check, which has no headers; `caller_for_proxy_request` maps the groups).
    pub fn caller_for_proxy_user(&self, name: &str) -> Option<Caller> {
        let name = name.trim();
        if name.is_empty() {
            return None;
        }
        let idp = self.users.identity().groups_header.is_some();
        self.users
            .list()
            .into_iter()
            .find(|a| a.name.eq_ignore_ascii_case(name) && !a.disabled && !a.no_access && !a.locked
                && (!idp || a.source.as_deref() == Some(auth::PROXY_SOURCE)))
            .map(|a| Caller { name: a.name, role: a.role, must_change: a.must_change, scope: a.scope, play: None })
    }

    /// The request header the authenticating proxy puts the IdP groups in, when one is
    /// configured (lower case). The hosted binary reads it only from the trusted proxy.
    pub fn proxy_groups_header(&self) -> Option<String> {
        self.users.identity().groups_header
    }

    /// The caller for a request an authenticating proxy vouched for: `name` from
    /// `X-Auth-User`, `groups` the configured group header's value (absent: no groups). In IdP
    /// mode the account is made at first sight with the role its groups map to (least
    /// privilege when none is mapped: `ELASTICPRO_PROXY_AUTH_DEFAULT_ROLE`, `user` by default)
    /// and follows the groups at every request unless an admin pinned it. Without a group
    /// header, the older rule: `caller_for_proxy_user`. Every refusal and every account made
    /// is in the sign-in log, via `proxy`.
    pub fn caller_for_proxy_request(&self, name: &str, groups: Option<&str>) -> Option<Caller> {
        self.caller_for_proxy_request_from(name, groups, None)
    }

    /// [`Core::caller_for_proxy_request`], with the address the request came from for the
    /// activity log. In the hash-chained activity log (never only on stdout): the account made
    /// at the first identity-provider sign-in (`proxy_account_created`), every refusal
    /// (`proxy_signin_refused`, counted with the failed sign-ins), and a sign-in (`login`, via
    /// `proxy`) whenever the proxy vouches for a name it had not vouched for within the vouch
    /// window (`IdentityConfig::proxy_stream_secs`) — the start of a session's worth of requests,
    /// not every request.
    pub fn caller_for_proxy_request_from(&self, name: &str, groups: Option<&str>, source: Option<std::net::IpAddr>) -> Option<Caller> {
        let c = self.caller_for_proxy_request_inner(name, groups, source);
        if let Some(c) = &c {
            let now = auth::now();
            let window = self.users.identity().proxy_stream_secs;
            let fresh = self.proxy_vouched.lock().insert(c.name.to_ascii_lowercase(), now).is_none_or(|t| now.saturating_sub(t) >= window);
            if fresh {
                self.users.record_login(&c.name, "proxy", Ok(()));
                self.activity.record(crate::activity::ActivityEvent::proxy("login", true, Some(&c.name), Some(c.role.as_str()), source, self.edition));
            }
        }
        c
    }

    /// A sign-in through the authenticating proxy, refused: a hash-chained activity event
    /// (`proxy_signin_refused`, counted with the failed sign-ins the security push sends) with
    /// the name the proxy sent, if any, and why — never a header's value beyond that name, never
    /// a token. `once_per_window`: the same name and reason at most once per vouch window, for
    /// refusals that a polling page repeats on every request. Returns whether it was recorded.
    pub fn record_proxy_refusal(&self, name: Option<&str>, kind: &str, reason: &str, source: Option<std::net::IpAddr>,
                                detail: Option<Value>, once_per_window: bool) -> bool {
        if once_per_window {
            let now = auth::now();
            let window = self.users.identity().proxy_stream_secs;
            let key = format!("{}|{kind}", name.unwrap_or("").trim().to_ascii_lowercase());
            let mut seen = self.proxy_refused.lock();
            if seen.get(&key).is_some_and(|t| now.saturating_sub(*t) < window) {
                return false;
            }
            if seen.len() >= 10_000 {
                seen.retain(|_, t| now.saturating_sub(*t) < window);
            }
            seen.insert(key, now);
        }
        let mut ev = crate::activity::ActivityEvent::proxy("proxy_signin_refused", false, name, None, source, self.edition);
        ev.kind = Some(kind.to_string());
        ev.error_code = Some(crate::errors::code_for(kind).to_string()).filter(|c| c != crate::errors::UNKNOWN);
        ev.reason = Some(reason.chars().take(300).collect());
        ev.detail = detail;
        self.activity.record(ev);
        true
    }

    /// Whether the proxy vouched for this name recently enough for a stream opened on its word
    /// to stay open (`IdentityConfig::proxy_stream_secs`, 15 minutes by default).
    pub fn proxy_vouch_fresh(&self, name: &str, at: u64) -> bool {
        let limit = self.users.identity().proxy_stream_secs;
        self.proxy_vouched.lock().get(&name.trim().to_ascii_lowercase()).is_some_and(|t| at.saturating_sub(*t) < limit)
    }

    fn caller_for_proxy_request_inner(&self, name: &str, groups: Option<&str>, source: Option<std::net::IpAddr>) -> Option<Caller> {
        let id = self.users.identity();
        if id.groups_header.is_none() {
            let c = self.caller_for_proxy_user(name);
            if c.is_none() && self.record_proxy_refusal(Some(name), "unauthenticated",
                "the proxy vouched for a name with no usable account here", source, None, true) {
                self.users.record_login(name, "proxy", Err(&auth::AuthError::BadCredentials));
            }
            return c;
        }
        let groups = groups.map(auth::IdentityConfig::parse_groups).unwrap_or_default();
        let role = id.role_for_groups(&groups);
        match self.users.proxy_account(name, role) {
            Ok((a, made)) => {
                if made {
                    tracing::info!(target: "audit", user = %a.name, role = a.role.as_str(), groups = %groups.join(","),
                                   "account made at first sign-in through the identity provider");
                    let mut ev = crate::activity::ActivityEvent::proxy("proxy_account_created", true, Some(&a.name), Some(a.role.as_str()), source, self.edition);
                    ev.target_user = ev.user.clone();
                    ev.reason = Some("account made at the first sign-in through the identity provider".into());
                    // How many groups mapped it, never which: the names stay with the IdP.
                    ev.detail = Some(json!({ "groups": groups.len() }));
                    self.activity.record(ev);
                }
                Some(Caller { name: a.name, role: a.role, must_change: false, scope: a.scope, play: None })
            }
            Err(e) => {
                tracing::warn!(target: "audit", user = %name.trim(), reason = e.kind(), groups = %groups.join(","),
                               "identity-provider sign-in refused");
                if self.record_proxy_refusal(Some(name), e.kind(), &format!("identity-provider sign-in refused: {e}"), source,
                                             Some(json!({ "groups": groups.len() })), true) {
                    self.users.record_login(name, "proxy", Err(&e));
                }
                None
            }
        }
    }

    /// How the session behind this token was authenticated: `"password"`, `"zabbix"`,
    /// `"proxy"` (an IdP through the authenticating proxy) or `"display"`; `None` for a
    /// session from before this was recorded, or no live session. Not a use of the session.
    pub fn session_via(&self, token: &str) -> Option<String> {
        self.sessions.peek(token).and_then(|s| s.via)
    }

    /// The session limits in force (one definition: `auth::SessionLimits`).
    pub fn session_limits(&self) -> auth::SessionLimits {
        self.sessions.limits()
    }

    /// Set them. Tests only (the environment is one per process).
    #[doc(hidden)]
    pub fn set_session_limits(&self, l: auth::SessionLimits) {
        self.sessions.set_limits(l);
    }

    /// How long the browser should keep a person's session cookie: the absolute lifetime, so
    /// the cookie and the session end together.
    pub fn session_cookie_max_age(&self) -> u64 {
        self.sessions.limits().max_secs
    }

    /// The caller an API token names. Hosted only — see `Edition::uses_api_tokens`.
    pub fn caller_for_token(&self, secret: &str) -> Option<Caller> {
        if !self.edition.uses_api_tokens() {
            return None;
        }
        let role = self.tokens.verify(secret)?;
        // A token is not a person and has no password to change.
        Some(Caller { name: format!("token:{}", &secret[..secret.len().min(12)]), role, must_change: false, scope: None, play: None })
    }

    /// Whether this caller may send this message, as a ready-made refusal.
    ///
    /// Portable never reaches here. Everywhere else the answer is default-deny: an
    /// unknown message type needs admin, and no session means nothing but the handful of
    /// types that exist to establish one.
    fn gate(&self, t: &str, msg: &Value, caller: Option<&Caller>) -> Result<(), Value> {
        // Before the first admin exists there is nothing to authenticate against, so the
        // only thing on offer is creating one. Every edition that uses accounts, hosted
        // included.
        //
        // Hosted was briefly exempt, on the argument that nginx had already authenticated
        // the request and that enforcing accounts would lock a team out mid-incident. The
        // exemption is gone: a deployment where being past the proxy is enough has no
        // per-user identity at all, which is the thing accounts exist to provide, and
        // "authentication is required unless it would be inconvenient" is not a security
        // posture. An upgrade now shows its administrator the bootstrap screen once.
        if self.users.is_empty() {
            return match t {
                "PING" | "WHOAMI" | "BADGE" | "OPEN_APP" | "ENABLE_NET_ERRORS" | "BOOTSTRAP_ADMIN" => Ok(()),
                _ => Err(json!({
                    "ok": false, "kind": "needs_bootstrap",
                    "message": "no accounts exist yet — create the first administrator to continue",
                })),
            };
        }
        // A display link shows Play and nothing else (auth::PLAY_READS), whatever the message's
        // role would otherwise allow — the session-less ones included.
        if let Some(c) = caller.filter(|c| c.play_only()) {
            let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
            let path = msg.get("path").and_then(|v| v.as_str()).unwrap_or("");
            auth::play_may(t, method, path, msg.get("kind").and_then(|v| v.as_str())).map_err(|why| {
                json!({ "ok": false, "kind": "forbidden", "role": c.role.as_str(), "playOnly": true, "message": why })
            })?;
            // And only the log-delay measurement itself — its index pattern, parameters and
            // body — which `es()` checks (`delay_shape_for` reads the clusters file).
        }
        if auth::required_role(t).is_none() {
            return Ok(());
        }
        let Some(c) = caller else {
            return Err(json!({
                "ok": false, "kind": "unauthenticated",
                "message": "sign in to continue",
            }));
        };
        // The shipped password is a way in and nothing else. Until it is replaced this
        // session can see who it is, change that password, and leave.
        if c.must_change && !matches!(t, "PING" | "WHOAMI" | "LOGOUT" | "USER_SET_PASSWORD") {
            return Err(json!({
                "ok": false, "kind": "must_change_password",
                "message": "this account is still on the password it shipped with — set a new one to continue",
            }));
        }

        // Blocked, or set to No access: refused everything from the moment an admin says so.
        // A blocked session is not ended — nobody is signed out — it just does nothing until
        // it is unblocked; No access ends the sessions too (users_msg), and this catches one
        // that was resolved before it did.
        if !matches!(t, "PING" | "WHOAMI" | "LOGOUT") {
            if let Some(e) = self.users.refused(&c.name) {
                return Err(json!({ "ok": false, "kind": e.kind(), "message": e.to_string() }));
            }
        }

        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let path = msg.get("path").and_then(|v| v.as_str()).unwrap_or("");
        auth::authorize(c.role, t, method, path).map_err(|why| {
            json!({ "ok": false, "kind": "forbidden", "role": c.role.as_str(), "message": why })
        })?;
        self.gate_cluster(t, msg, c)
    }

    /// The per-cluster half of the gate: which cluster, and where the request goes.
    ///
    /// Two rules, both for anybody below admin:
    ///
    /// * A scoped caller reaches only the clusters their Zabbix groups are mapped to. A
    ///   cluster that is not primed cannot be shown to be theirs, so it is refused too.
    /// * The request goes to the cluster's own URL with the cluster's own credential. An
    ///   `ES` message may name a `url` and an `authHeader` — the connection diagnostics
    ///   need both — and an admin still may. Anybody else naming a different URL would be
    ///   asking the core to send that cluster's stored credential to an address of their
    ///   choosing.
    fn gate_cluster(&self, t: &str, msg: &Value, c: &Caller) -> Result<(), Value> {
        const VOLUME_ONE: &[&str] = &["VOLUME_SETTINGS", "VOLUME_FIELDS_CHECK", "VOLUME_DAILY", "VOLUME_MONTHLY", "VOLUME_BREAKDOWN", "HOSTS_QUERY"];
        // VOLUME_PATTERN_CHECK is an admin's, and an admin limited to some clusters may check
        // only those: the one message here that stops a (limited) admin too.
        // An admin limited to some clusters is held to them wherever a message names one: the
        // pattern check, a history query, and the volume record's per-cluster reads.
        let limited_admin_check = c.limited() && (matches!(t, "VOLUME_PATTERN_CHECK" | "HISTORY_QUERY") || VOLUME_ONE.contains(&t));
        if !(matches!(t, "ES" | "ZABBIX_METRICS" | "CLUSTER_DATASET" | "REFRESH" | "VOLUME_RUN" | "REPORT_RUN" | "HISTORY_QUERY") || VOLUME_ONE.contains(&t)
            || limited_admin_check)
            || (c.role >= Role::Admin && !limited_admin_check)
        {
            return Ok(());
        }
        // VOLUME_SETTINGS without a cluster is the defaults, which name no cluster.
        if t == "VOLUME_SETTINGS" && msg.get("clusterId").and_then(|v| v.as_str()).is_none_or(str::is_empty) {
            return Ok(());
        }
        let refuse = |why: String| json!({ "ok": false, "kind": "forbidden", "role": c.role.as_str(), "message": why });
        // REFRESH, VOLUME_RUN and REPORT_RUN name several clusters, or all of the caller's.
        // Every named one must be theirs; "all" is resolved against what they may see, in the
        // handler. (The other REPORT_* messages name a job, whose clusters the handler checks.)
        if matches!(t, "REFRESH" | "VOLUME_RUN" | "REPORT_RUN") {
            if let Some(ids) = msg.get("clusterIds").and_then(|v| v.as_array()) {
                for id in ids {
                    let id = id.as_str().unwrap_or("");
                    if !self.spec_for(id).is_some_and(|s| c.sees_cluster(&s.id, &s.zabbix_groups)) {
                        return Err(refuse(format!("cluster {id:?} is not one of yours")));
                    }
                }
            }
            return Ok(());
        }
        let id = msg.get("clusterId").and_then(|v| v.as_str()).unwrap_or("");
        let spec = self.spec_for(id);
        if c.limited() {
            match &spec {
                Some(s) if c.sees_cluster(&s.id, &s.zabbix_groups) => {}
                _ => return Err(refuse(format!(
                    "cluster {id:?} is not one of yours — ask a Zabbix administrator to add you to a user group mapped to it"
                ))),
            }
        }
        if t == "ES" {
            if msg.get("authHeader").is_some_and(|v| !v.is_null()) {
                return Err(refuse("only an admin may send a request with its own credential".into()));
            }
            if let Some(u) = msg.get("url").and_then(|v| v.as_str()) {
                let same = spec.as_ref().is_some_and(|s| s.url.trim_end_matches('/') == u.trim_end_matches('/'));
                if !same {
                    return Err(refuse("only an admin may send a cluster's request to another address".into()));
                }
            }
        }
        Ok(())
    }

    /* ---------------------------------- dispatch ---------------------------------- */

    /// Handle a message, working out who is asking from its `session` field.
    pub async fn handle(self: &Arc<Self>, msg: Value) -> Value {
        let caller = msg
            .get("session")
            .and_then(|v| v.as_str())
            .and_then(|tok| self.caller_for_session(tok));
        self.handle_as(msg, caller).await
    }

    /// Handle a message on behalf of an already-resolved caller.
    ///
    /// The hosted bridge uses this: it has an `Authorization` header to check, which the
    /// message itself knows nothing about.
    pub async fn handle_as(self: &Arc<Self>, msg: Value, caller: Option<Caller>) -> Value {
        // How this caller could be established again, for a stream that outlives the
        // request: the message's session if it carries one, else the name a proxy gave.
        // The hosted bridge knows better when it was an API token, and says so through
        // `handle_as_from`.
        let reauth = match (msg.get("session").and_then(|v| v.as_str()), &caller) {
            (Some(s), Some(_)) => Reauth::Session(s.to_string()),
            (_, Some(c)) => Reauth::Proxy(c.name.clone()),
            _ => Reauth::None,
        };
        self.handle_as_from(msg, caller, reauth).await
    }

    /// `handle_as`, told how the caller proved who they are.
    ///
    /// Every failed reply leaves with its error code (errors.rs), stamped here once.
    pub async fn handle_as_from(self: &Arc<Self>, msg: Value, caller: Option<Caller>, reauth: Reauth) -> Value {
        self.handle_as_from_at(msg, caller, reauth, None).await
    }

    /// `handle_as_from`, told the client address (the hosted bridge knows it, the desktop
    /// app has none). Every exchange is written to the activity log here, on the way out,
    /// so a refusal by the gate and a reply from a handler are recorded by the same line.
    pub async fn handle_as_from_at(self: &Arc<Self>, msg: Value, caller: Option<Caller>, reauth: Reauth, source: Option<std::net::IpAddr>) -> Value {
        self.handle_reply_as_from_at(msg, caller, reauth, source).await.into_value()
    }

    /// `handle_as_from_at`, with any cached fleet bodies left as the text they are held as
    /// (`fleet::reply`). The hosted bridge sends this with `Reply::to_json`, so a full
    /// `FLEET_STATE` never exists as a parsed `Value`; everything else is a plain `Value`
    /// inside it, unchanged.
    pub async fn handle_reply_as_from_at(
        self: &Arc<Self>, msg: Value, caller: Option<Caller>, reauth: Reauth, source: Option<std::net::IpAddr>,
    ) -> crate::fleet::reply::Reply {
        self.handle_reply_vouched(msg, caller, reauth, source, None).await
    }

    /// [`Core::handle_reply_as_from_at`], with the name a trusted authenticating proxy vouched
    /// for (`X-Auth-User`). It changes nothing about who may do what — a name with no usable
    /// account is still no caller — but when no account answered to it, the exchange's record
    /// (the activity event, and the `audit` line on stdout derived from it) names it, as the
    /// hosted bridge's own audit line did before 0.3.113: a refused write is attributed to the
    /// person the proxy said sent it, not to "-".
    pub async fn handle_reply_vouched(
        self: &Arc<Self>, msg: Value, caller: Option<Caller>, reauth: Reauth, source: Option<std::net::IpAddr>, vouched: Option<&str>,
    ) -> crate::fleet::reply::Reply {
        let via = match &reauth {
            Reauth::Session(_) => "session",
            Reauth::Token(_) => "token",
            Reauth::Proxy(_) => "proxy",
            Reauth::None => "none",
        };
        let began = Instant::now();
        let sent = msg.clone();
        let t = msg.get("type").and_then(|v| v.as_str()).unwrap_or("");
        let mut out = if t == "PLAY_EXCHANGE" && !caller.as_ref().is_some_and(Caller::play_only) {
            // Needs the client's address (a link may be limited to some), which only this
            // entry point has.
            self.play_exchange(&msg, source).into()
        } else if let Some(refused) = self.display_source_refusal(caller.as_ref(), source) {
            refused.into()
        } else if self.activity.refuse_with(&msg, t == "PRIME" && self.activity.refusing_changes() && self.prime_changes_state(&msg).await) {
            // ACTIVITY_LOG_FAIL=closed: no change goes through unrecorded (docs/ACTIVITY-LOG.md).
            json!({ "ok": false, "kind": "audit_unavailable",
                    "message": "the activity log cannot be written, and ACTIVITY_LOG_FAIL=closed refuses changes until it can — reads still work" }).into()
        } else if t == "LOGIN" && !self.login_budget_ok(&msg, source) {
            // Before any password is hashed, known name or not (auth::LOGIN_PER_MIN).
            json!({ "ok": false, "kind": "rate_limited",
                    "message": "too many sign-in attempts from this address — wait a minute" }).into()
        } else {
            self.dispatch_reply(msg, caller.clone(), reauth).await
        };
        crate::errors::stamp(&mut out.value);
        // Handling time per message type, once, here (docs/HEALTH.md "Response time").
        self.health.record(sent.get("type").and_then(Value::as_str).unwrap_or(""), began.elapsed().as_millis() as u64,
                           out.value.get("ok") != Some(&Value::Bool(false)));
        self.record_activity_vouched(&sent, caller.as_ref(), via, source, &out.value, vouched);
        out
    }

    /// The two messages that hand back cached bodies, as a `Reply`; everything else
    /// through `dispatch`. The gate is the same one `dispatch` applies.
    async fn dispatch_reply(self: &Arc<Self>, msg: Value, caller: Option<Caller>, reauth: Reauth) -> crate::fleet::reply::Reply {
        let t = msg.get("type").and_then(|v| v.as_str()).unwrap_or("");
        if !matches!(t, "FLEET_STATE" | "CLUSTER_DATASET") {
            return self.dispatch(msg, caller, reauth).await.into();
        }
        if self.edition.uses_accounts() {
            if let Err(denied) = self.gate(t, &msg, caller.as_ref()) {
                return denied.into();
            }
        }
        if t == "FLEET_STATE" {
            self.fleet_state_reply(&msg, caller.as_ref())
        } else {
            self.cluster_dataset_reply(&msg, caller.as_ref()).await
        }
    }

    /// Write one exchange to the activity log (background polls are skipped inside).
    pub fn record_activity(&self, msg: &Value, caller: Option<&Caller>, via: &str, source: Option<std::net::IpAddr>, reply: &Value) {
        self.record_activity_vouched(msg, caller, via, source, reply, None);
    }

    /// [`Core::record_activity`]; `vouched`, the name a trusted proxy sent, names the event
    /// when nothing else does (no account answered to it) — see `handle_reply_vouched`.
    pub fn record_activity_vouched(&self, msg: &Value, caller: Option<&Caller>, via: &str, source: Option<std::net::IpAddr>,
                                   reply: &Value, vouched: Option<&str>) {
        if let Some(mut ev) = crate::activity::ActivityEvent::from_exchange(msg, caller, via, source, reply, self.edition) {
            if let Some(name) = vouched.map(str::trim).filter(|n| !n.is_empty()).filter(|_| ev.user.is_none()) {
                ev.user = Some(name.chars().filter(|c| !c.is_control()).take(64).collect());
                ev.via = "proxy".into();
                ev.auth_method = Some("proxy".into());
            }
            // The short `audit` line on stdout is derived from this same event, so the two
            // records of a change cannot disagree (activity.rs, CHANGES).
            if ev.audited() {
                ev.emit_audit_line();
            }
            self.activity.record(ev);
        }
    }

    /// Record something the core did by itself (a start notice, a key rotation step).
    pub fn record_system_event(&self, ev: crate::activity::ActivityEvent) {
        self.activity.record(ev);
    }

    /// The activity log's security counts (activity.rs `security_figures`).
    pub fn activity_security_figures(&self) -> Value {
        self.activity.security_figures()
    }

    /// The activity log's state (file, lines lost, writable, last chain check).
    pub fn activity_status(&self) -> Value {
        self.activity.status()
    }

    /// Check the live activity log's chain now (blocking: reads the file).
    pub fn activity_verify_now(&self) -> Option<crate::activity::Verified> {
        self.activity.verify_now()
    }

    /// The primed clusters as compliance reads them: (id, url, tls, holds a credential).
    pub(crate) fn primed_clusters_brief(&self) -> Vec<(String, String, Option<String>, bool)> {
        let default = self.cluster_secrets.status(crate::cluster_secrets::DEFAULT).is_some();
        let mut v: Vec<_> = self.primed.read().clusters.values().map(|c| {
            let own = self.cluster_secrets.status(&crate::cluster_secrets::config_key(&c.id)).is_some();
            (c.id.clone(), c.url.clone(), c.tls.clone(), c.auth_header.is_some() || own || default)
        }).collect();
        v.sort();
        v
    }

    /// The mail server's security as in force (mail.json under config.txt), when one is configured.
    pub(crate) fn mail_security_in_force(&self) -> Option<crate::report::mail::Security> {
        let file: crate::report::mail::MailFile = self.reports.read_json(crate::report::mail::FILE);
        let e = crate::report::mail::effective(&file, crate::settings::get());
        e.configured().then_some(e.security)
    }

    /// Wait for the activity log's writer thread to catch up with what has been recorded.
    pub fn flush_activity(&self) {
        self.activity.flush();
    }

    async fn dispatch(self: &Arc<Self>, msg: Value, caller: Option<Caller>, reauth: Reauth) -> Value {
        let t = msg.get("type").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if self.edition.uses_accounts() {
            if let Err(denied) = self.gate(&t, &msg, caller.as_ref()) {
                return denied;
            }
        }
        match t.as_str() {
            "WHOAMI" => json!({
                "ok": true,
                "edition": self.edition,
                "authRequired": self.edition.uses_accounts(),
                "needsBootstrap": self.needs_bootstrap(),
                "apiTokens": self.edition.uses_api_tokens(),
                // The shipped username and whether its password still works used to ride
                // along here so the sign-in screen could print them. The screen does not
                // print them any more, and answering "is the default password still good,
                // and what is the username" to an unauthenticated caller is handing over
                // the first half of a login.
                "caller": caller.as_ref().map(|c| c.public()),
            }),
            "ACTIVITY_LIST" => {
                let limit = msg.get("limit").and_then(Value::as_u64).unwrap_or(300).clamp(1, crate::activity::RING as u64) as usize;
                let user = msg.get("user").and_then(Value::as_str);
                let failed = msg.get("failedOnly").and_then(Value::as_bool).unwrap_or(false);
                json!({ "ok": true, "events": self.activity.list(limit, user, failed), "file": self.activity.path(),
                        "covers": self.activity.coverage(), "log": self.activity.status() })
            }
            // Re-check the live activity log's hash chain now (docs/ACTIVITY-LOG.md "Tamper evidence").
            "ACTIVITY_VERIFY" => {
                let me = self.clone();
                let checked = tokio::task::spawn_blocking(move || me.activity_verify_now()).await.ok().flatten();
                match checked {
                    Some(v) => json!({ "ok": true, "verify": v.to_json(), "log": self.activity.status() }),
                    None => json!({ "ok": false, "kind": "not_configured", "message": "there is no activity log file to check (ACTIVITY_LOG is off)" }),
                }
            }
            // The cluster-secrets key: its id and source, and rotation (key_rotation.rs).
            "SECRET_KEY_ROTATE" | "SECRET_KEY_STATUS" => self.secret_key_msg(&t, caller.as_ref()).await,
            "LOGIN" => self.login(&msg),
            "SSO_EXCHANGE" => self.sso_exchange(&msg),
            "CONFIG_VIEW" => self.config_view(caller.as_ref()).await,
            "ZABBIX_CLUSTERS" => self.zabbix_clusters(caller.as_ref()),
            // A sync already going (the timer's, or one a link change started) is waited for —
            // it may have read the old state — then this one runs (docs/JOBS.md).
            "ZABBIX_SYNC" => {
                let who = crate::jobs::Trigger::manual(caller.as_ref().map(|c| c.name.as_str()).unwrap_or("local"));
                self.zabbix_sync_after_open(who, ZBX_SYNC_WAIT_PERSON).await
            }
            "ZABBIX_METRICS" => self.zabbix_metrics(&msg).await,
            "ZABBIX_LINK_GET" | "ZABBIX_LINK_SET" | "ZABBIX_LINK_TEST" | "ZABBIX_PAIR_BEGIN" | "ZABBIX_UNPAIR" => {
                self.zabbix_link_msg(&t, &msg, caller.as_ref()).await
            }
            "LOGOUT" => {
                if let Some(tok) = msg.get("session").and_then(|v| v.as_str()) {
                    self.sessions.end(tok);
                }
                json!({ "ok": true })
            }
            "BOOTSTRAP_ADMIN" => self.bootstrap_admin(&msg),
            "USER_LIST" | "USER_ADD" | "USER_REMOVE" | "USER_SET_ROLE" | "USER_UNPIN_ROLE" | "USER_SET_PASSWORD" | "USER_SET_LOCKED" | "USER_SET_BLOCKED" | "USER_LOGINS" | "USER_SET_BREAK_GLASS" => {
                self.users_msg(&t, &msg, caller.as_ref())
            }
            "TOKEN_LIST" | "TOKEN_CREATE" | "TOKEN_REVOKE" => self.tokens_msg(&t, &msg),
            "KEY_UPLOAD" | "KEY_LIST" | "KEY_DELETE" => self.keys_msg(&t, &msg),
            "CONFIG_HISTORY" | "CONFIG_RESTORE" => self.history_msg(&t, &msg),
            "PING" => self.ping(caller.as_ref()).await,
            "PRIME" => {
                // Hosted: what this admin's browser still carries is kept encrypted first, so the
                // core never needs it from a browser again (keep_offered_credentials).
                self.keep_offered_credentials(&msg, caller.as_ref().map(|c| c.name.as_str()).unwrap_or("-"));
                self.prime(msg).await
            }
            "CREDENTIAL_STATUS" | "CREDENTIAL_SET" | "CREDENTIAL_CLEAR" | "CREDENTIAL_PROMOTE" => self.credential_msg(&t, &msg, caller.as_ref()).await,
            "FORGET" => {
                {
                    let mut p = self.primed.write();
                    p.clusters.clear();
                }
                self.read_cache.clear();
                self.forget_persisted_prime();
                self.set_writes_unlocked(false);
                self.forget_connections();
                self.close_tunnels().await;
                json!({ "ok": true })
            }
            "ES" => self.es(msg, caller.as_ref()).await,
            "ABORT_REQUESTS" => self.abort_requests(&msg, caller.as_ref()),
            "FLEET_STATE" => self.fleet_state_msg(&msg, caller.as_ref()),
            "CLUSTER_DATASET" => self.cluster_dataset_msg(&msg, caller.as_ref()).await,
            "REFRESH" => self.refresh_msg(&msg, caller.as_ref()),
            "POLICY_GET" | "POLICY_SET" => self.policy_msg(&t, &msg, caller.as_ref()),
            "POLICY_PAUSE" | "POLICY_RESUME" => self.policy_pause_msg(&t, &msg, caller.as_ref()),
            "EVENTS_TICKET" => self.events_ticket_msg(caller.clone(), reauth),
            "DELAY_SINK_GET" | "DELAY_SINK_SET" | "DELAY_SINK_RUN" => self.delay_sink_msg(&t, &msg, caller.as_ref()).await,
            // The log delay report (docs/LOGDELAY.md): read from the built-in store; settings an admin's.
            "LOGDELAY_SUMMARY" | "LOGDELAY_CLUSTER" | "LOGDELAY_DEVICE" | "LOGDELAY_LOGTYPE" | "LOGDELAY_SEARCH" | "LOGDELAY_FIXES"
            | "LOGDELAY_BOARD" | "LOGDELAY_SETTINGS_GET" | "LOGDELAY_SETTINGS_SET" => self.logdelay_msg(&t, &msg, caller.as_ref()).await,
            // Log Delay › Reports (docs/LOGDELAY.md "Reports"): date-wise, weekly, trend, kept files.
            "LOGDELAY_REPORT_DAY" | "LOGDELAY_REPORT_WEEK" | "LOGDELAY_REPORT_LIST" | "LOGDELAY_REPORT_XLSX" | "LOGDELAY_REPORT_FILE"
            | "LOGDELAY_REPORT_GENERATE" | "LOGDELAY_REPORT_REINDEX" | "LOGDELAY_TREND" => self.ldr_msg(&t, &msg, caller.as_ref()).await,
            // The history store (docs/HISTORY.md): a dedicated endpoint, never a monitored cluster.
            "HISTORY_STORE_GET" | "HISTORY_STORE_SET" | "HISTORY_STORE_TEST" | "HISTORY_STORE_ARM" | "HISTORY_STORE_BACKFILL" => {
                self.history_store_msg(&t, &msg, caller.as_ref()).await
            }
            "HISTORY_QUERY" => self.history_query(&msg).await,
            // Backend routing (docs/HISTORY.md "Backend routing"): where each kind of record goes.
            "DATA_ROUTING_GET" | "DATA_ROUTING_SET" | "DATA_ROUTING_STATUS" => self.data_routing_msg(&t, &msg, caller.as_ref()).await,
            "ALERT_EVENTS_PUT" => self.alert_events_put(&msg, caller.as_ref()),
            "HOUSEKEEPING_GET" | "HOUSEKEEPING_RUN" => self.housekeeping_msg(&t, &msg, caller.as_ref()).await,
            // The daily index-volume record (docs/VOLUME.md).
            "VOLUME_SETTINGS" | "VOLUME_FIELDS_CHECK" | "VOLUME_DAILY" | "VOLUME_MONTHLY" | "VOLUME_BREAKDOWN"
            | "VOLUME_MONTHLY_ALL" | "VOLUME_RUN" | "VOLUME_LAYOUT_GET" | "VOLUME_LAYOUT_SET" | "VOLUME_PATTERN_CHECK" => {
                self.volume_msg(&t, &msg, caller.as_ref()).await
            }
            // Volume reports and the mail that carries them (docs/VOLUME.md "Reports and mail").
            "REPORT_RUN" | "REPORT_JOBS" | "REPORT_STOP" | "REPORT_CLEAR" | "REPORT_DOWNLOAD" | "REPORT_CONCURRENCY_SET"
            | "MAIL_SETTINGS_GET" | "MAIL_SETTINGS_SET" | "MAIL_TEST" | "REPORT_SCHEDULE_GET" | "REPORT_SCHEDULE_SET"
            | "REPORT_SEND_NOW" | "HOSTS_QUERY" => self.report_msg(&t, &msg, caller.as_ref()).await,
            "NOTIFY_PUT" | "NOTIFY_LIST" | "NOTIFY_CLEAR" => self.notify_msg(&t, &msg, caller.as_ref()),
            "PREFS_GET" | "PREFS_SET" => self.prefs_msg(&t, &msg, caller.as_ref()),
            "SNAPSHOT_RUNNING" => self.snapshot_running_msg(&msg, caller.as_ref()),
            // Play, the NOC wall display (docs/PLAY.md), and the shared acknowledgements.
            // PLAY_EXCHANGE needs the client's address and is answered in handle_reply_as_from_at;
            // reached here (no address known) a link limited to some addresses is refused.
            "PLAY_EXCHANGE" => self.play_exchange(&msg, None),
            "PLAY_LINK_CREATE" | "PLAY_LINK_LIST" | "PLAY_LINK_REVOKE" | "PLAY_LINK_SET" | "PLAY_CONFIG_GET" | "PLAY_CONFIG_SET"
            | "PLAY_NODE_FORGET" | "PLAY_STATE" | "PLAY_ZOOM_SET" | "PLAY_SHARE_PUT" | "PLAY_SHARE_GET" | "ACK_LIST" | "ACK_SET" | "ACK_CLEAR" => {
                self.play_msg(&t, &msg, caller.as_ref()).await
            }
            // Scoped to the clusters the caller may see (Zabbix group scope): a silence names a
            // cluster, so listing, setting or removing one for a cluster you cannot see is refused.
            // Saved REST console queries: the caller's own and every shared one. The page
            // redacts secrets before saving; ownership decides who may change or delete.
            "QUERY_LIST" => {
                let user = caller.as_ref().map(|c| c.name.clone()).unwrap_or_else(|| "local".into());
                json!({ "ok": true, "queries": self.saved_queries.visible_to(&user), "user": user })
            }
            "QUERY_SAVE" | "QUERY_DELETE" => {
                let user = caller.as_ref().map(|c| c.name.clone()).unwrap_or_else(|| "local".into());
                // The override is for an administrator of the whole install: one limited to some
                // clusters (Zabbix group scope) manages only their own queries, like anyone else.
                let admin = caller.as_ref().is_none_or(|c| c.role >= Role::Admin && c.scope.is_none());
                let s = |k: &str| msg.get(k).and_then(Value::as_str).unwrap_or("");
                let res = if t == "QUERY_SAVE" {
                    self.saved_queries.put(&user, admin, crate::saved_queries::Draft {
                        id: msg.get("id").and_then(Value::as_str), name: s("name"), method: s("method"), path: s("path"),
                        body: s("body"), shared: msg.get("shared").and_then(Value::as_bool).unwrap_or(false), note: s("note"),
                    })
                } else {
                    self.saved_queries.delete(&user, admin, s("id"))
                };
                match res {
                    Ok(q) => json!({ "ok": true, "query": q, "queries": self.saved_queries.visible_to(&user) }),
                    Err(e) => json!({ "ok": false, "kind": if e.starts_with("only its owner") { "forbidden" } else { "bad_request" }, "message": e }),
                }
            }
            "CLUSTER_META_GET" | "CLUSTER_META_SET" => self.cluster_meta_msg(&t, &msg, caller.as_ref()),
            "PLAN_TEMPLATES_GET" | "PLAN_TEMPLATES_SET" => self.plan_templates_msg(&t, &msg, caller.as_ref()),
            "BACKUP_STATUS" | "BACKUP_CREATE" | "BACKUP_DOWNLOAD" | "BACKUP_DELETE" | "BACKUP_SCHEDULE_SET" | "BACKUP_PREVIEW" | "BACKUP_RESTORE" => {
                self.backup_msg(&t, &msg, caller.as_ref()).await
            }
            "SILENCE_LIST" => {
                let list = self.silences_visible(caller.as_ref());
                json!({ "ok": true, "silences": list })
            }
            "SILENCE_SET" => {
                let by = caller.as_ref().map(|c| c.name.clone()).unwrap_or_else(|| "local".into());
                let (scope, target) = (msg.get("scope").and_then(Value::as_str).unwrap_or(""), msg.get("target").and_then(Value::as_str).unwrap_or(""));
                if !self.silence_allowed(caller.as_ref(), scope, target) {
                    return json!({ "ok": false, "kind": "forbidden", "message": "that is not a cluster you can see" });
                }
                let minutes = msg.get("minutes").and_then(Value::as_u64);
                match self.silences.add(scope, target, minutes, msg.get("reason").and_then(Value::as_str).unwrap_or(""), &by) {
                    Ok(s) => {
                        tracing::info!(target: "audit", user = %by, scope = %s.scope, target = %s.target, until = s.until, reason = %s.reason, "alert silenced");
                        self.routing_alert_event(self.silence_event("silenced", &s));
                        json!({ "ok": true, "silence": s, "silences": self.silences_visible(caller.as_ref()) })
                    }
                    Err(e) => json!({ "ok": false, "kind": "bad_request", "message": e }),
                }
            }
            "SILENCE_CLEAR" => {
                let by = caller.as_ref().map(|c| c.name.clone()).unwrap_or_else(|| "local".into());
                let id = msg.get("id").and_then(Value::as_str).unwrap_or("");
                match self.silences.list().into_iter().find(|s| s.id == id) {
                    Some(s) if !self.silence_allowed(caller.as_ref(), &s.scope, &s.target) =>
                        json!({ "ok": false, "kind": "forbidden", "message": "that silence is for a cluster you cannot see" }),
                    None => json!({ "ok": false, "kind": "not_found", "message": "no such silence (it may have ended)" }),
                    Some(_) => match self.silences.remove(id) {
                        Ok(Some(s)) => {
                            tracing::info!(target: "audit", user = %by, scope = %s.scope, target = %s.target, "alert silence removed");
                            self.routing_alert_event(crate::data_routing::AlertEvent { by: by.clone(), at: crate::fleet::now_ms(), ..self.silence_event("unsilenced", &s) });
                            json!({ "ok": true, "silences": self.silences_visible(caller.as_ref()) })
                        }
                        Ok(None) => json!({ "ok": false, "kind": "not_found", "message": "no such silence (it may have ended)" }),
                        Err(e) => json!({ "ok": false, "kind": "io", "message": e }),
                    },
                }
            }
            "LOGMAP_NOTE_LIST" | "LOGMAP_NOTE_SET" | "LOGMAP_NOTE_CLEAR" => self.logmap_note_msg(&t, &msg, caller.as_ref()),
            // Snapshot sizes, measured by the core (repo_size; Snapshots › Repositories' backup disk).
            "REPO_SIZE_GET" | "REPO_SIZE_RUN" => self.repo_size_msg(&t, &msg, caller.as_ref()).await,
            "TUNNELS" => json!({ "ok": true, "tunnels": self.tunnels_for(caller.as_ref()).await }),
            "TUNNEL_RECONNECT" => {
                let id = msg.get("jumpId").and_then(|v| v.as_str()).unwrap_or("");
                let ts = self.tunnels.read().await;
                match ts.get(id) {
                    Some(r) => {
                        r.tunnel.close().await;
                        r.tunnel.reset_backoff();
                        json!({ "ok": true })
                    }
                    None => json!({ "ok": false, "message": format!("no tunnel {id}") }),
                }
            }
            "TRUST_CERT" => {
                let host = msg.get("host").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let fp = msg.get("sha256").and_then(|v| v.as_str()).map(String::from);
                let seen = self.pins.last_seen(&host);
                match (fp.or(seen.as_ref().map(|c| c.sha256.clone())), seen) {
                    (Some(fp), seen) => {
                        self.pins.trust_cert(&host, &fp, seen.as_ref().map(|c| c.subject.as_str()).unwrap_or(""));
                        self.forget_connections();
                        json!({ "ok": true, "host": host, "sha256": fp })
                    }
                    _ => json!({ "ok": false, "message": "no certificate has been seen for that host yet" }),
                }
            }
            "UNTRUST_CERT" => {
                let host = msg.get("host").and_then(|v| v.as_str()).unwrap_or("");
                self.pins.untrust_cert(host);
                self.forget_connections();
                json!({ "ok": true })
            }
            "TRUST_HOSTKEY" => {
                let id = msg.get("jumpId").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let ts = self.tunnels.read().await;
                let Some(r) = ts.get(&id) else { return json!({ "ok": false, "message": format!("no tunnel {id}") }) };
                let Some((fp, kt)) = r.tunnel.offered_hostkey() else {
                    return json!({ "ok": false, "message": "the jump host has not presented a key yet" });
                };
                if let Some(want) = msg.get("fingerprint").and_then(|v| v.as_str()) {
                    if want != fp {
                        return json!({ "ok": false, "message": "fingerprint no longer matches what the host offers" });
                    }
                }
                self.pins.trust_hostkey(&id, &fp, &kt);
                r.tunnel.reset_backoff();
                json!({ "ok": true, "jumpId": id, "fingerprint": fp, "keyType": kt })
            }
            "UNTRUST_HOSTKEY" => {
                let id = msg.get("jumpId").and_then(|v| v.as_str()).unwrap_or("");
                self.pins.untrust_hostkey(id);
                if let Some(r) = self.tunnels.read().await.get(id) {
                    r.tunnel.close().await;
                    r.tunnel.reset_backoff();
                }
                json!({ "ok": true })
            }
            "TUNNEL_SECRET" => {
                // passphrase / password for a jump host, session only
                let id = msg.get("jumpId").and_then(|v| v.as_str()).unwrap_or("").to_string();
                let passphrase = msg.get("passphrase").and_then(|v| v.as_str()).map(String::from);
                let password = msg.get("password").and_then(|v| v.as_str()).map(String::from);
                let mut ts = self.tunnels.write().await;
                let Some(old) = ts.remove(&id) else { return json!({ "ok": false, "message": format!("no tunnel {id}") }) };
                old.tunnel.close().await;
                let mut spec = old.tunnel.spec.clone();
                if passphrase.is_some() {
                    spec.passphrase = passphrase;
                }
                if password.is_some() {
                    spec.password = password;
                }
                drop(old);
                match self.make_route(spec).await {
                    Ok(r) => {
                        ts.insert(id, r);
                        self.forget_connections();
                        json!({ "ok": true })
                    }
                    Err(e) => json!({ "ok": false, "message": e }),
                }
            }
            // The operator's write unlock, for actions taken by hand in the UI. Held in
            // memory for this session only; a request must still ask for it per-request
            // (`allowWrites`), so nothing that polls in the background can write while
            // it is on.
            "WRITE_UNLOCK" => {
                let on = msg.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
                self.set_writes_unlocked(on);
                json!({ "ok": true, "writesUnlocked": on })
            }
            // How many requests this app has sent to each cluster lately — the answer to
            // "are we stressing Elasticsearch", as a number.
            "REQUEST_STATS" => json!({ "ok": true, "requests": self.requests_for(caller.as_ref()) }),
            "REQUEST_LOG" => self.request_log_for(caller.as_ref(), &msg),
            "SYSTEM_HEALTH" => self.system_health(caller.as_ref()).await,
            "HEALTH_HISTORY" => self.health_history(&msg, caller.as_ref()),
            // Jobs (docs/JOBS.md): the registry, each job's state and the run log.
            "JOBS_LIST" => self.jobs_list(&msg, caller.as_ref()).await,
            "JOB_RUN_DETAIL" => self.job_run_detail(&msg, caller.as_ref()).await,
            "SLOW_SEARCHES" => self.slow_searches(&msg, caller.as_ref()).await,
            "REQUEST_COST" => self.request_cost(caller.as_ref()),
            // The job controls (docs/JOBS.md): run now, pause, resume, cancel, retry, create, settings.
            "JOB_RUN" | "JOB_PAUSE" | "JOB_RESUME" | "JOB_CANCEL" | "JOB_RETRY" | "JOB_CREATE" | "JOB_DELETE"
            | "JOB_SETTINGS_GET" | "JOB_SETTINGS_SET" => self.job_msg(&t, &msg, caller.as_ref()).await,
            "PINS" => {
                self.refresh_trust_switch().await;
                json!({ "ok": true, "pins": self.pins_for(caller.as_ref()) })
            }
            "CONFIG_READ" => {
                let path = msg.get("path").and_then(|v| v.as_str()).unwrap_or("");
                match tokio::fs::read_to_string(path).await {
                    Ok(text) => {
                        let meta = tokio::fs::metadata(path).await.ok();
                        json!({ "ok": true, "path": path, "text": text,
                                "size": meta.as_ref().map(|m| m.len()),
                                "lastModified": meta.and_then(|m| m.modified().ok())
                                    .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok()).map(|d| d.as_millis() as u64) })
                    }
                    // "not there yet" and "there but unreadable" call for different
                    // answers from the UI: the first is a fresh install, the second is a
                    // fault. Typed here so no caller has to match on the message text.
                    Err(e) => {
                        let kind = if e.kind() == std::io::ErrorKind::NotFound { "not_found" } else { "io_error" };
                        json!({ "ok": false, "kind": kind, "message": format!("cannot read {path}: {e}") })
                    }
                }
            }
            "FILE_WRITE" | "CONFIG_WRITE" | "CONFIG_WRITE_EXAMPLE" => {
                // atomic: write .tmp then rename; private permissions where the OS has them
                let path = msg.get("path").and_then(|v| v.as_str()).unwrap_or("");
                let text = msg.get("text").and_then(|v| v.as_str()).unwrap_or("");
                if path.is_empty() {
                    return json!({ "ok": false, "message": "no path" });
                }
                let p = std::path::PathBuf::from(path);
                // Keep what is there before replacing it. A config edited from the UI is
                // edited by hand no longer, so an undo has to come from somewhere. The
                // record of who saved and what changed is made here, from the two texts.
                let pending = (t == "CONFIG_WRITE").then(|| self.history.keep_before(&p, text, &self.saver_name(caller.as_ref())));
                let kept = pending.as_ref().is_some_and(|k| k.kept);
                match write_text_atomic(&p, text).await {
                    Ok(()) => {
                        // Recorded only now: a save that failed must not be in the history as a save.
                        if let Some(k) = &pending {
                            self.history.record(k);
                        }
                        json!({ "ok": true, "path": path, "bytes": text.len(), "keptVersion": kept })
                    }
                    Err(message) => json!({ "ok": false, "message": message }),
                }
            }
            "CLUSTER_SAVE" => self.cluster_save(&msg, caller.as_ref()).await,
            "ZABBIX_CLUSTER_SAVE" => self.zabbix_cluster_save(&msg, caller.as_ref()).await,
            "ZABBIX_CONFLICT_DECIDE" => self.zabbix_conflict_decide(&msg, caller.as_ref()).await,
            "ZABBIX_SYNC_PREVIEW" => self.zabbix_sync_preview(caller.as_ref()).await,
            "AUTOMATIONS_SAVE" => self.automations_save(&msg, caller.as_ref()).await,
            "ZABBIX_ROLEMAP_GET" | "ZABBIX_ROLEMAP_SET" | "ZABBIX_ROLEMAP_PREVIEW" => self.rolemap_msg(&t, &msg, caller.as_ref()).await,
            "ZABBIX_USERS" => self.zabbix_users_msg().await,
            "SEAL" => {
                let plain = msg.get("plain").and_then(|v| v.as_str()).unwrap_or("");
                let master = msg.get("master").and_then(|v| v.as_str()).unwrap_or("");
                match crate::crypto::seal(plain, master) {
                    Ok(v) => json!({ "ok": true, "value": v }),
                    Err(e) => json!({ "ok": false, "message": e }),
                }
            }
            "OPEN" => {
                let value = msg.get("value").and_then(|v| v.as_str()).unwrap_or("");
                let master = msg.get("master").and_then(|v| v.as_str()).unwrap_or("");
                match crate::crypto::open(value, master) {
                    Ok(p) => json!({ "ok": true, "plain": p }),
                    Err(crate::crypto::OpenError::WrongMaster) => json!({ "ok": false, "kind": "bad_master", "message": "master password not accepted" }),
                    Err(crate::crypto::OpenError::NotSealed) => json!({ "ok": true, "plain": value, "unsealed": true }),
                    Err(_) => json!({ "ok": false, "kind": "malformed", "message": "the encrypted value is malformed" }),
                }
            }
            #[cfg(feature = "vault")]
            "VAULT_GET" | "VAULT_SET" | "VAULT_DEL" => crate::vault::handle(&t, &msg),
            "ENABLE_NET_ERRORS" => json!({ "ok": true, "always": true }),
            "BADGE" | "OPEN_APP" => json!({ "ok": true }),
            _ => json!({ "ok": false, "kind": "bad_message", "message": format!("Unknown message type {t:?}") }),
        }
    }

    fn record_request(&self, cluster: &str) {
        // The history store is not a cluster: its requests are in the Request Centre's log
        // (origin `history-store`), not among the clusters' rates.
        if cluster == crate::history_store::STORE_ID {
            return;
        }
        let mut log = self.request_log.lock();
        let q = log.entry(cluster.to_string()).or_default();
        q.push_back(std::time::Instant::now());
        // Keep the queue bounded even for a very chatty cluster.
        while q.len() > 10_000 {
            q.pop_front();
        }
    }

    /// Requests sent to each cluster within `window` (at most `REQUEST_WINDOW`, which is
    /// all that is kept). The one count behind the Request Centre's rate and the Zabbix
    /// push's requests per minute. Old entries are dropped as they age out, so memory
    /// stays flat.
    pub(crate) fn sent_counts(&self, window: std::time::Duration) -> Vec<(String, usize)> {
        let now = std::time::Instant::now();
        let window = window.min(REQUEST_WINDOW);
        let mut log = self.request_log.lock();
        log.iter_mut().map(|(cluster, q)| {
            while q.front().map(|t| now.duration_since(*t) > REQUEST_WINDOW).unwrap_or(false) {
                q.pop_front();
            }
            // Newest at the back: count from there until one is older than the window.
            let n = q.iter().rev().take_while(|t| now.duration_since(**t) <= window).count();
            (cluster.clone(), n)
        }).collect()
    }

    /// Requests sent to each cluster in the last `REQUEST_WINDOW`, plus the rate that
    /// implies.
    pub fn request_stats(&self) -> Value {
        let secs = REQUEST_WINDOW.as_secs_f64();
        let out: serde_json::Map<String, Value> = self.sent_counts(REQUEST_WINDOW).into_iter().map(|(cluster, n)| {
            (cluster, json!({
                "last5m": n,
                "perMinute": (n as f64) / (secs / 60.0),
                "perSecond": (n as f64) / secs,
            }))
        }).collect();
        json!({ "windowSec": REQUEST_WINDOW.as_secs(), "clusters": out })
    }

    /// Everything the Zabbix push sends, read as a snapshot: each lock taken briefly and
    /// let go, none held across another and none across an await. Aggregates only — no
    /// cluster is named in what this returns. See `zbx_push`.
    pub(crate) fn push_figures(&self, window: std::time::Duration) -> crate::zbx_push::Figures {
        let window_ms = window.as_millis() as u64;
        let load = self.gate.load();
        let w = self.gate.window(window_ms);
        let sent: usize = self.sent_counts(window).iter().map(|(_, n)| n).sum();
        let cfg = self.req_cfg.read().clone();
        let (_, read_cache_used) = self.read_cache.usage();
        // There is no per-cluster pause since 0.3.44; the key stays, truthfully 0, for the
        // template items that read it.
        let (policy_mode, paused_all, paused_clusters) = {
            let pol = self.fleet.policy.read();
            (pol.mode.as_str(), pol.paused.active(crate::fleet::now_ms()), 0)
        };
        let (cache_used, cache_budget) = {
            let budget = self.fleet.cfg.read().cache_bytes as u64;
            (self.fleet.state.lock().total_cost() as u64, budget)
        };
        crate::zbx_push::Figures {
            clock: std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_secs()).unwrap_or(0),
            load,
            window: w,
            sent,
            global_limit: cfg.limits.global,
            queue_max: cfg.limits.queue_max,
            queue_wait_ms: cfg.limits.queue_wait_ms,
            policy_mode,
            paused_all,
            paused_clusters,
            cache_used_bytes: cache_used,
            cache_budget_bytes: cache_budget,
            inflight_used_bytes: self.body_budget.in_use_bytes(),
            inflight_budget_bytes: self.body_budget.total_bytes(),
            read_cache_used_bytes: read_cache_used,
            read_cache_budget_bytes: cfg.read_cache_bytes,
            memory_limit_bytes: crate::memory::budget().limit_bytes,
            clusters: self.all_specs().len(),
        }
    }

    /// The clusters configured now, for housekeeping to tell a removed cluster from one that
    /// is merely not known yet. `Err` says why the list cannot be believed: nothing is
    /// primed (a restart before an admin's page primes the desktop app, or the hosted core
    /// before it restores its setup), or Zabbix is configured and its hosts have not been
    /// read once — treating either as "every cluster was removed" would empty the cache.
    pub(crate) fn housekeeping_known_clusters(&self) -> Result<std::collections::HashSet<String>, String> {
        let ids: std::collections::HashSet<String> = self.all_specs().into_iter().map(|s| s.id).collect();
        if ids.is_empty() {
            return Err("no clusters are configured yet, so none can be called removed".into());
        }
        if self.zabbix_list_pending() {
            return Err("the Zabbix cluster list has not been read yet".into());
        }
        Ok(ids)
    }

    /// Zabbix is configured and its clusters have not been read since the core started: the
    /// list of clusters is not whole yet.
    fn zabbix_list_pending(&self) -> bool {
        self.edition == Edition::Hosted && self.zbx_api().configured() && self.zbx_sync.read().last_ok.is_none()
    }

    /// The stores housekeeping tidies, for `housekeeping.rs`, which cannot see this struct's
    /// private fields.
    pub(crate) fn housekeeping_stores(&self) -> crate::housekeeping::Stores<'_> {
        crate::housekeeping::Stores {
            tokens: &self.tokens,
            notify: &self.notify,
            silences: &self.silences,
            activity: &self.activity,
        }
    }

    /// Housekeeping for the maps that grow with the clusters seen, the people who asked and
    /// the minutes gone by. `known` is the clusters configured now — `None` when that is not
    /// settled yet, in which case only what has expired by time goes. Returns what went (or
    /// would, on a dry run), by name.
    pub(crate) fn housekeep_memory(&self, known: Option<&std::collections::HashSet<String>>, dry_run: bool) -> Vec<(&'static str, usize)> {
        let now = crate::fleet::now_ms();
        let mut out: Vec<(&'static str, usize)> = vec![];
        let empty = std::collections::HashSet::new();
        let keep = known.unwrap_or(&empty);

        // Request counters: a cluster that was removed, or whose last request is older than
        // the reporting window, reports nothing and need not be remembered.
        {
            let mut log = self.request_log.lock();
            let t = std::time::Instant::now();
            let stale = |c: &String, q: &std::collections::VecDeque<std::time::Instant>|
                known.is_some_and(|k| !k.contains(c)) || q.back().is_none_or(|x| t.duration_since(*x) > REQUEST_WINDOW);
            let n = log.iter().filter(|(c, q)| stale(c, q)).count();
            if !dry_run {
                log.retain(|c, q| !stale(c, q));
            }
            out.push(("request counters", n));
        }
        // The gate's own per-cluster and per-jump-host counts remove themselves at zero, and
        // a shared request leaves the flight table when it ends; what can outlive a removed
        // cluster is the read cache and the reaper's list of abandoned reads.
        {
            // Without a settled cluster list every cluster looks unknown; keep them all.
            let n = if known.is_some() { self.read_cache.prune_clusters(keep, dry_run) } else { 0 };
            out.push(("read cache entries", n));
        }
        {
            let mut log = self.requests.lock();
            let n = if known.is_some() { log.abandoned.keys().filter(|c| !keep.contains(*c)).count() } else { 0 };
            if n > 0 && !dry_run {
                log.abandoned.retain(|c, _| keep.contains(c));
            }
            out.push(("abandoned-read marks", n));
        }
        {
            let n = if known.is_some() { self.transport.prune_clients(keep, dry_run) } else { 0 };
            out.push(("connection clients", n));
        }
        {
            let mut c = self.zbx_metrics_cache.lock();
            let ttl = std::time::Duration::from_secs(120);
            let n = c.values().filter(|(at, _)| at.elapsed() >= ttl).count();
            if !dry_run {
                c.retain(|_, (at, _)| at.elapsed() < ttl);
            }
            out.push(("Zabbix metric cache entries", n));
        }
        out.push(("Zabbix sign-in nonces and codes", self.zbx.sweep_expired(dry_run)));
        out.push(("Zabbix link budgets", self.zbx_link.sweep_expired(dry_run)));
        let (st, tickets) = self.fleet.sweep_memory(known, now, dry_run);
        out.push(("poller throttles", st.throttles));
        out.push(("poller request windows", st.budget_windows));
        out.push(("poller watch marks", st.watched));
        out.push(("poller refresh limiters", st.refresh_limits));
        out.push(("poller idle counters", st.running_counters));
        out.push(("event-stream tickets", tickets));
        out
    }

    /// Whether this caller may silence (or un-silence) that target: the cluster that owns it,
    /// resolved among every known cluster id (silences::cluster_of), must be one they see.
    /// A silence as an alert event for the store (data_routing.rs): the key is the alert's for
    /// an alert silence, the cluster id for a cluster-wide one.
    fn silence_event(&self, event: &str, s: &crate::silences::Silence) -> crate::data_routing::AlertEvent {
        let known: Vec<String> = self.all_specs().into_iter().map(|c| c.id).collect();
        crate::data_routing::AlertEvent {
            event: event.into(), key: s.target.clone(),
            cluster_id: crate::silences::cluster_of(&s.scope, &s.target, &known).cloned(),
            scope: Some(s.scope.clone()), target: Some(s.target.clone()),
            by: s.by.clone(), at: s.at, reason: Some(s.reason.clone()).filter(|r| !r.is_empty()), until: s.until,
            ..crate::data_routing::AlertEvent::default()
        }
    }

    fn silence_allowed(&self, caller: Option<&Caller>, scope: &str, target: &str) -> bool {
        let known: Vec<String> = self.all_specs().into_iter().map(|s| s.id).collect();
        let visible: std::collections::HashSet<String> = self.fleet_visible(caller).into_iter().collect();
        crate::silences::cluster_of(scope, target, &known).is_some_and(|id| visible.contains(id))
    }

    /// `CLUSTER_META_GET` (user) / `CLUSTER_META_SET` (admin), hosted: each cluster's type,
    /// ULM bucket and whether SLM is expected (`cluster_meta`). Scoped to the clusters the
    /// caller sees. GET answers `{ok, clusters: {<id>: {type, ulm: {enabled?, bucket}, slm?,
    /// source: "set"|"zabbix-tag", setBy?, setAt?}}}` — only the clusters that have an entry
    /// or a Zabbix tag; the rest follow the On-Prem defaults in the page. SET takes
    /// `{clusterId, meta: {type, ulm: {enabled, bucket}, slm} | null}` (null forgets it).
    fn cluster_meta_msg(&self, t: &str, msg: &Value, caller: Option<&Caller>) -> Value {
        if self.edition != Edition::Hosted {
            return json!({ "ok": false, "kind": "not_available",
                           "message": "cluster type is kept on the server only in the hosted build; this one keeps `type`, `ulm` and `slm` on the cluster in the config file" });
        }
        let visible: std::collections::HashSet<String> = self.fleet_visible(caller).into_iter().collect();
        if t == "CLUSTER_META_SET" {
            let by = caller.map(|c| c.name.clone()).unwrap_or_else(|| "local".into());
            let id = msg.get("clusterId").and_then(Value::as_str).unwrap_or("").trim().to_string();
            if !visible.contains(&id) {
                return json!({ "ok": false, "kind": "forbidden", "message": "that is not a cluster you can see" });
            }
            let meta = match msg.get("meta") {
                None | Some(Value::Null) => None,
                Some(m) => match crate::cluster_meta::parse(m, &by, crate::fleet::now_ms()) {
                    Ok(m) => Some(m),
                    Err(e) => return json!({ "ok": false, "kind": "bad_request", "message": e }),
                },
            };
            if let Err(e) = self.cluster_meta.set(&id, meta.clone()) {
                return json!({ "ok": false, "kind": "io", "message": e });
            }
            match &meta {
                Some(m) => tracing::info!(target: "audit", user = %by, cluster = %id, kind = %m.kind, ulm = m.ulm.enabled,
                                          bucket = %m.ulm.bucket, slm = m.slm.as_deref(), "cluster type set"),
                None => tracing::info!(target: "audit", user = %by, cluster = %id, "cluster type cleared"),
            }
        }
        let kept = self.cluster_meta.all();
        let seeds = self.zbx_sync.read().kinds.clone();
        let mut out = serde_json::Map::new();
        for id in &visible {
            if let Some(m) = kept.get(id) {
                let mut v = serde_json::to_value(m).unwrap_or(Value::Null);
                v["source"] = json!("set");
                out.insert(id.clone(), v);
            } else if let Some(k) = seeds.get(id) {
                out.insert(id.clone(), json!({ "type": k, "ulm": { "bucket": "" }, "source": "zabbix-tag" }));
            }
        }
        json!({ "ok": true, "clusters": out })
    }

    /// `LOGMAP_NOTE_LIST {cluster}` (user), `LOGMAP_NOTE_SET {cluster, family, from, to, text, id?}`
    /// and `LOGMAP_NOTE_CLEAR {id}` (operator): people's comments on log availability periods
    /// (`logmap_notes`), on the clusters the caller sees. Set and clear are audited and are
    /// alert-stream records for the history store, like silences (docs/HISTORY.md).
    fn logmap_note_msg(&self, t: &str, msg: &Value, caller: Option<&Caller>) -> Value {
        use crate::logmap_notes::{Note, NoteError};
        let s = |k: &str| msg.get(k).and_then(Value::as_str).unwrap_or("");
        let visible = |cluster: &str| self.fleet_visible(caller).iter().any(|c| c == cluster);
        let by = caller.map(|c| c.name.clone()).unwrap_or_else(|| "local".into());
        let refuse = |e: NoteError| json!({ "ok": false, "kind": e.kind(), "message": e.message() });
        let event = |event: &str, n: &Note, at: u64| crate::data_routing::AlertEvent {
            event: event.into(), key: format!("{}:logmap:{}:{}..{}", n.cluster, n.family, n.from, n.to),
            cluster_id: Some(n.cluster.clone()), scope: Some("logmap".into()), target: Some(n.family.clone()),
            by: by.clone(), at, note: Some(n.text.clone()),
            ..crate::data_routing::AlertEvent::default()
        };
        match t {
            "LOGMAP_NOTE_LIST" => {
                let cluster = s("cluster").trim();
                if !visible(cluster) {
                    return json!({ "ok": false, "kind": "forbidden", "message": "that is not a cluster you can see" });
                }
                json!({ "ok": true, "notes": self.logmap_notes.list(cluster) })
            }
            "LOGMAP_NOTE_SET" => {
                let cluster = s("cluster").trim();
                if !visible(cluster) {
                    return json!({ "ok": false, "kind": "forbidden", "message": "that is not a cluster you can see" });
                }
                let id = msg.get("id").and_then(Value::as_str);
                let edit = id.is_some_and(|i| !i.trim().is_empty());
                let draft = crate::logmap_notes::Draft { family: s("family"), from: s("from"), to: s("to"), text: s("text") };
                match self.logmap_notes.set(cluster, id, draft, &by) {
                    Ok(n) => {
                        tracing::info!(target: "audit", user = %by, cluster = %n.cluster, family = %n.family, from = %n.from, to = %n.to,
                                       id = %n.id, edit, "log availability note {}", if edit { "edited" } else { "added" });
                        self.routing_alert_event(event(if edit { "log_note_edited" } else { "log_noted" }, &n, n.at));
                        json!({ "ok": true, "note": n, "notes": self.logmap_notes.list(cluster) })
                    }
                    Err(e) => refuse(e),
                }
            }
            _ => {
                let id = s("id").trim();
                match self.logmap_notes.get(id) {
                    None => refuse(NoteError::NotFound),
                    Some(n) if !visible(&n.cluster) =>
                        json!({ "ok": false, "kind": "forbidden", "message": "that note is for a cluster you cannot see" }),
                    Some(_) => match self.logmap_notes.clear(id, &by) {
                        Ok(n) => {
                            tracing::info!(target: "audit", user = %by, cluster = %n.cluster, family = %n.family, from = %n.from, to = %n.to,
                                           id = %n.id, "log availability note cleared");
                            let at = n.removed.as_ref().map_or_else(crate::fleet::now_ms, |r| r.at);
                            self.routing_alert_event(event("log_note_cleared", &n, at));
                            json!({ "ok": true, "notes": self.logmap_notes.list(&n.cluster) })
                        }
                        Err(e) => refuse(e),
                    },
                }
            }
        }
    }

    /// The live silences this caller may see.
    fn silences_visible(&self, caller: Option<&Caller>) -> Vec<crate::silences::Silence> {
        self.silences.list().into_iter().filter(|s| self.silence_allowed(caller, &s.scope, &s.target)).collect()
    }

    pub fn writes_unlocked(&self) -> bool {
        self.writes_unlocked.load(std::sync::atomic::Ordering::Relaxed)
    }

    fn set_writes_unlocked(&self, on: bool) {
        self.writes_unlocked.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /* ------------------------------ accounts and tokens ----------------------------- */

    /// One more password sign-in from this address, within `auth::LOGIN_PER_MIN` a minute?
    /// Counted per client address before anything is hashed, whatever name was typed. A call
    /// with no address (the in-process tests) is not counted: the hosted bridge always has one.
    fn login_budget_ok(&self, msg: &Value, source: Option<std::net::IpAddr>) -> bool {
        if source.is_none() || self.zbx_link.rate_ok("login", source, auth::LOGIN_PER_MIN) {
            return true;
        }
        let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("");
        tracing::warn!(target: "audit", user = %name.trim(), source = source.map(tracing::field::display), "login refused: rate limited");
        self.users.record_login(name, "password", Err(&auth::AuthError::Throttled(60)));
        false
    }

    fn login(self: &Arc<Self>, msg: &Value) -> Value {
        let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let password = msg.get("password").and_then(|v| v.as_str()).unwrap_or("");
        let verified = self.users.verify(name, password).and_then(|acct| {
            // LOCAL_LOGIN=break-glass-only: people sign in through the identity provider; a
            // password opens only the flagged emergency accounts. Said only after the right
            // password, like every other state of an account.
            if self.users.identity().local_login == auth::LocalLogin::BreakGlassOnly && !acct.break_glass {
                Err(auth::AuthError::Weak("password sign-in is kept for the break-glass account — sign in through your identity provider".into()))
            } else {
                Ok(acct)
            }
        });
        match verified {
            Ok(acct) => {
                let token = self.sessions.begin(&acct);
                self.users.record_login(&acct.name, "password", Ok(()));
                // One shape for "who is this", built from the account rather than
                // assembled by hand here and differently somewhere else.
                let who = Caller { name: acct.name.clone(), role: acct.role, must_change: acct.must_change, scope: acct.scope.clone(), play: None };
                json!({ "ok": true, "session": token, "caller": who.public() })
            }
            Err(e) => {
                // The name is logged. Locked, blocked and break-glass-only are told only to
                // someone who typed the right password (UserStore::verify); otherwise it is
                // "do not match", so a failed login never confirms which half was wrong.
                self.users.record_login(name, "password", Err(&e));
                json!({ "ok": false, "kind": e.kind(), "message": e.to_string() })
            }
        }
    }

    /// The first administrator. Only possible while no account exists at all, which is
    /// what stops this being a way to add one later.
    fn bootstrap_admin(self: &Arc<Self>, msg: &Value) -> Value {
        if !self.users.is_empty() {
            return json!({
                "ok": false, "kind": "forbidden",
                "message": "accounts already exist — an administrator must create further accounts",
            });
        }
        let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("");
        let password = msg.get("password").and_then(|v| v.as_str()).unwrap_or("");
        match self.users.add(name, password, Role::Admin) {
            Ok(()) => {
                tracing::info!(target: "audit", user = %name, "first administrator created");
                // Signed straight in: making someone type the password they just chose
                // adds nothing.
                match self.users.verify(name, password) {
                    Ok(acct) => {
                        let token = self.sessions.begin(&acct);
                        let who = Caller { name: acct.name.clone(), role: acct.role, must_change: acct.must_change, scope: None, play: None };
                        json!({ "ok": true, "session": token, "caller": who.public() })
                    }
                    Err(e) => json!({ "ok": false, "message": e.to_string() }),
                }
            }
            Err(e) => json!({ "ok": false, "kind": "bad_request", "message": e.to_string() }),
        }
    }

    fn users_msg(self: &Arc<Self>, t: &str, msg: &Value, caller: Option<&Caller>) -> Value {
        // Portable has no accounts, so it has no empty list of them either. Answering
        // `users: []` would be a claim about the deployment — "nobody has access here" —
        // when the truth is a claim about the build. The UI already hides the page; this
        // is for anything else that asks, which until now was told a plausible lie.
        if !self.edition.uses_accounts() {
            return json!({
                "ok": false, "kind": "unsupported", "supported": false,
                "message": "this build has no accounts: everything beside the exe, no install, \
                            nobody to sign in as. Use the installed or hosted build for accounts.",
            });
        }
        let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("").to_string();
        let me = caller.map(|c| c.name.clone()).unwrap_or_default();
        let role_arg = || {
            msg.get("role")
                .and_then(|v| v.as_str())
                .and_then(Role::parse)
                .ok_or_else(|| "role must be admin, operator, user or guest".to_string())
        };
        let done = |r: Result<(), crate::auth::AuthError>| match r {
            Ok(()) => json!({ "ok": true, "users": self.users.list().iter().map(|a| a.public()).collect::<Vec<_>>() }),
            Err(e) => json!({ "ok": false, "kind": e.kind(), "message": e.to_string() }),
        };
        let flag = |k: &str| msg.get(k).and_then(|v| v.as_bool());

        match t {
            "USER_LIST" => json!({
                "ok": true,
                "users": self.users.list().iter().map(|a| a.public()).collect::<Vec<_>>(),
                "sessions": self.sessions.count(),
                // The rules in force, so the page shows what is enforced rather than a copy.
                "sessionLimits": self.sessions.limits().to_json(),
                "passwordPolicy": self.users.policy().to_json(),
                "identity": self.users.identity().to_json(),
                "breakGlassAdmins": self.users.break_glass_admins(),
                "tokenMaxDays": self.tokens.max_days(),
                "tokenDefaultDays": auth::TOKEN_DEFAULT_DAYS.min(self.tokens.max_days()),
                "expiryWarnDays": auth::EXPIRY_WARN_DAYS,
            }),
            "USER_SET_BREAK_GLASS" => {
                let Some(on) = flag("breakGlass") else {
                    return json!({ "ok": false, "kind": "bad_request", "message": "say breakGlass: true or false" });
                };
                let out = done(self.users.set_break_glass(&name, on));
                if out["ok"] == json!(true) {
                    tracing::info!(target: "audit", user = %me, subject = %name, break_glass = on, "break-glass flag changed");
                }
                out
            }
            "USER_ADD" => {
                let role = match role_arg() {
                    Ok(r) => r,
                    Err(m) => return json!({ "ok": false, "kind": "bad_request", "message": m }),
                };
                let password = msg.get("password").and_then(|v| v.as_str()).unwrap_or("");
                let out = done(self.users.add(&name, password, role));
                if out["ok"] == json!(true) {
                    tracing::info!(target: "audit", user = %me, subject = %name, role = role.as_str(), "account created");
                }
                out
            }
            "USER_REMOVE" => {
                // Refusing to remove yourself is not paternalism: an admin who deletes
                // their own account mid-session leaves a live session with no account
                // behind it, and possibly nobody able to fix it.
                if name.eq_ignore_ascii_case(&me) {
                    return json!({ "ok": false, "kind": "bad_request", "message": "you cannot remove the account you are signed in as" });
                }
                let out = done(self.users.remove(&name));
                if out["ok"] == json!(true) {
                    // Their sessions go with the account, or they keep working until the
                    // idle timeout on an account that no longer exists.
                    self.sessions.end_all_for(&name);
                    tracing::info!(target: "audit", user = %me, subject = %name, "account removed");
                }
                out
            }
            "USER_SET_ROLE" => {
                // "none" (No access) is a target here too: a pin that refuses the person
                // everywhere until Reset. Only for an account another system signs in.
                let target = match msg.get("role").and_then(|v| v.as_str()).map(zbx_sso::RoleMap::parse_target) {
                    Some(Ok(t)) => t,
                    _ => return json!({ "ok": false, "kind": "bad_request", "message": "role must be admin, operator, user, guest or none (no access)" }),
                };
                match self.apply_role(&name, target, &me) {
                    Ok((pinned, no_access)) => {
                        let mut out = done(Ok(()));
                        // Said back so the page can tell the admin the change will stick.
                        out["pinned"] = json!(pinned);
                        out["noAccess"] = json!(no_access);
                        out
                    }
                    Err(refusal) => refusal,
                }
            }
            "USER_UNPIN_ROLE" => {
                let out = done(self.users.unpin_role(&name));
                if out["ok"] == json!(true) {
                    // Nothing changes until their next Zabbix sign-in, which is the point; the
                    // open sessions are refreshed from the account as it stands, exactly as a
                    // role change does, so a session never holds a role the account has not.
                    if let Some(a) = self.users.list().into_iter().find(|a| a.name.eq_ignore_ascii_case(&name)) {
                        self.sessions.refresh_for(&a.name, a.role, a.scope.clone());
                    }
                    tracing::info!(target: "audit", user = %me, subject = %name, "role follows zabbix again");
                }
                out
            }
            "USER_SET_LOCKED" | "USER_SET_BLOCKED" => {
                let Some(on) = flag(if t == "USER_SET_LOCKED" { "locked" } else { "blocked" }) else {
                    return json!({ "ok": false, "kind": "bad_request", "message": "say true or false" });
                };
                if on && name.eq_ignore_ascii_case(&me) {
                    return json!({ "ok": false, "kind": "bad_request", "message": "you cannot lock or block the account you are signed in as" });
                }
                let (r, what) = if t == "USER_SET_LOCKED" {
                    (self.users.set_locked(&name, on), if on { "account locked" } else { "account unlocked" })
                } else {
                    (self.users.set_disabled(&name, on), if on { "account blocked" } else { "account unblocked" })
                };
                let out = done(r);
                if out["ok"] == json!(true) {
                    tracing::info!(target: "audit", user = %me, subject = %name, "{what}");
                }
                out
            }
            "USER_LOGINS" => json!({
                "ok": true,
                "logins": self.users.logins(),
                "lockAfter": crate::auth::LOCK_AFTER,
                "lockMinutes": crate::auth::LOCK_SECS / 60,
            }),
            "USER_SET_PASSWORD" => {
                // Below admin, only one's own password, and only while it must be changed
                // (the role table lets anybody signed in send this for exactly that).
                if caller.is_some_and(|c| c.role != Role::Admin && (!c.must_change || !name.eq_ignore_ascii_case(&me))) {
                    return json!({ "ok": false, "kind": "forbidden",
                                   "message": "only an administrator sets passwords — you may set your own when it must be changed" });
                }
                // Otherwise the forced change could be satisfied by changing somebody
                // else's password and leaving the shipped one in place.
                if caller.is_some_and(|c| c.must_change) && !name.eq_ignore_ascii_case(&me) {
                    return json!({ "ok": false, "kind": "bad_request",
                                   "message": "set your own password first" });
                }
                // That was what a caller may ask for. Whether they may: one's OWN password only
                // by proving the current one, every time and whatever the role — a session can
                // be fenced after it began (an expired password, the public default fenced at
                // start), and a stolen one, an admin's included, must not be able to take the
                // account over. An admin resetting somebody else's account is not asked.
                if caller.is_some() && name.eq_ignore_ascii_case(&me) {
                    let current = msg.get("current").and_then(|v| v.as_str()).unwrap_or("");
                    if current.is_empty() || self.users.verify(&me, current).is_err() {
                        tracing::warn!(target: "audit", user = %me, "own password change refused: current password not proven");
                        return json!({ "ok": false, "kind": "bad_credentials",
                                       "message": "enter your current password to set a new one (after 5 wrong tries the account locks for 15 minutes)" });
                    }
                }
                let password = msg.get("password").and_then(|v| v.as_str()).unwrap_or("");
                let out = done(self.users.set_password(&name, password));
                if out["ok"] == json!(true) {
                    if name.eq_ignore_ascii_case(&me) {
                        // Their own: the session they changed it from stays (and is no longer
                        // fenced); every other session of theirs ends — whoever else holds one
                        // was let in by the old password, and a fenced one must not be
                        // un-fenced by a change it did not make.
                        let mine = msg.get("session").and_then(|v| v.as_str());
                        self.sessions.end_all_for_except(&name, mine);
                        if let Some(tok) = mine {
                            self.sessions.clear_must_change_of(tok);
                        }
                    } else {
                        // Somebody else's: every session of theirs ends.
                        self.sessions.end_all_for(&name);
                    }
                    tracing::info!(target: "audit", user = %me, subject = %name, "password changed");
                }
                out
            }
            _ => json!({ "ok": false, "kind": "bad_message", "message": format!("unknown account message {t}") }),
        }
    }

    fn tokens_msg(self: &Arc<Self>, t: &str, msg: &Value) -> Value {
        if !self.edition.uses_api_tokens() {
            return json!({
                "ok": false, "kind": "unsupported",
                "message": "API tokens need a build that serves HTTP. The desktop app talks to                             this core over local IPC and has no socket to offer one on — use the                             hosted deployment for Zabbix and scripts.",
            });
        }
        match t {
            "TOKEN_LIST" => json!({ "ok": true, "tokens": self.tokens.list().iter().map(|x| x.public()).collect::<Vec<_>>() }),
            "TOKEN_CREATE" => {
                let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("");
                let role = msg.get("role").and_then(|v| v.as_str()).and_then(Role::parse).unwrap_or(Role::Guest);
                if role >= Role::Operator {
                    return json!({
                        "ok": false, "kind": "bad_request",
                        "message": "an API token cannot be an administrator — a token that can delete                                     indices unattended is the thing this product exists to avoid",
                    });
                }
                // Never without an expiry: 90 days unless asked otherwise, at most TOKEN_MAX_DAYS.
                let ttl = match self.tokens.ttl_for(msg.get("expiresDays")) {
                    Ok(d) => d,
                    Err(e) => return json!({ "ok": false, "kind": "bad_request", "message": e.to_string() }),
                };
                match self.tokens.create(name, role, Some(ttl)) {
                    Ok(secret) => {
                        json!({
                            "ok": true, "secret": secret,
                            "note": "This is the only time the token is shown. Store it now.",
                            "tokens": self.tokens.list().iter().map(|x| x.public()).collect::<Vec<_>>(),
                        })
                    }
                    Err(e) => json!({ "ok": false, "kind": "bad_request", "message": e.to_string() }),
                }
            }
            "TOKEN_REVOKE" => {
                let id = msg.get("id").and_then(|v| v.as_str()).unwrap_or("");
                match self.tokens.revoke(id) {
                    Ok(()) => {
                        json!({ "ok": true, "tokens": self.tokens.list().iter().map(|x| x.public()).collect::<Vec<_>>() })
                    }
                    Err(e) => json!({ "ok": false, "kind": "bad_request", "message": e.to_string() }),
                }
            }
            _ => json!({ "ok": false, "kind": "bad_message", "message": format!("unknown token message {t}") }),
        }
    }

    /* ------------------------- uploaded keys and history ------------------------- */

    fn keys_msg(self: &Arc<Self>, t: &str, msg: &Value) -> Value {
        let name = msg.get("name").and_then(|v| v.as_str()).unwrap_or("");
        match t {
            "KEY_LIST" => json!({ "ok": true, "keys": self.keys.list() }),
            "KEY_UPLOAD" => {
                let text = msg.get("text").and_then(|v| v.as_str()).unwrap_or("");
                match self.keys.put(name, text) {
                    // The path is the point: it is what goes in the jump host's keyFile,
                    // and the operator has no other way to know where it landed.
                    Ok(info) => {
                        tracing::info!(target: "audit", key = %info.name, digest = %info.digest, "private key uploaded");
                        json!({ "ok": true, "key": info, "keys": self.keys.list() })
                    }
                    Err(e) => json!({ "ok": false, "kind": "bad_request", "message": e }),
                }
            }
            "KEY_DELETE" => match self.keys.delete(name) {
                Ok(()) => {
                    tracing::info!(target: "audit", key = %name, "private key removed");
                    json!({ "ok": true, "keys": self.keys.list() })
                }
                Err(e) => json!({ "ok": false, "kind": "bad_request", "message": e }),
            },
            _ => json!({ "ok": false, "kind": "bad_message", "message": format!("unknown key message {t}") }),
        }
    }

    fn history_msg(self: &Arc<Self>, t: &str, msg: &Value) -> Value {
        match t {
            // `current`: the record of the save that produced the live file (who, what changed),
            // when one was made — null for a file last written before this record existed, or by hand.
            "CONFIG_HISTORY" => json!({ "ok": true, "versions": self.history.list(), "current": self.history.currents().first() }),
            "CONFIG_RESTORE" => {
                let id = msg.get("id").and_then(|v| v.as_str()).unwrap_or("");
                match self.history.read(id) {
                    // Handed back rather than written. Restoring is loading a config, and
                    // the UI already knows how to parse one, ask about its credentials and
                    // save it — going around that would be a second way to load a config
                    // that could disagree with the first.
                    Ok(text) => json!({ "ok": true, "id": id, "text": text }),
                    Err(e) => json!({ "ok": false, "kind": "bad_request", "message": e }),
                }
            }
            _ => json!({ "ok": false, "kind": "bad_message", "message": format!("unknown history message {t}") }),
        }
    }

    /// The shell's handshake, and — once there is somebody to tell — the fleet's state.
    ///
    /// PING has to answer before anyone signs in, because the shell cannot know whether a
    /// sign-in is needed until it asks. That makes the first half of this payload the one
    /// thing a stranger who can reach the port is guaranteed to see, so it carries facts
    /// about the build and about whether authentication is on, and nothing that names
    /// anything.
    ///
    /// The second half names plenty: the clusters, where the config lives, how much
    /// traffic we are sending and which jump hosts are up. A configured hosted instance
    /// handed all of it to a bare curl for a while — the cluster list, the config path
    /// and the request rates, with no credential at all — because this was one flat
    /// object and PING was exempt from the gate. It is two halves now.
    ///
    /// The split is on `uses_accounts`, not on `caller.is_none()`: the portable build has
    /// no accounts and no caller ever, and must still see all of it.
    /// NOTIFY_PUT / NOTIFY_LIST / NOTIFY_CLEAR, always on the caller's own history.
    ///
    /// The user is never read from the message. Portable has no accounts and one person,
    /// who is "local"; every other edition has passed the gate with a caller by now, and a
    /// missing one is refused the way the gate would refuse it.
    fn notify_msg(&self, t: &str, msg: &Value, caller: Option<&Caller>) -> Value {
        let user = match caller {
            Some(c) => c.name.clone(),
            None if !self.edition.uses_accounts() => "local".to_string(),
            None => return json!({ "ok": false, "kind": "unauthenticated", "message": "sign in to continue" }),
        };
        let num = |k: &str| msg.get(k).and_then(|v| v.as_u64().or_else(|| v.as_f64().filter(|f| *f >= 0.0).map(|f| f as u64)));
        match t {
            "NOTIFY_PUT" => match self.notify.put(&user, msg) {
                Ok(id) => json!({ "ok": true, "id": id }),
                Err(why) => json!({ "ok": false, "kind": "bad_message", "message": why }),
            },
            "NOTIFY_LIST" => {
                let limit = num("limit").map(|n| n as usize).unwrap_or(crate::notify::LIST_DEFAULT);
                // The same scope the fleet messages use: a Zabbix group change that takes a
                // cluster away takes its notices with it.
                let visible = self.visible_ids(caller);
                let (items, more) = self.notify.list(&user, num("since"), num("before"), limit, visible.as_ref());
                json!({
                    "ok": true,
                    "items": items.iter().map(|r| r.public()).collect::<Vec<_>>(),
                    "more": more,
                    "days": self.notify.days(),
                })
            }
            "NOTIFY_CLEAR" => json!({ "ok": true, "removed": self.notify.clear(&user) }),
            _ => json!({ "ok": false, "kind": "bad_message", "message": format!("unknown notification message {t}") }),
        }
    }

    /// PREFS_GET / PREFS_SET: "Your settings", always the caller's own (user_prefs.rs).
    ///
    /// The user is never read from the message, as for `notify_msg`: portable has one person,
    /// "local"; every other edition has a caller by now, and a missing one is refused the
    /// way the gate would refuse it. A display link never reaches here (not in PLAY_READS).
    fn prefs_msg(&self, t: &str, msg: &Value, caller: Option<&Caller>) -> Value {
        let user = match caller {
            // An API token is not a person: it has no browser to lay out, and its name is a
            // prefix of the secret, which must not be written to a file. A display link neither.
            Some(c) if c.play.is_some() || c.name.starts_with("token:") => {
                return json!({ "ok": false, "kind": "forbidden",
                               "message": "settings belong to a signed-in person; an API token or display link has none" });
            }
            Some(c) => c.name.clone(),
            None if !self.edition.uses_accounts() => "local".to_string(),
            None => return json!({ "ok": false, "kind": "unauthenticated", "message": "sign in to continue" }),
        };
        let answer = |p: Option<crate::user_prefs::Prefs>| {
            let p = p.unwrap_or_default();
            json!({ "ok": true, "user": user, "prefs": p.public(), "updatedAt": p.updated_at, "choices": crate::user_prefs::choices() })
        };
        match t {
            "PREFS_GET" => answer(self.user_prefs.get(&user)),
            "PREFS_SET" => match self.user_prefs.set(&user, msg.get("prefs").unwrap_or(&Value::Null)) {
                Ok(p) => answer(Some(p)),
                Err(why) => json!({ "ok": false, "kind": "bad_message", "message": why }),
            },
            _ => json!({ "ok": false, "kind": "bad_message", "message": format!("unknown settings message {t}") }),
        }
    }

    /// Write out the notification history now rather than after its debounce.
    pub fn flush_notifications(&self) {
        self.notify.flush();
    }

    async fn ping(self: &Arc<Self>, caller: Option<&Caller>) -> Value {
        // The server's zone, the schedules' and the local days' (volume::schedule::server_zone).
        let (tz, tz_offset) = crate::volume::schedule::server_zone();
        let mut out = json!({
            "ok": true,
            "version": crate::VERSION,
            "tz": tz,
            "tzOffsetMinutes": tz_offset,
            "desktop": true,
            "netErrors": true,
            "vault": cfg!(feature = "vault"),
            "edition": self.edition,
            "authRequired": self.edition.uses_accounts(),
            "needsBootstrap": self.needs_bootstrap(),
            "apiTokens": self.edition.uses_api_tokens(),
            // The UI reads fleet state from the core's cache when this is true, and asks
            // each cluster itself when it is not (an older core, or a snapshot).
            "fleetCache": self.fleet_enabled(),
            // The bell keeps its history here as well as in the browser when this is true.
            "notifyStore": true,
            "notifyDays": self.notify.days(),
            // "Your settings" are kept with the account here (PREFS_GET / PREFS_SET); a UI that
            // sees no flag (an older core) keeps them in the browser.
            "userPrefs": true,
            // SNAPSHOT_RUNNING answers from the fleet cache's `snapshot_status` dataset.
            "snapshotRunning": true,
            // Config → Zabbix can set up the connection (admins; ZABBIX_LINK_GET).
            "zabbixLink": self.edition == Edition::Hosted,
            // Play (docs/PLAY.md): display links exist on this server (hosted, not switched off
            // by UI_PLAY_ENABLED), and acknowledgements are the team's (ACK_*), not the browser's.
            "playLinks": self.edition == Edition::Hosted && crate::play::settings::links_enabled(crate::settings::get()),
            "sharedAcks": self.edition == Edition::Hosted,
            // Data › Backend (docs/HISTORY.md "Backend routing"): DATA_ROUTING_GET / SET / STATUS.
            "dataRouting": { "supported": self.edition == Edition::Hosted },
            // System › Backup & restore (docs/HANDBOOK.md "Backup and restore"): BACKUP_* exist;
            // `scheduled` says kept backups and the daily schedule exist on this server.
            "backup": { "supported": true, "scheduled": self.edition.schedules() },
        });
        if self.edition.uses_accounts() && caller.is_none() {
            return out;
        }

        let visible = self.visible_ids(caller);
        let (primed, read_only, ids) = {
            let all = self.all_specs();
            let ids = all.iter().map(|s| s.id.clone()).filter(|k| visible.as_ref().is_none_or(|v| v.contains(k))).collect::<Vec<_>>();
            (!all.is_empty(), self.primed.read().read_only, ids)
        };
        let tunnels = self.tunnels_for(caller).await;
        // Where files live on the server is an administrator's business. Portable has no
        // caller and is its own administrator.
        let admin = caller.is_none_or(|c| c.role >= Role::Admin);
        let m = out.as_object_mut().expect("the ping payload is a json object");
        m.insert("primed".into(), json!(primed));
        m.insert("readOnly".into(), json!(read_only));
        m.insert("writesUnlocked".into(), json!(self.writes_unlocked()));
        m.insert("requests".into(), self.requests_for(caller));
        m.insert("clusters".into(), json!(ids));
        m.insert("dataDir".into(), if admin { json!(self.data_dir) } else { Value::Null });
        m.insert("configHint".into(), if admin { json!(self.config_hint) } else { Value::Null });
        m.insert("uptimeSec".into(), json!(self.started.elapsed().as_secs()));
        m.insert("defaultConfigPath".into(), if admin { json!(self.server_config_path()) } else { Value::Null });
        m.insert("tunnels".into(), json!(tunnels));
        m.insert("zabbixSso".into(), json!(self.zbx.configured()));
        // What config.txt manages. The UI applies it last and shows it read-only; not secret,
        // so every signed-in caller gets it.
        let managed = crate::settings::get();
        m.insert("managedDefaults".into(), managed.ping_defaults());
        m.insert("managedZabbixOptions".into(), managed.ping_zabbix_options());
        // ElasticPro's own health, for the dot on the Request Centre's nav entry (docs/HEALTH.md):
        // the level the minute task last worked out. An administrator's, like the tab.
        if admin {
            m.insert("health".into(), json!(self.health.level().ping()));
            // Which check turned it (health::reason): the dot's tooltip names it.
            m.insert("healthReason".into(), json!(self.health.reason()));
        }
        out
    }

    /// Jump hosts, less those that carry none of this caller's clusters.
    async fn tunnels_for(&self, caller: Option<&Caller>) -> Vec<Value> {
        let all = self.tunnel_status().await;
        let Some(ids) = self.visible_ids(caller) else { return all };
        let vias: std::collections::HashSet<String> =
            self.all_specs().into_iter().filter(|s| ids.contains(&s.id)).filter_map(|s| s.via).collect();
        all.into_iter().filter(|t| t["id"].as_str().is_some_and(|id| vias.contains(id))).collect()
    }

    fn requests_for(&self, caller: Option<&Caller>) -> Value {
        let mut all = self.request_stats();
        if let (Some(ids), Some(m)) = (self.visible_ids(caller), all.as_object_mut()) {
            m.retain(|k, _| ids.contains(k));
        }
        all
    }

    /// The Request Centre's answer: what is in flight and what finished recently, for the
    /// clusters this caller may see. `cluster` narrows to one; `limit` caps the finished list
    /// (newest first; default 200).
    fn request_log_for(&self, caller: Option<&Caller>, msg: &Value) -> Value {
        let ids = self.visible_ids(caller);
        let only = msg.get("cluster").and_then(|c| c.as_str()).filter(|c| !c.is_empty()).map(String::from);
        let limit = msg.get("limit").and_then(|l| l.as_u64()).unwrap_or(200).min(REQUEST_LOG_KEEP as u64) as usize;
        let sees = |r: &RequestRecord| ids.as_ref().is_none_or(|s| s.contains(&r.cluster)) && only.as_ref().is_none_or(|c| c == &r.cluster);
        // Copied out and the lock let go before anything else is locked or serialised: every
        // request going to a cluster takes this lock, and nothing may be held while it waits.
        let (mut inflight, recent): (Vec<RequestRecord>, Vec<RequestRecord>) = {
            let log = self.requests.lock();
            (log.inflight.values().filter(|r| sees(r)).cloned().collect(),
             log.recent.iter().rev().filter(|r| sees(r)).take(limit).cloned().collect())
        };
        inflight.sort_by_key(|r| r.started_at);
        // Role core: the report worker's finished requests too, labelled `process: "worker"`,
        // merged by when they started (docs/WORKER.md).
        let worker = self.worker_requests(limit, |c| ids.as_ref().is_none_or(|s| s.contains(c)) && only.as_ref().is_none_or(|o| o == c));
        let recent: Vec<Value> = if worker.is_empty() {
            recent.iter().map(|r| serde_json::to_value(r).unwrap_or(Value::Null)).collect()
        } else {
            let mut all: Vec<Value> = recent.iter().map(|r| serde_json::to_value(r).unwrap_or(Value::Null)).chain(worker).collect();
            all.sort_by_key(|r| std::cmp::Reverse(r.get("startedAt").and_then(Value::as_u64).unwrap_or(0)));
            all.truncate(limit);
            all
        };
        let now = crate::fleet::now_ms();
        // How requests are being handled without anybody deciding: the poller's holds, the
        // clusters slowed for answering slowly, and whether a busy gate holds the poller.
        let (throttled, slowed, busy_since) = {
            let st = self.fleet.state.lock();
            let mine = |c: &String| ids.as_ref().is_none_or(|v: &std::collections::HashSet<String>| v.contains(c));
            let throttled: serde_json::Map<String, Value> = st.throttle.iter().filter(|(c, t)| t.until > now && mine(c))
                .map(|(c, t)| (c.clone(), serde_json::to_value(t).unwrap_or(Value::Null))).collect();
            let slowed: serde_json::Map<String, Value> = st.slowed.iter().filter(|(c, _)| mine(c))
                .map(|(c, s)| (c.clone(), serde_json::to_value(s).unwrap_or(Value::Null))).collect();
            (throttled, slowed, st.busy_since)
        };
        let cfg = self.req_cfg.read().clone();
        let (entries, bytes) = self.read_cache.usage();
        let mut gate = self.gate.report(ids.as_ref());
        if let Some(m) = gate.as_object_mut() {
            m.insert("limits".into(), json!(cfg.limits));
            m.insert("readCache".into(), json!({ "seconds": cfg.read_cache_secs, "maxBytes": cfg.read_cache_bytes, "entries": entries, "bytes": bytes }));
            m.insert("maxResponseBytes".into(), json!(cfg.max_response_bytes));
            m.insert("maxFleetResponseBytes".into(), json!(cfg.max_fleet_response_bytes));
            m.insert("bodyBudget".into(), json!({ "limitBytes": self.body_budget.total_bytes(), "inUseBytes": self.body_budget.in_use_bytes() }));
            m.insert("flights".into(), json!(self.flights.len()));
            m.insert("taskReaper".into(), json!({ "mode": cfg.task_reaper.as_str(), "maxSeconds": cfg.task_max_secs, "last": *self.task_reaper_last.lock() }));
            // Whether these figures reach Zabbix (ZABBIX_METRICS_HOST). The last error can
            // name the Zabbix address, so it is for an admin who sees every cluster.
            let mut push = serde_json::to_value(&*self.zbx_push.lock()).unwrap_or(Value::Null);
            if ids.is_some() {
                if let Some(p) = push.as_object_mut() {
                    p.remove("lastError");
                }
            }
            m.insert("zabbixPush".into(), push);
        }
        json!({
            "ok": true, "inflight": inflight, "recent": recent, "keep": REQUEST_LOG_KEEP, "throttled": throttled,
            "slowed": slowed, "busySince": busy_since,
            "gate": gate,
            // What the duplicate-request gap saved, per dataset, over the last hour.
            "asks": self.fleet_asks_json(),
            // The Tasks panel reads its listing and how to recognise ours from here, so the
            // two are defined once (tasks.rs).
            "tasks": { "path": crate::tasks::TASKS_PATH, "prefix": crate::tasks::OPAQUE_PREFIX,
                       "instance": self.instance, "previousInstance": self.previous_instance },
        })
    }

    /// Trust decisions, less the hosts that belong to clusters this caller cannot see.
    fn pins_for(&self, caller: Option<&Caller>) -> Value {
        let mut all = self.pins.list();
        let visible = self.visible_ids(caller);
        if let Some(m) = all.as_object_mut() {
            m.insert("acceptAll".into(), json!(self.pins.accept_all()));
            m.insert("accepted".into(), json!(self.accepted_for(visible.as_ref())));
        }
        let Some(ids) = visible else { return all };
        let (hosts, vias): (std::collections::HashSet<String>, std::collections::HashSet<String>) = {
            let all = self.all_specs();
            let mine: Vec<&ClusterSpec> = all.iter().filter(|s| ids.contains(&s.id)).collect();
            (mine.iter().filter_map(|s| host_port(&s.url)).flat_map(|(h, hp)| [h, hp]).collect(),
             mine.iter().filter_map(|s| s.via.clone()).collect())
        };
        if let Some(m) = all.as_object_mut() {
            m.remove("path");
            if let Some(Value::Object(certs)) = m.get_mut("certs") {
                certs.retain(|k, _| hosts.contains(k));
            }
            if let Some(Value::Object(keys)) = m.get_mut("hostkeys") {
                keys.retain(|k, _| vias.contains(k));
            }
        }
        all
    }

    /// What the accept-all switch let through, each with the clusters it serves. A caller
    /// limited to some clusters sees only those; what serves none of them (the Zabbix API's
    /// certificate, a jump host they do not route through) is for unscoped callers only.
    fn accepted_for(&self, visible: Option<&std::collections::HashSet<String>>) -> Vec<Value> {
        let specs = self.all_specs();
        self.pins.accepted().into_iter().filter_map(|a| {
            let serves: Vec<Value> = specs.iter()
                .filter(|s| visible.is_none_or(|v| v.contains(&s.id)))
                .filter(|s| if a.kind == "host_key" { s.via.as_deref() == Some(a.target.as_str()) }
                            else { crate::http::host_key(&s.url) == a.target })
                .map(|s| json!({ "id": s.id, "name": s.name.clone().unwrap_or_else(|| s.id.clone()) }))
                .collect();
            if serves.is_empty() && visible.is_some() {
                return None;
            }
            Some(json!({ "kind": a.kind, "target": a.target, "fingerprint": a.fingerprint, "subject": a.subject,
                         "reason": a.reason, "firstSeen": a.first_seen, "clusters": serves }))
        }).collect()
    }

    /// The cluster list for somebody who may not read the config file: credentials
    /// removed, and only the clusters they may see.
    ///
    /// Read from the file the hosted core was started with — never from a path the caller
    /// names, which would make this a way to read any file the core can.
    /// The server's own config file, parsed — YAML or JSON, decided by content. The error is
    /// a ready refusal. Read from the path the core was started with and no other.
    /// Where a new config is created: the server's own file (ELASTICPRO_CONFIG) when it has
    /// one, so the file an admin builds is the file everybody else is served; the data
    /// directory only when there is no such file. Creating it in the data directory while
    /// ELASTICPRO_CONFIG named another place was an admin with thirty clusters and every
    /// operator with none — CONFIG_VIEW read the one, the admin had written the other.
    pub(crate) fn server_config_path(&self) -> Option<std::path::PathBuf> {
        self.config_hint.clone().map(std::path::PathBuf::from).or_else(|| self.data_dir.as_ref().map(|d| d.join("config_cluster.json")))
    }

    /// The config written by older versions to the data directory while ELASTICPRO_CONFIG
    /// named another file. Read when that file is missing or lists no cluster, so an
    /// install made before the fix keeps serving its non-admins without anyone moving it.
    fn stray_config_path(&self) -> Option<std::path::PathBuf> {
        let stray = self.data_dir.as_ref()?.join("config_cluster.json");
        (self.config_hint.as_deref().map(std::path::Path::new) != Some(stray.as_path()) && stray.is_file()).then_some(stray)
    }

    pub(crate) async fn read_config_file(&self) -> Result<Value, Value> {
        self.locate_config().await.map(|c| c.raw)
    }

    /// Whether this core was started with a config file of its own (ELASTICPRO_CONFIG or
    /// `--config`), readable or not.
    pub(crate) fn has_config_file(&self) -> bool {
        self.config_hint.is_some()
    }

    /// The server's config file as it was found: where, its text and what it parses to.
    /// The named file (ELASTICPRO_CONFIG), unless it lists no cluster and the stray one
    /// from an older install does — then that one, so a save from here goes back where the
    /// clusters were read from.
    pub(crate) async fn locate_config(&self) -> Result<LocatedConfig, Value> {
        let Some(hint) = self.config_hint.clone() else {
            return Err(json!({ "ok": false, "kind": "no_config",
                               "message": "this server was started without a config file (ELASTICPRO_CONFIG)" }));
        };
        match self.read_config_at(std::path::Path::new(&hint)).await {
            Ok(c) if config_has_clusters(&c.raw) => Ok(c),
            first => match self.stray_config_path() {
                Some(stray) => match self.read_config_at(&stray).await {
                    Ok(c) if config_has_clusters(&c.raw) => Ok(c),
                    _ => first,
                },
                None => first,
            },
        }
    }

    async fn read_config_at(&self, path: &std::path::Path) -> Result<LocatedConfig, Value> {
        let text = match tokio::fs::read_to_string(path).await {
            Ok(t) => t,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
                return Err(json!({ "ok": false, "kind": "not_found",
                                   "message": "no clusters are configured yet — an admin has to add one first" }))
            }
            Err(e) => return Err(json!({ "ok": false, "kind": "io_error", "message": format!("cannot read the config: {e}") })),
        };
        let raw = parse_config_text(&text).map_err(|e| json!({ "ok": false, "kind": "parse_error", "message": format!("the config does not parse: {e}") }))?;
        let yaml = !text.trim_start_matches('\u{feff}').trim_start().starts_with('{');
        Ok(LocatedConfig { path: path.to_path_buf(), yaml, raw })
    }

    /// Write a changed config back where it was read from, keeping the version before it
    /// and the record of who (`by`) saved this one and what it changed.
    pub(crate) async fn store_config(&self, found: &LocatedConfig, by: &str) -> Result<bool, Value> {
        let text = serialize_config(&found.raw, found.yaml);
        let pending = self.history.keep_before(&found.path, &text, by);
        write_text_atomic(&found.path, &text).await
            .map_err(|message| json!({ "ok": false, "kind": "io_error", "message": message }))?;
        // Recorded only now: a save that failed must not be in the history as a save.
        self.history.record(&pending);
        Ok(pending.kept)
    }

    /// Who a config save is recorded as: the caller's account, or — when no person asked —
    /// `local` on the edition without accounts (one person, like `notify`) and `system`
    /// where accounts exist but the core wrote on its own.
    pub(crate) fn saver_name(&self, caller: Option<&Caller>) -> String {
        match caller {
            Some(c) => c.name.clone(),
            None if !self.edition.uses_accounts() => "local".into(),
            None => "system".into(),
        }
    }

    /// `CLUSTER_SAVE`: one cluster added, changed or switched off by an operator (or an
    /// admin using the same door). The rule is `cluster_save::apply`; this is the file
    /// around it, and then the fleet: the saved cluster is polled from now on, with the
    /// credential the core already holds for it, the shared one, or none until an admin
    /// signs in once — the reply says which.
    async fn cluster_save(self: &Arc<Self>, msg: &Value, caller: Option<&Caller>) -> Value {
        let Some(incoming) = msg.get("cluster") else {
            return json!({ "ok": false, "kind": "bad_message", "message": "CLUSTER_SAVE needs a cluster" });
        };
        let replace = msg.get("replace").and_then(|v| v.as_str());
        let mut found = match self.locate_config().await {
            Ok(c) => c,
            Err(refusal) => return refusal,
        };
        let sees = |c: &Value| caller.is_none_or(|who| who.sees(&raw_groups(c)));
        let who = caller.map(|c| c.name.as_str()).unwrap_or("-");
        let kept_own = |id: &str| self.edition == Edition::Hosted
            && self.cluster_secrets.status(&crate::cluster_secrets::config_key(id)).is_some();
        let admin = caller.is_none_or(|c| c.role >= Role::Admin);
        let saved = match crate::cluster_save::apply(&mut found.raw, incoming, replace, &sees, &kept_own, admin) {
            Ok(s) => s,
            Err(r) => {
                tracing::warn!(target: "audit", user = %who, kind = r.kind, reason = %r.message, "cluster save refused");
                return r.to_json();
            }
        };
        let kept = match self.store_config(&found, &self.saver_name(caller)).await {
            Ok(k) => k,
            Err(refusal) => return refusal,
        };
        let credential = self.adopt_saved_cluster(&saved, &found.raw).await;
        tracing::info!(target: "audit", user = %who, cluster = %saved.name, was = saved.was.as_deref(), action = saved.action,
                       credential, "cluster saved");
        json!({ "ok": true, "action": saved.action, "name": saved.name, "was": saved.was, "keptVersion": kept, "credential": credential })
    }

    /// `AUTOMATIONS_SAVE`: the config's `automations:` list, replaced by an operator's. The
    /// rules are read by the browser (core/user-rules.js); the core only keeps them.
    async fn automations_save(self: &Arc<Self>, msg: &Value, caller: Option<&Caller>) -> Value {
        let Some(list) = msg.get("automations") else {
            return json!({ "ok": false, "kind": "bad_message", "message": "AUTOMATIONS_SAVE needs an automations list" });
        };
        let mut found = match self.locate_config().await {
            Ok(c) => c,
            Err(refusal) => return refusal,
        };
        let who = caller.map(|c| c.name.as_str()).unwrap_or("-");
        let count = match crate::cluster_save::apply_automations(&mut found.raw, list) {
            Ok(n) => n,
            Err(r) => {
                tracing::warn!(target: "audit", user = %who, kind = r.kind, reason = %r.message, "automations save refused");
                return r.to_json();
            }
        };
        let kept = match self.store_config(&found, &self.saver_name(caller)).await {
            Ok(k) => k,
            Err(refusal) => return refusal,
        };
        tracing::info!(target: "audit", user = %who, count, "automations saved");
        json!({ "ok": true, "count": count, "keptVersion": kept })
    }

    /// `ZABBIX_CLUSTER_SAVE {hostId, set?: {field: value}, reset?: [field]}` (operator, hosted):
    /// an edit made in ElasticPro to a cluster that comes from Zabbix, kept as an overlay
    /// (`zbx_overlay`) and laid over the host at once and at every sync. Zabbix is never written
    /// to. The address is refused (`url_from_zabbix`), a credential too (`CREDENTIAL_SET`, an
    /// admin's, keeps a Zabbix cluster's own as it keeps a config cluster's). The same door and the
    /// same rules as `CLUSTER_SAVE`: an operator, on a cluster they see, may change everything else
    /// except the route and certificate setting of a cluster that signs in with a credential of
    /// its own — that credential is bound to where the cluster is now. Answers the cluster's row.
    async fn zabbix_cluster_save(self: &Arc<Self>, msg: &Value, caller: Option<&Caller>) -> Value {
        if self.edition != Edition::Hosted {
            return json!({ "ok": false, "kind": "not_available", "message": "clusters come from Zabbix only in the hosted build" });
        }
        let who = caller.map(|c| c.name.as_str()).unwrap_or("-");
        let Some(host_id) = msg.get("hostId").and_then(Value::as_str).map(str::trim).filter(|h| !h.is_empty()) else {
            return json!({ "ok": false, "kind": "bad_message", "message": "say which Zabbix host (hostId)" });
        };
        let (row, others, own_cred) = {
            let z = self.zbx_sync.read();
            let row = z.view.iter().find(|v| v["zabbixHostId"].as_str() == Some(host_id)).cloned();
            let others: Vec<String> = z.view.iter().filter(|v| v["zabbixHostId"].as_str() != Some(host_id))
                .filter_map(|v| v["name"].as_str().map(String::from)).collect();
            (row, others, z.own_cred.clone())
        };
        let Some(row) = row else {
            return json!({ "ok": false, "kind": "not_found", "message": format!("the last Zabbix sync found no cluster host with id {host_id:?}") });
        };
        let id = row["_id"].as_str().unwrap_or("").to_string();
        let groups: Vec<String> = row["zabbixGroups"].as_array().into_iter().flatten().filter_map(|g| g.as_str().map(String::from)).collect();
        if !caller.is_none_or(|c| c.sees_cluster(&id, &groups)) {
            return json!({ "ok": false, "kind": "forbidden", "message": "that is not a cluster you can see" });
        }
        let refused = |r: crate::cluster_save::Refusal| {
            tracing::warn!(target: "audit", user = %who, cluster = %id, kind = r.kind, reason = %r.message, "zabbix cluster edit refused");
            r.to_json()
        };
        let (set, reset) = match crate::zbx_overlay::parse_change(msg.get("set"), msg.get("reset")) {
            Ok(x) => x,
            Err(r) => return refused(r),
        };
        let refusal = |kind: &'static str, message: String| crate::cluster_save::Refusal { kind, message };
        if let Some(j) = set.get("via").and_then(Value::as_str).filter(|j| !j.is_empty()) {
            if !self.tunnels.read().await.contains_key(j) {
                return refused(refusal("unknown_jump", format!("via: {j:?} is not one of ElasticPro's jump hosts")));
            }
        }
        if let Some(n) = set.get("name").and_then(Value::as_str) {
            let taken = others.iter().any(|o| o.eq_ignore_ascii_case(n))
                || self.primed.read().clusters.values().any(|c| c.name.as_deref().is_some_and(|x| x.eq_ignore_ascii_case(n)));
            if taken {
                return refused(refusal("name_taken", format!("another cluster is already called {n:?}")));
            }
        }
        // Below admin: never certificates off, and never the route of a cluster whose credential is
        // its own — from Zabbix (Vault, a password macro, one handed over) or kept in ElasticPro,
        // even one kept for another destination. Not known from the last build: its own.
        let admin = caller.is_none_or(|c| c.role >= Role::Admin);
        let own = own_cred.get(&id).copied().unwrap_or(true)
            || self.cluster_secrets.status(&crate::cluster_secrets::config_key(&id)).is_some();
        if !admin {
            if let Some(r) = crate::zbx_overlay::below_admin_refusal(&set, &reset, own) {
                return refused(r);
            }
        }
        let by = self.saver_name(caller);
        let set_keys: Vec<String> = set.keys().cloned().collect();
        let host = row["zabbixHost"].as_str().unwrap_or("").to_string();
        let kept = match self.zbx_overlay.change(host_id, (&host, &id), set, &reset, &by, auth::now()) {
            Ok(k) => k,
            Err(e) => return json!({ "ok": false, "kind": "io_error", "message": e }),
        };
        tracing::info!(target: "audit", user = %who, cluster = %id, host = %host, set = ?set_keys, reset = ?reset, "zabbix cluster edited in ElasticPro");
        self.zabbix_rebuild().await;
        let mut after = self.zabbix_clusters(caller)["clusters"].as_array().into_iter().flatten()
            .find(|v| v["zabbixHostId"].as_str() == Some(host_id)).cloned().unwrap_or(Value::Null);
        if after.is_null() {
            after = row;
        }
        json!({ "ok": true, "clusterId": id, "hostId": host_id,
                "overridden": kept.map(|k| k.fields.keys().cloned().collect::<Vec<_>>()).unwrap_or_default(),
                "cluster": after })
    }

    /// The overlay of a Zabbix cluster's settings as the config file would spell them on a
    /// cluster's entry (`liveRetention`, `snapshotRetention`, `backupCapacity`, …): its row from
    /// the last build. `None` for a cluster that is not a Zabbix one.
    pub(crate) fn zabbix_entry(&self, id: &str) -> Option<Value> {
        self.zbx_sync.read().view.iter().find(|v| v["_id"].as_str() == Some(id)).cloned()
    }

    /// Make a saved cluster the fleet's business now, without waiting for an admin's PRIME.
    ///
    /// The spec is built from the entry the way the UI's `normalize()` builds one, and the
    /// credential follows PRIME's own rules: the header the core already holds for this
    /// cluster stays while its destination — address, route, certificate setting — is the
    /// same ("kept"); a cluster with no credential of its own in the file signs in with
    /// the shared one, exactly as it would after an admin's PRIME ("shared"); a cluster
    /// whose own credential is in the file and whose held header cannot follow has none
    /// until an admin signs in — the core cannot build a header from a file it must not
    /// read for this caller ("admin"). Nothing here derives a header.
    async fn adopt_saved_cluster(self: &Arc<Self>, saved: &crate::cluster_save::Saved, raw: &Value) -> &'static str {
        let entry = &saved.entry;
        let get = |k: &str| entry.get(k).and_then(|v| v.as_str()).map(str::trim).filter(|s| !s.is_empty()).map(String::from);
        let id = crate::cluster_save::cluster_id(&saved.name);
        // Only an edit takes over a polled entry, and only the one it was. An add whose id
        // is already polled (a Zabbix host's, say) does not displace it: apply() refused
        // every config name that would collide, so this is the fleet's entry, not ours.
        let old_id = saved.was.as_deref().map(crate::cluster_save::cluster_id);
        let url = get("url").unwrap_or_default().trim_end_matches('/').to_string();
        let via = {
            let r = crate::cluster_save::route_of(entry);
            if r.is_empty() { None } else { Some(r) }
        };
        let tls = get("tls");
        let own_cred = saved.entry.as_object().is_some_and(|m| {
            let mut probe = Value::Object(m.clone());
            redact_config(&mut probe);
            probe != *entry
        });
        let pattern = get("logIndexPattern").or_else(|| get("log_index_pattern"))
            .or_else(|| raw.get("defaults").and_then(|d| d.get("logIndexPattern")).and_then(|v| v.as_str()).map(String::from));
        let defaults = raw.get("defaults");
        let time_field = get("timeField").or_else(|| defaults.and_then(|d| d.get("timeField")).and_then(|v| v.as_str()).map(String::from));
        let delay_fields = entry.get("delayFields").or_else(|| defaults.and_then(|d| d.get("delayFields")))
            .and_then(|v| serde_json::from_value::<crate::auth::DelayFields>(v.clone()).ok());
        let log_time_zone = get("logTimeZone").or_else(|| get("log_time_zone"));
        let collection = crate::collection::Collection::from_value(entry.get("collection"));
        let changed_address;
        let credential;
        {
            let mut p = self.primed.write();
            if old_id.is_none() && (p.clusters.contains_key(&id) || self.zbx_sync.read().specs.contains_key(&id)) {
                tracing::warn!(target: "audit", cluster = %saved.name, id = %id, "cluster saved, but the fleet already polls that id; left as it was");
                return "none";
            }
            let old = old_id.as_deref().and_then(|i| p.clusters.remove(i));
            let same_address = old.as_ref().is_some_and(|o| {
                o.url.trim_end_matches('/').eq_ignore_ascii_case(&url) && o.via == via
                    && o.tls.as_deref().map(|t| t.trim().to_ascii_lowercase()) == tls.as_deref().map(|t| t.trim().to_ascii_lowercase())
            });
            changed_address = old.is_some() && !same_address;
            // Hosted: a credential of the cluster's own moves with a rename; the address cannot
            // have changed for one (cluster_save::apply locks it), so it is still the right one.
            if let Some(old_id) = old_id.as_deref().filter(|o| *o != id) {
                self.move_kept_credential(old_id, &id);
            }
            let dest = destination_of(&url, via.as_deref(), tls.as_deref());
            let own_kept = self.edition == Edition::Hosted
                && self.cluster_secrets.header_at(&crate::cluster_secrets::config_key(&id), &dest).is_some();
            let auth_header = match (&old, same_address) {
                _ if own_kept => { credential = "kept"; self.kept_header(&id, &dest) }
                (Some(o), true) if o.auth_header.as_deref().is_some_and(|a| !a.is_empty()) => { credential = "kept"; o.auth_header.clone() }
                _ if !own_cred => match self.kept_header(&id, &dest).or_else(|| p.shared_auth.clone()) {
                    Some(h) => { credential = "shared"; Some(h) }
                    None => { credential = "none"; None }
                },
                _ => { credential = "admin"; None }
            };
            p.clusters.insert(id.clone(), ClusterSpec {
                id: id.clone(),
                name: Some(saved.name.clone()),
                url,
                auth_header,
                via,
                tls,
                zabbix_groups: raw_groups(entry),
                log_index_pattern: pattern,
                time_field,
                delay_fields,
                log_time_zone,
                collection,
            });
        }
        self.read_cache.clear();
        if changed_address {
            self.forget_connections();
        }
        self.persist_current_prime().await;
        credential
    }

    /// Write the cluster setup the core holds now to primed.json, as PRIME does — so a
    /// cluster saved by an operator is still there after a restart. Jump hosts are taken
    /// from the live tunnels, without their session secrets, as PRIME takes them from its
    /// message.
    async fn persist_current_prime(self: &Arc<Self>) {
        let (read_only, mut clusters, shared) = {
            let p = self.primed.read();
            (p.read_only, p.clusters.values().cloned().collect::<Vec<ClusterSpec>>(), p.shared_auth.clone().unwrap_or_default())
        };
        clusters.sort_by(|a, b| a.id.cmp(&b.id));
        let jumps: Vec<Value> = self.tunnels.read().await.values().map(|r| {
            let s = &r.tunnel.spec;
            json!({ "id": s.id, "host": s.host, "port": s.port, "user": s.user, "keyFile": s.key_file })
        }).collect();
        self.persist_prime(&json!({ "readOnly": read_only, "clusters": clusters, "jumpHosts": jumps, "sharedAuthHeader": shared }), true);
    }

    /// `ZABBIX_ROLEMAP_GET` / `ZABBIX_ROLEMAP_SET` / `ZABBIX_ROLEMAP_PREVIEW`: which Zabbix user
    /// group (or, for people in none, which Zabbix role) signs in as which ElasticPro role.
    /// Kept in the server's config file (`zabbix.roleMap`), read at every sign-in, so a change
    /// applies to the next one; pinned accounts keep their pin. docs/ROLES.md is the contract.
    ///
    /// A map that would leave nobody able to sign in as an administrator is refused
    /// (`last_admin`): local admins, pinned Zabbix admins and Zabbix accounts the new map makes
    /// admin — from their groups as Zabbix lists them now when it can be asked, else as their
    /// last sign-in said — are counted; zero refuses. The preview says the same count without
    /// writing anything.
    async fn rolemap_msg(self: &Arc<Self>, t: &str, msg: &Value, caller: Option<&Caller>) -> Value {
        let found = self.locate_config().await;
        let current = match &found {
            Ok(c) => ZbxOptions::from_config(&c.raw).role_map,
            Err(_) => zbx_sso::RoleMap::default(),
        };
        if t == "ZABBIX_ROLEMAP_GET" {
            let zabbix_roles = self.zabbix_roles().await;
            let zabbix_groups = self.zabbix_groups().await;
            return json!({ "ok": true, "roleMap": current.to_json(), "defaults": zbx_sso::RoleMap::default().to_json(),
                           "file": found.is_ok(), "groupMapSaved": current.group_map_saved(),
                           "zabbixRoles": zabbix_roles.as_ref().ok(), "zabbixError": zabbix_roles.err(),
                           "zabbixGroups": zabbix_groups.as_ref().ok(), "zabbixGroupsError": zabbix_groups.err() });
        }
        let map = match msg.get("roleMap").map(|v| zbx_sso::RoleMap::from_message(v, &current)) {
            Some(Ok(m)) => m,
            Some(Err(e)) => return json!({ "ok": false, "kind": "bad_message", "message": e }),
            None => return json!({ "ok": false, "kind": "bad_message", "message": format!("{t} needs a roleMap") }),
        };
        let people = self.zabbix_people().await;
        let admins_after = map.admins_able(&people.accounts);
        if t == "ZABBIX_ROLEMAP_PREVIEW" {
            let changes = people.changes(&map);
            return json!({ "ok": true, "roleMap": map.to_json(), "changes": changes, "adminsAfter": admins_after,
                           "lockout": admins_after == 0, "groupsFrom": people.from, "zabbixError": people.error });
        }
        if admins_after == 0 {
            tracing::warn!(target: "audit", user = %caller.map(|c| c.name.as_str()).unwrap_or("-"), "zabbix role map refused: it would leave no administrator able to sign in");
            return json!({ "ok": false, "kind": "last_admin", "adminsAfter": 0,
                           "message": "this map would leave nobody able to sign in as an administrator — keep a group that makes an \
                                       administrator (one somebody who has signed in is in), set a person's role to admin by hand, or \
                                       keep a local administrator account. A Zabbix administrator who last signed in before this \
                                       version is not counted until they sign in again." });
        }
        let mut found = match found {
            Ok(c) => c,
            Err(refusal) => return refusal,
        };
        if !found.raw.is_object() {
            return json!({ "ok": false, "kind": "parse_error", "message": "the config file is not a mapping" });
        }
        if !found.raw.get("zabbix").is_some_and(Value::is_object) {
            found.raw["zabbix"] = json!({});
        }
        found.raw["zabbix"]["roleMap"] = map.to_json();
        if let Some(z) = found.raw["zabbix"].as_object_mut() {
            z.remove("role_map");
        }
        let kept = match self.store_config(&found, &self.saver_name(caller)).await {
            Ok(k) => k,
            Err(refusal) => return refusal,
        };
        tracing::info!(target: "audit", user = %caller.map(|c| c.name.as_str()).unwrap_or("-"), map = %map.to_json(), admins_after, "zabbix role map changed");
        json!({ "ok": true, "roleMap": map.to_json(), "keptVersion": kept, "adminsAfter": admins_after, "groupMapSaved": map.group_map_saved() })
    }

    /// The roles Zabbix has, for the Accounts page to offer by name. Best effort: no
    /// Zabbix, or one that does not answer, is a reason, not a failure of the page.
    async fn zabbix_roles(&self) -> Result<Vec<Value>, String> {
        let zapi = self.zbx_api();
        if !zapi.configured() {
            return Err("the Zabbix API is not paired (Config → Zabbix), so the role names cannot be listed; type them".into());
        }
        zapi.roles().await
    }

    /// The user groups Zabbix has, for the role map's "+ Add group". Best effort, like the roles.
    async fn zabbix_groups(&self) -> Result<Vec<Value>, String> {
        let zapi = self.zbx_api();
        if !zapi.configured() {
            return Err("the Zabbix API is not paired (Config → Zabbix), so the user groups cannot be listed; type them".into());
        }
        zapi.user_groups().await
    }

    /// Every account, with each Zabbix account's groups, role and type as Zabbix lists them now
    /// (`user.get`) laid over what its last sign-in recorded — or only the latter when Zabbix
    /// cannot be asked (not paired, down, or the paired token lacks `user.get`: modules before
    /// 2.1.20). One fact source for the Zabbix users table, the preview and the last-admin rule,
    /// so all three answer about the same people.
    async fn zabbix_people(&self) -> ZbxPeople {
        let mut accounts = self.users.list();
        let zapi = self.zbx_api();
        let live = if zapi.configured() {
            zapi.users().await
        } else {
            Err("the Zabbix API is not paired (Config → Zabbix): groups are as each person's last sign-in said".to_string())
        };
        match live {
            Ok(users) => {
                let now = auth::now();
                for a in accounts.iter_mut().filter(|a| a.source.as_deref() == Some(zbx_sso::SOURCE)) {
                    let Some(short) = a.name.strip_suffix(zbx_sso::SUFFIX) else { continue };
                    if let Some(u) = users.iter().find(|u| u.username.eq_ignore_ascii_case(short)) {
                        let old = a.zabbix.take().unwrap_or_default();
                        a.zabbix = Some(auth::ZabbixFacts {
                            user_type: if u.user_type > 0 { u.user_type } else { old.user_type },
                            role: u.role.clone().or(old.role),
                            groups: u.groups.clone(),
                            at: now,
                        });
                    }
                }
                ZbxPeople { accounts, from: "zabbix", error: None }
            }
            Err(e) => ZbxPeople { accounts, from: "lastSignIn", error: Some(e) },
        }
    }

    /// `ZABBIX_USERS`: each person who signed in from Zabbix — their user groups (with the role
    /// the map gives each), the role the groups give them (and which group gave it), the role
    /// set by hand, the role in force, last sign-in. Admin only; nothing is written.
    async fn zabbix_users_msg(self: &Arc<Self>) -> Value {
        let map = self.zbx_options_now().role_map;
        let people = self.zabbix_people().await;
        let mut users: Vec<Value> = people.accounts.iter().filter(|a| a.source.as_deref() == Some(zbx_sso::SOURCE)).map(|a| {
            let facts = a.zabbix.as_ref();
            let from_groups = facts.map(|z| map.resolve_claim(z.role.as_deref(), z.user_type, &z.groups));
            let groups: Vec<Value> = facts.map(|z| z.groups.iter().map(|g| json!({
                "id": g.id, "name": g.name, "role": map.role_of_group(g).map(Role::as_str),
            })).collect()).unwrap_or_default();
            let by_hand = a.role_pinned.then(|| a.role_in_force());
            json!({
                "account": a.name,
                "username": a.name.strip_suffix(zbx_sso::SUFFIX).unwrap_or(&a.name),
                "known": facts.is_some(),
                "groups": groups,
                "zabbixUserType": facts.map(|z| z.user_type),
                "zabbixRole": facts.and_then(|z| z.role.clone()),
                "fromGroups": from_groups.as_ref().map(zbx_sso::Resolution::to_json),
                "byHand": by_hand,
                "pinned": a.role_pinned,
                "noAccess": a.no_access,
                "inForce": a.role_in_force(),
                "disabled": a.disabled,
                "locked": a.is_locked(auth::now()),
                "lastSignIn": a.last_login,
                "factsAt": facts.map(|z| z.at),
                "syncChange": a.last_sync_change.as_ref().map(auth::SyncChange::to_json),
                "unverifiable": a.zabbix_unverified(),
                "absentSyncs": a.absent_syncs,
                "gone": a.gone,
            })
        }).collect();
        users.sort_by(|a, b| a["username"].as_str().cmp(&b["username"].as_str()));
        let by_hand = users.iter().filter(|u| u["pinned"] == json!(true)).count();
        json!({ "ok": true, "users": users, "total": users.len(), "byHand": by_hand, "groupMapSaved": map.group_map_saved(),
                "groupsFrom": people.from, "zabbixError": people.error })
    }

    /// The `zabbix:` options as the server's config file (`server_config_path`) says them
    /// now — the sign-in scope and the role map. Read at each Zabbix sign-in rather than
    /// taken from the last sync, so a change applies to the next sign-in, sync or not.
    /// Defaults when there is no file or it does not parse.
    fn zbx_options_now(&self) -> ZbxOptions {
        let read = |p: &std::path::Path| std::fs::read_to_string(p).ok().and_then(|t| parse_config_text(&t).ok());
        let primary = self.server_config_path().as_deref().and_then(read);
        let raw = match primary {
            Some(v) if config_has_clusters(&v) => Some(v),
            other => self.stray_config_path().as_deref().and_then(read).filter(config_has_clusters).or(other),
        };
        // No file is still a config: config.txt may manage the option on its own.
        ZbxOptions::from_config(&raw.unwrap_or(Value::Null))
    }

    /// Reads `defaults.tls` from the server's own config file and sets the accept-all
    /// switch from it — never from a request, so only whoever can edit that file (an admin,
    /// on the Config page) turns certificate checking off. Fails closed: a file that is
    /// missing, unreadable or does not parse turns checking back on. No configured file at
    /// all leaves it to PRIME (desktop).
    pub(crate) async fn refresh_trust_switch(&self) {
        if self.config_hint.is_none() {
            return;
        }
        // config.txt's UI_TLS wins over the file's `defaults.tls`.
        let on = match crate::settings::get().text("UI_TLS") {
            Some(tls) => tls == "insecure",
            None => self.read_config_file().await.map(|raw| accepts_all_certificates(&raw)).unwrap_or(false),
        };
        if self.pins.set_accept_all(on) {
            self.forget_connections();
            tracing::warn!(target: "audit", on, "defaults.tls: insecure is {} — certificates and jump-host keys {}",
                           if on { "on" } else { "off" }, if on { "are accepted without checking" } else { "are checked again" });
        }
    }

    /// The `zabbix:` options, as the file says now. Defaults when there is no file.
    async fn zbx_options(&self) -> ZbxOptions {
        self.read_config_file().await.map(|raw| ZbxOptions::from_config(&raw)).unwrap_or_else(|_| ZbxOptions::from_config(&Value::Null))
    }

    async fn config_view(&self, caller: Option<&Caller>) -> Value {
        let mut raw = match self.read_config_file().await {
            Ok(v) => v,
            Err(refusal) => return refusal,
        };
        let scoped = caller.is_some_and(Caller::limited);
        let key = if raw.get("clusters").is_some() { "clusters" } else { "hosts" };
        let mut used_vias = std::collections::HashSet::new();
        if let Some(Value::Array(list)) = raw.get_mut(key) {
            // The ids the fleet knows these entries by, for a display link that names clusters.
            let ids = crate::cluster_save::config_ids(list);
            let kept: Vec<Value> = std::mem::take(list)
                .into_iter()
                .enumerate()
                .filter(|(i, c)| caller.is_none_or(|who| who.sees_cluster(ids.get(*i).map(String::as_str).unwrap_or(""), &raw_groups(c))))
                .map(|(i, mut c)| {
                    // The position in the full list, so a name that collides with another
                    // cluster's gets the same id here as in the admin's view.
                    if let Some(m) = c.as_object_mut() {
                        m.insert("_index".into(), json!(i));
                        for k in ["via", "jump", "jumpHost", "jump_host"] {
                            if let Some(v) = m.get(k).and_then(|v| v.as_str()) {
                                used_vias.insert(v.to_string());
                            }
                        }
                    }
                    c
                })
                .collect();
            *list = kept;
        }
        if scoped {
            // Jump hosts carrying nobody's clusters but other people's are other people's.
            for k in ["jump_hosts", "jumpHosts", "jumps"] {
                match raw.get_mut(k) {
                    Some(Value::Object(m)) => m.retain(|id, _| used_vias.contains(id)),
                    Some(Value::Array(a)) => a.retain(|j| {
                        j.get("id").or_else(|| j.get("name")).and_then(|v| v.as_str()).is_some_and(|id| used_vias.contains(id))
                    }),
                    _ => {}
                }
            }
        }
        redact_config(&mut raw);
        let count = raw.get(key).and_then(|v| v.as_array()).map(|a| a.len()).unwrap_or(0);
        json!({ "ok": true, "text": serde_json::to_string_pretty(&raw).unwrap_or_default(),
                "scoped": scoped, "clusters": count })
    }

    /// A one-time code from a Zabbix sign-in, traded for a session.
    fn sso_exchange(&self, msg: &Value) -> Value {
        let code = msg.get("code").and_then(|v| v.as_str()).unwrap_or("");
        let refused = json!({ "ok": false, "kind": "bad_credentials",
                              "message": "that sign-in link has expired or was already used — open ElasticPro from Zabbix again" });
        let Some(name) = self.zbx.redeem(code) else { return refused };
        // Blocked or set to No access between the code and its use: no session.
        let Some(acct) = self.users.list().into_iter().find(|a| a.name == name && !a.disabled && !a.no_access) else { return refused };
        // The frame keeps this token in page memory, so a reload orphans it: marked, so
        // housekeeping can tell it from a session somebody will come back to.
        let token = self.sessions.begin_frame(&acct);
        tracing::info!(target: "audit", user = %acct.name, role = acct.role.as_str(), "login via zabbix");
        let who = Caller { name: acct.name.clone(), role: acct.role, must_change: false, scope: acct.scope.clone(), play: None };
        json!({ "ok": true, "session": token, "caller": who.public() })
    }

    /// `POST /sso/zabbix`: verify a signed request from the Zabbix module and mint a code.
    ///
    /// Returns an HTTP status alongside the body. The route is for a server, not a
    /// person, so the reasons are specific: somebody configuring the module needs to know
    /// whether it was the secret or the clock.
    pub fn zabbix_sso_init(&self, body: &[u8], signature: &str) -> (u16, Value) {
        self.zabbix_sso_init_from(body, signature, None)
    }

    /// `zabbix_sso_init`, told where the request came from: `allowedSources`, when set,
    /// is applied before anything else, and each source has a request budget.
    pub fn zabbix_sso_init_from(&self, body: &[u8], signature: &str, source: Option<std::net::IpAddr>) -> (u16, Value) {
        let (status, mut out) = self.zabbix_sso_mint(body, signature, source);
        crate::errors::stamp(&mut out);
        (status, out)
    }

    fn zabbix_sso_mint(&self, body: &[u8], signature: &str, source: Option<std::net::IpAddr>) -> (u16, Value) {
        if self.edition != Edition::Hosted {
            return (404, json!({ "ok": false, "message": "not available in this build" }));
        }
        if !self.zbx_link.source_ok(source) {
            let s = source.map(|s| s.to_string()).unwrap_or_else(|| "unknown".into());
            tracing::warn!(target: "audit", source = %s, "zabbix sign-in refused: source not in allowedSources");
            return (403, json!({ "ok": false, "kind": "forbidden", "message": "this source may not sign in through Zabbix" }));
        }
        // The Zabbix frontend named in allowedSources is the administrator's own: not counted.
        if !self.zbx_link.trusted_source(source) && !self.zbx_link.rate_ok("sso", source, crate::zbx_link::SSO_PER_MIN) {
            tracing::warn!(target: "audit", source = source.map(tracing::field::display), "zabbix sign-in refused: rate limited");
            return (429, json!({ "ok": false, "kind": "rate_limited", "message": "too many sign-in requests — wait a minute" }));
        }
        let claim = match self.zbx.verify(body, signature, auth::now()) {
            Ok(c) => c,
            Err(e) => {
                let (status, kind) = match &e {
                    zbx_sso::SsoError::NotConfigured => (503, "not_configured"),
                    zbx_sso::SsoError::BadSignature => (401, "bad_signature"),
                    zbx_sso::SsoError::Stale => (401, "stale"),
                    zbx_sso::SsoError::Replayed => (401, "replayed"),
                    zbx_sso::SsoError::BadBody(_) => (400, "bad_request"),
                    zbx_sso::SsoError::NoRole(_) => (403, "no_role"),
                };
                tracing::warn!(target: "audit", reason = %e, "zabbix sign-in refused");
                return (status, json!({ "ok": false, "kind": kind, "message": e.to_string() }));
            }
        };
        let opts = self.zbx_options_now();
        let groups = claim.group_refs();
        let res = opts.role_map.resolve_claim(claim.zabbix_role.as_deref(), claim.zabbix_user_type, &groups);
        let name = zbx_sso::account_name(&claim.username);
        let facts = auth::ZabbixFacts { user_type: claim.zabbix_user_type, role: claim.zabbix_role.clone(), groups: groups.clone(), at: auth::now() };
        // A role an admin pinned here wins over the map — including a map that would refuse
        // this person; a No access pin is refused by the store below, whatever the map says.
        let pinned = self.users.list().into_iter()
            .find(|a| a.name.eq_ignore_ascii_case(&name) && a.source.as_deref() == Some(zbx_sso::SOURCE) && a.role_pinned && !a.no_access)
            .map(|a| a.role);
        let role = match (res.role, pinned) {
            (_, Some(p)) => p,
            (Some(r), None) => r,
            (None, None) => {
                // What Zabbix said is still worth keeping for the Zabbix users table — on an
                // account that exists; a refused stranger makes no account.
                self.users.note_facts(&name, zbx_sso::SOURCE, facts);
                let e = zbx_sso::SsoError::NoRole(zbx_sso::RoleMap::describe_refusal(claim.zabbix_role.as_deref(), claim.zabbix_user_type, &groups, &res));
                self.users.record_login(&name, "zabbix", Err(&auth::AuthError::NoAccess));
                tracing::warn!(target: "audit", user = %claim.username, reason = %e, source = res.source.as_str(), "zabbix sign-in refused");
                return (403, json!({ "ok": false, "kind": "no_role", "message": e.to_string() }));
            }
        };
        let scope = zbx_sso::scope_for(role, &claim.groups, opts.scope_users_by_group);
        let result = self.users.upsert_external_with(&name, zbx_sso::SOURCE, role, scope.clone(), Some(facts));
        self.users.record_login(&name, "zabbix", result.as_ref().map(|_| ()));
        match result {
            Ok(acct) => {
                // A session already open under this name keeps the role it started with
                // unless it is told; Zabbix having just said otherwise is the telling.
                self.sessions.refresh_for(&acct.name, acct.role, acct.scope.clone());
                let code = self.zbx.issue_code(&acct.name);
                tracing::info!(target: "audit", user = %acct.name, role = acct.role.as_str(), pinned = acct.role_pinned,
                               source = res.source.as_str(), via = match &res.source { zbx_sso::Source::Group(g) => Some(g.as_str()), _ => None },
                               zabbix_role = claim.zabbix_role.as_deref(), zabbix_user_type = claim.zabbix_user_type,
                               groups = ?groups.iter().map(|g| g.name.as_str()).collect::<Vec<_>>(), "zabbix sign-in code issued");
                (200, json!({ "ok": true, "sso_code": code, "account": acct.name, "role": acct.role.as_str(),
                              "scoped": acct.scope.is_some(), "pinned": acct.role_pinned, "source": res.source.as_str() }))
            }
            Err(e @ auth::AuthError::NoAccess) => {
                tracing::warn!(target: "audit", user = %name, reason = e.kind(), "zabbix sign-in refused");
                (403, json!({ "ok": false, "kind": e.kind(), "message": format!("{name}: {e}") }))
            }
            Err(auth::AuthError::Exists(n)) => {
                tracing::warn!(target: "audit", user = %n, "zabbix sign-in refused: a local account has that name");
                (409, json!({ "ok": false, "kind": "name_taken",
                              "message": format!("a local ElasticPro account is already called {n}; it will not be taken over by a Zabbix sign-in") }))
            }
            Err(e @ (auth::AuthError::Blocked | auth::AuthError::Locked)) => {
                tracing::warn!(target: "audit", user = %name, reason = e.kind(), "zabbix sign-in refused");
                (403, json!({ "ok": false, "kind": e.kind(),
                              "message": format!("{name} is {} in ElasticPro — an ElasticPro administrator can change that on the Accounts page",
                                                 if matches!(e, auth::AuthError::Locked) { "locked" } else { "blocked" }) }))
            }
            Err(e) => (500, json!({ "ok": false, "kind": "io_error", "message": e.to_string() })),
        }
    }

    /// `GET /sso/zabbix/role`: what ElasticPro role a Zabbix user has here, for the clients
    /// module's "who may edit Cluster Management". Read-only: no account is made or
    /// refreshed and no session or code is issued.
    ///
    /// `claim` is the signed JSON `{zabbix_user, zabbix_user_type, ts, nonce}` (exact bytes),
    /// checked like the sign-in: `allowedSources`, a per-source budget, the signature, the
    /// clock and the nonce. The answer names the namespaced account's role, whether an admin
    /// pinned it, and its source; `role: null` when ElasticPro has never seen this person
    /// (the module then uses the Zabbix mapping). A verified question gets a signed answer —
    /// `RoleReply::signature`, over the question's ts and nonce — so the module can refuse an
    /// answer that did not come from here.
    pub fn zabbix_sso_role_from(&self, claim: &[u8], signature: &str, source: Option<std::net::IpAddr>) -> RoleReply {
        let (status, mut out, asked) = self.zabbix_sso_role_answer(claim, signature, source);
        crate::errors::stamp(&mut out);
        let body = serde_json::to_vec(&out).unwrap_or_default();
        let signature = asked.and_then(|(ts, nonce)| self.zbx.sign_reply(ts, &nonce, &body));
        RoleReply { status, body, signature }
    }

    /// `POST /sso/zabbix/cluster-secret`: the Zabbix module hands over an Elasticsearch password an
    /// admin typed in Cluster Management — a cluster's own (`cluster` = the cluster host's
    /// technical name) or the default (`cluster: "*"`). Checked like the role lookup —
    /// `allowedSources`, a per-source budget, the signature, the clock and the nonce — then kept
    /// encrypted (`cluster_secrets`) and answered signed over the request's ts and nonce. The
    /// password is in no log, no answer and no error.
    pub fn zabbix_cluster_secret_from(&self, body: &[u8], signature: &str, source: Option<std::net::IpAddr>) -> RoleReply {
        let (status, mut out, asked) = self.zabbix_cluster_secret_answer(body, signature, source);
        crate::errors::stamp(&mut out);
        let body = serde_json::to_vec(&out).unwrap_or_default();
        let signature = asked.and_then(|(ts, nonce)| self.zbx.sign_reply(ts, &nonce, &body));
        RoleReply { status, body, signature }
    }

    fn zabbix_cluster_secret_answer(&self, body: &[u8], signature: &str, source: Option<std::net::IpAddr>) -> (u16, Value, Option<(u64, String)>) {
        if self.edition != Edition::Hosted {
            return (404, json!({ "ok": false, "message": "not available in this build" }), None);
        }
        if !self.zbx_link.source_ok(source) {
            return (403, json!({ "ok": false, "kind": "forbidden", "message": "this source may not hand over passwords" }), None);
        }
        if !self.zbx_link.trusted_source(source) && !self.zbx_link.rate_ok("sso_secret", source, crate::zbx_link::SSO_PER_MIN) {
            return (429, json!({ "ok": false, "kind": "rate_limited", "message": "too many requests — wait a minute" }), None);
        }
        let q = match self.zbx.verify_secret_push(body, signature, auth::now()) {
            Ok(q) => q,
            Err(e) => {
                let (status, kind) = match &e {
                    zbx_sso::SsoError::NotConfigured => (503, "not_configured"),
                    zbx_sso::SsoError::BadSignature => (401, "bad_signature"),
                    zbx_sso::SsoError::Stale => (401, "stale"),
                    zbx_sso::SsoError::Replayed => (401, "replayed"),
                    zbx_sso::SsoError::BadBody(_) => (400, "bad_request"),
                    zbx_sso::SsoError::NoRole(_) => (403, "no_role"),
                };
                tracing::debug!(reason = %e, "cluster password hand-over refused");
                return (status, json!({ "ok": false, "kind": kind, "message": e.to_string() }), None);
            }
        };
        let now = auth::now();
        if let Err(why) = self.cluster_secrets.set(&q.cluster, &q.user, &q.password, &q.set_by, now) {
            tracing::warn!(target: "audit", cluster = %q.cluster, error = %why, "cluster password not kept");
            return (500, json!({ "ok": false, "kind": "io_error", "message": format!("the password could not be kept: {why}"),
                                 "ts": q.ts, "nonce": q.nonce }), Some((q.ts, q.nonce)));
        }
        tracing::info!(target: "audit", cluster = %q.cluster, by = %q.set_by, "cluster password handed over from Zabbix and kept encrypted");
        (200, json!({ "ok": true, "cluster": q.cluster, "set_at": now, "ts": q.ts, "nonce": q.nonce }), Some((q.ts, q.nonce)))
    }

    /// The credential the core holds for a Zabbix cluster: its own when its password macro is on
    /// the host, else the default (`cluster_secrets::ClusterSecrets::for_cluster`).
    pub(crate) fn held_secret(&self, host: &str, password_on_host: bool) -> Option<crate::cluster_secrets::Held> {
        self.cluster_secrets.for_cluster(host, password_on_host)
    }

    /* ------------------------ credentials kept on the server ------------------------ */

    /// Hosted: the `Authorization` header the core uses for a config cluster — the credential
    /// kept for it, else the default every cluster shares (`"*"`, the same default Zabbix
    /// hands over). The one definition: PRIME, a saved cluster and CREDENTIAL_SET all use it.
    ///
    /// The cluster's own is used only at the destination it was kept for: one left behind by a
    /// removed cluster does not follow the name to an address somebody else chose.
    fn kept_header(&self, id: &str, destination: &str) -> Option<String> {
        if self.edition != Edition::Hosted {
            return None;
        }
        self.cluster_secrets.header_at(&crate::cluster_secrets::config_key(id), destination)
            .or_else(|| self.cluster_secrets.header_for(crate::cluster_secrets::DEFAULT))
    }

    /// Keep one header under `key`: a `Basic` one as its username and password (so the status
    /// can name the user), anything else whole.
    fn keep_header(&self, key: &str, header: &str, bound: &str, by: &str) -> Result<(), String> {
        let h = header.trim();
        if let Some(b64) = h.strip_prefix("Basic ") {
            use base64::Engine as _;
            if let Some((user, pass)) = base64::engine::general_purpose::STANDARD.decode(b64.trim()).ok()
                .and_then(|b| String::from_utf8(b).ok())
                .and_then(|t| t.split_once(':').map(|(u, p)| (u.to_string(), p.to_string())))
            {
                return self.cluster_secrets.set_bound(key, &user, &pass, bound, by, crate::auth::now());
            }
        }
        self.cluster_secrets.set_header_bound(key, h, bound, by, crate::auth::now())
    }

    /// Hosted: credentials an admin's browser still carries — from a config file (plain, or
    /// unlocked with the master password), or typed this session — kept encrypted the first time
    /// the core sees them, so no page load, nobody's, and no restart needs them typed again.
    ///
    /// Only where nothing is kept yet: a credential set on the server is newer than one left in
    /// a file. A cluster's header equal to the shared one is the shared one, not its own, so it
    /// becomes the default rather than a copy per cluster that a new default would not reach.
    /// Returns how many were kept.
    fn keep_offered_credentials(&self, msg: &Value, by: &str) -> usize {
        if self.edition != Edition::Hosted {
            return 0;
        }
        let Ok(p) = serde_json::from_value::<PrimeMsg>(msg.clone()) else { return 0 };
        use crate::cluster_secrets::{config_key, DEFAULT};
        let mut kept = 0;
        let shared = p.shared_auth_header.as_deref().map(str::trim).filter(|h| !h.is_empty());
        // The one-time move (0.3.42) of a shared credential the browser carries from the config
        // file. Never once an admin forgot the default on purpose: only CREDENTIAL_SET or
        // CREDENTIAL_PROMOTE makes one then, not a page that still has the old one.
        if let Some(h) = shared {
            if self.cluster_secrets.status(DEFAULT).is_none() && self.cluster_secrets.default_cleared().is_none() {
                match self.keep_header(DEFAULT, h, "", by) {
                    Ok(()) => kept += 1,
                    Err(why) => tracing::warn!(error = %why, "the shared credential could not be kept on the server"),
                }
            }
        }
        let default = self.cluster_secrets.header_for(DEFAULT);
        // A Zabbix cluster's own credential is typed in its Edit dialog (CREDENTIAL_SET), never
        // taken from what a browser primes under its id: that would make it the Zabbix cluster's.
        let zabbix_ids: std::collections::HashSet<String> = self.zbx_sync.read().dests.keys().cloned().collect();
        for c in &p.clusters {
            if zabbix_ids.contains(&c.id) {
                continue;
            }
            let Some(h) = c.auth_header.as_deref().map(str::trim).filter(|h| !h.is_empty()) else { continue };
            if Some(h) == shared || default.as_deref() == Some(h) {
                continue;
            }
            let key = config_key(&c.id);
            if self.cluster_secrets.status(&key).is_some() {
                continue;
            }
            match self.keep_header(&key, h, &spec_destination(c), by) {
                Ok(()) => kept += 1,
                Err(why) => tracing::warn!(cluster = %c.id, error = %why, "a cluster credential could not be kept on the server"),
            }
        }
        if kept > 0 {
            tracing::info!(target: "audit", user = %by, kept, "credentials kept encrypted on the server");
        }
        kept
    }

    /// Move a kept credential from one cluster id to another (a rename).
    fn move_kept_credential(&self, from: &str, to: &str) {
        use crate::cluster_secrets::config_key;
        let (src, dst) = (config_key(from), config_key(to));
        if self.cluster_secrets.status(&dst).is_some() {
            return;
        }
        if let Ok(true) = self.cluster_secrets.rename(&src, &dst) {
            tracing::info!(target: "audit", from, to, "kept credential moved with the cluster's new name");
        }
    }

    /// Ids that disappear from the setup while a new id arrives at the same address (a cluster
    /// renamed in the config file): the credential kept under the old id moves to the new one.
    fn move_kept_credentials(&self, before: &HashMap<String, ClusterSpec>, incoming: &[ClusterSpec]) {
        let now_ids: std::collections::HashSet<&str> = incoming.iter().map(|c| c.id.as_str()).collect();
        let addr = |u: &str| u.trim_end_matches('/').to_ascii_lowercase();
        for gone in before.values().filter(|o| !now_ids.contains(o.id.as_str())) {
            let same: Vec<&ClusterSpec> = incoming.iter()
                .filter(|c| !before.contains_key(&c.id) && addr(&c.url) == addr(&gone.url) && c.via == gone.via).collect();
            if let [only] = same.as_slice() {
                self.move_kept_credential(&gone.id, &only.id);
            }
        }
    }

    /// Re-apply the kept credentials to everything polled now, after one was set or cleared.
    async fn apply_kept_credentials(self: &Arc<Self>) {
        {
            let mut p = self.primed.write();
            let ids: Vec<String> = p.clusters.keys().cloned().collect();
            for id in ids {
                let header = p.clusters.get(&id).and_then(|c| self.kept_header(&id, &spec_destination(c)));
                if let Some(c) = p.clusters.get_mut(&id) {
                    if c.auth_header.as_deref() != Some("") {
                        c.auth_header = header;
                    }
                }
            }
            p.shared_auth = self.cluster_secrets.header_for(crate::cluster_secrets::DEFAULT);
        }
        self.read_cache.clear();
        self.forget_connections();
        self.persist_current_prime().await;
    }

    /// One rule for a role set by hand — `USER_SET_ROLE` and a backup's restore of the roles
    /// set by hand (`backup`): `None` is No access (the store takes it for an account another
    /// system signs in and refuses the rest), nobody takes away their own administrator role,
    /// and the person's open sessions follow at once — refreshed to the new role, or ended for
    /// No access. Audited under `by`. `Ok((pinned, noAccess))`; `Err` is the refusal as the
    /// message API answers it.
    pub(crate) fn apply_role(&self, name: &str, target: Option<Role>, by: &str) -> Result<(bool, bool), Value> {
        if name.eq_ignore_ascii_case(by) && target != Some(Role::Admin) {
            return Err(json!({ "ok": false, "kind": "bad_request", "message": "you cannot take away your own administrator role" }));
        }
        let refused = |e: crate::auth::AuthError| json!({ "ok": false, "kind": e.kind(), "message": e.to_string() });
        match target {
            None => {
                self.users.set_no_access(name).map_err(refused)?;
                // Refused from now on, so their open sessions go too: a tab that is open stays
                // open, and every request from it is refused (the gate).
                self.sessions.end_all_for(name);
                tracing::info!(target: "audit", user = %by, subject = %name, role = "none", pinned = true, "role changed: no access");
                Ok((true, true))
            }
            Some(role) => {
                self.users.set_role(name, role).map_err(refused)?;
                // Their open sessions take the new role now, without signing them out.
                let acct = self.users.list().into_iter().find(|a| a.name.eq_ignore_ascii_case(name));
                let pinned = acct.as_ref().is_some_and(|a| a.role_pinned);
                self.sessions.refresh_for(name, role, acct.and_then(|a| a.scope));
                tracing::info!(target: "audit", user = %by, subject = %name, role = role.as_str(), pinned, "role changed");
                Ok((pinned, false))
            }
        }
    }

    /// `CREDENTIAL_STATUS` / `CREDENTIAL_SET` / `CREDENTIAL_CLEAR` / `CREDENTIAL_PROMOTE`
    /// (admin, hosted): the credentials the server keeps for its config clusters, and the
    /// default every cluster without one of its own uses. Set once; never read back — the
    /// status says who set what and when, and for which username.
    async fn credential_msg(self: &Arc<Self>, t: &str, msg: &Value, caller: Option<&Caller>) -> Value {
        use crate::cluster_secrets::{CONFIG_PREFIX, DEFAULT};
        if self.edition != Edition::Hosted {
            return json!({ "ok": false, "kind": "not_available",
                           "message": "credentials are kept on the server only in the hosted build; this one keeps them in the config file" });
        }
        let who = caller.map(|c| c.name.as_str()).unwrap_or("-");
        // Config clusters where they are polled, and Zabbix clusters — polled or not, one whose
        // Zabbix password cannot be read above all — where they would be (`zabbix_build`).
        let mut dests: HashMap<String, String> = self.primed.read().clusters.iter().map(|(id, c)| (id.clone(), spec_destination(c))).collect();
        let zbx_dests = self.zbx_sync.read().dests.clone();
        dests.extend(zbx_dests.clone());
        let zabbix_one = |c: &str| zbx_dests.contains_key(c);
        let line = |l: &crate::cluster_secrets::Listed, id: &str| json!({
            "id": id, "user": l.user, "kind": if l.user.is_some() { "basic" } else { "header" },
            "setBy": l.set_by, "setAt": l.set_at,
            // Kept for an address the cluster no longer has: not used until it is typed again.
            "moved": !l.bound.is_empty() && dests.get(id).is_some_and(|d| *d != l.bound),
        });
        if t == "CREDENTIAL_STATUS" {
            let list = self.cluster_secrets.list();
            let default = list.iter().find(|l| l.name == DEFAULT).map(|l| line(l, DEFAULT));
            let clusters: Vec<Value> = list.iter()
                .filter_map(|l| l.name.strip_prefix(CONFIG_PREFIX).map(|id| line(l, id))).collect();
            // With no default, what could become one without anybody typing it again: every
            // entry this key opens — a config cluster's own, or one Zabbix handed over.
            let promotable: Vec<Value> = if default.is_some() { vec![] } else {
                self.cluster_secrets.promotable().iter().map(promotable_line).collect()
            };
            return json!({ "ok": true, "default": default, "clusters": clusters, "promotable": promotable,
                           "problem": self.cluster_secrets.problem() });
        }
        if t == "CREDENTIAL_PROMOTE" {
            return self.promote_credential(msg, who).await;
        }
        let Some(cluster) = msg.get("cluster").and_then(|v| v.as_str()).map(str::trim).filter(|c| !c.is_empty()) else {
            return json!({ "ok": false, "kind": "bad_message", "message": "say which cluster (its id), or \"*\" for the default" });
        };
        let key = if cluster == DEFAULT { DEFAULT.to_string() } else { crate::cluster_secrets::config_key(cluster) };
        if t == "CREDENTIAL_CLEAR" {
            let removed = if cluster == DEFAULT {
                self.cluster_secrets.forget_default(who, crate::auth::now())
            } else {
                self.cluster_secrets.remove(&key)
            };
            return match removed {
                Ok(had) => {
                    tracing::info!(target: "audit", user = %who, cluster, had, "kept credential cleared");
                    self.apply_kept_credentials().await;
                    if zabbix_one(cluster) {
                        self.zabbix_rebuild().await;
                    }
                    if cluster == DEFAULT {
                        self.sync_soon();
                    }
                    json!({ "ok": true, "cluster": cluster, "cleared": had })
                }
                Err(why) => json!({ "ok": false, "kind": "io_error", "message": format!("could not clear it: {why}") }),
            };
        }
        // A cluster's own is bound to where it is polled now; the default to nowhere in particular.
        let bound = if cluster == DEFAULT {
            String::new()
        } else {
            match dests.get(cluster) {
                Some(d) => d.clone(),
                None => return json!({ "ok": false, "kind": "not_found",
                                       "message": format!("no cluster the server polls has the id {cluster:?} — save the cluster first") }),
            }
        };
        if msg.get("rebind").and_then(|v| v.as_bool()) == Some(true) {
            if cluster == DEFAULT {
                return json!({ "ok": false, "kind": "bad_message", "message": "the default is not bound to an address" });
            }
            return match self.cluster_secrets.rebind(&key, &bound, who, crate::auth::now()) {
                Ok(true) => {
                    tracing::info!(target: "audit", user = %who, cluster, "kept credential bound to the cluster's new address");
                    self.apply_kept_credentials().await;
                    if zabbix_one(cluster) {
                        self.zabbix_rebuild().await;
                    }
                    json!({ "ok": true, "cluster": cluster, "rebound": true })
                }
                Ok(false) => json!({ "ok": false, "kind": "not_found", "message": "no credential is kept for that cluster" }),
                Err(why) => json!({ "ok": false, "kind": "io_error", "message": why }),
            };
        }
        // `onlyIfAbsent`: set the default only where there is none — what a dialog that offered
        // "none set yet" sends, so a default somebody set meanwhile (or this same dialog on an
        // earlier try) is never silently replaced.
        if cluster == DEFAULT && msg.get("onlyIfAbsent").and_then(|v| v.as_bool()) == Some(true) {
            if let Some(cur) = self.cluster_secrets.list().into_iter().find(|l| l.name == DEFAULT) {
                return json!({ "ok": false, "kind": "exists", "user": cur.user, "setBy": cur.set_by,
                               "message": format!("a default credential is already set ({}, set by {})",
                                                  cur.user.as_deref().unwrap_or("an API key or token"), cur.set_by) });
            }
        }
        let text = |k: &str| msg.get(k).and_then(|v| v.as_str()).unwrap_or("");
        let now = crate::auth::now();
        let result = if !text("apiKey").trim().is_empty() {
            self.cluster_secrets.set_header_bound(&key, &format!("ApiKey {}", text("apiKey").trim()), &bound, who, now)
        } else if !text("bearer").trim().is_empty() {
            self.cluster_secrets.set_header_bound(&key, &format!("Bearer {}", text("bearer").trim()), &bound, who, now)
        } else if text("username").trim().is_empty() || text("password").is_empty() {
            return json!({ "ok": false, "kind": "bad_message", "message": "a username and a password (or an API key, or a bearer token) are needed" });
        } else {
            self.cluster_secrets.set_bound(&key, text("username").trim(), text("password"), &bound, who, now)
        };
        match result {
            Ok(()) => {
                tracing::info!(target: "audit", user = %who, cluster, "credential kept encrypted on the server");
                self.apply_kept_credentials().await;
                if zabbix_one(cluster) {
                    self.zabbix_rebuild().await;
                }
                if cluster == DEFAULT {
                    self.sync_soon();
                }
                json!({ "ok": true, "cluster": cluster, "setAt": crate::auth::now() })
            }
            Err(why) => json!({ "ok": false, "kind": "invalid", "message": why }),
        }
    }

    /// `CREDENTIAL_PROMOTE {from, replace?}` (admin, hosted): make a credential the server
    /// already keeps — a config cluster's own, or one Zabbix handed over — the default every
    /// cluster without its own uses, without anybody typing it again. Nothing is sent back but
    /// the username. An existing default is replaced only when the message says so.
    ///
    /// `from` is the entry's name as CREDENTIAL_STATUS's `promotable` lists it; a config
    /// cluster's id alone is taken too. The copy is unbound, as the default always is: the
    /// admin chose to send it to every cluster without its own.
    async fn promote_credential(self: &Arc<Self>, msg: &Value, who: &str) -> Value {
        use crate::cluster_secrets::{config_key, DEFAULT};
        let Some(from) = msg.get("from").and_then(|v| v.as_str()).map(str::trim).filter(|f| !f.is_empty()) else {
            return json!({ "ok": false, "kind": "bad_message", "message": "say which kept credential becomes the default (from)" });
        };
        if from == DEFAULT {
            return json!({ "ok": false, "kind": "bad_message", "message": "that is the default already" });
        }
        let listed = self.cluster_secrets.list();
        let Some(source) = [from.to_string(), config_key(from)].into_iter().find(|k| listed.iter().any(|l| l.name == *k)) else {
            return json!({ "ok": false, "kind": "not_found", "message": format!("the server keeps no credential under {from:?}") });
        };
        let replace = msg.get("replace").and_then(|v| v.as_bool()) == Some(true);
        if let Some(cur) = listed.iter().find(|l| l.name == DEFAULT) {
            if !replace {
                return json!({ "ok": false, "kind": "exists", "user": cur.user, "setBy": cur.set_by,
                               "message": format!("a default credential is already set ({}, set by {}); say replace to replace it",
                                                  cur.user.as_deref().unwrap_or("an API key or token"), cur.set_by) });
            }
        }
        let replaced = listed.iter().any(|l| l.name == DEFAULT);
        let now = crate::auth::now();
        match self.cluster_secrets.copy(&source, DEFAULT, who, now) {
            Ok(true) => {}
            Ok(false) => return json!({ "ok": false, "kind": "unreadable",
                                        "message": format!("the credential kept under {source:?} does not open with the server's key — type the default instead") }),
            Err(why) => return json!({ "ok": false, "kind": "io_error", "message": format!("could not keep it: {why}") }),
        }
        // Who, and from which entry. Never the secret, never the username's password.
        tracing::info!(target: "audit", user = %who, from = %source, replaced, "kept credential made the default");
        self.apply_kept_credentials().await;
        self.sync_soon();
        let user = self.cluster_secrets.list().into_iter().find(|l| l.name == DEFAULT).and_then(|l| l.user);
        json!({ "ok": true, "cluster": DEFAULT, "from": source, "user": user,
                "kind": if user.is_some() { "basic" } else { "header" }, "replaced": replaced, "setAt": now })
    }

    fn zabbix_sso_role_answer(&self, claim: &[u8], signature: &str, source: Option<std::net::IpAddr>) -> (u16, Value, Option<(u64, String)>) {
        if self.edition != Edition::Hosted {
            return (404, json!({ "ok": false, "message": "not available in this build" }), None);
        }
        if !self.zbx_link.source_ok(source) {
            tracing::debug!(source = ?source, "zabbix role lookup refused: source not in allowedSources");
            return (403, json!({ "ok": false, "kind": "forbidden", "message": "this source may not ask about Zabbix users" }), None);
        }
        if !self.zbx_link.trusted_source(source) && !self.zbx_link.rate_ok("sso_role", source, crate::zbx_link::SSO_PER_MIN) {
            tracing::debug!(source = ?source, "zabbix role lookup refused: rate limited");
            return (429, json!({ "ok": false, "kind": "rate_limited", "message": "too many role lookups — wait a minute" }), None);
        }
        let q = match self.zbx.verify_role_query(claim, signature, auth::now()) {
            Ok(q) => q,
            Err(e) => {
                let (status, kind) = match &e {
                    zbx_sso::SsoError::NotConfigured => (503, "not_configured"),
                    zbx_sso::SsoError::BadSignature => (401, "bad_signature"),
                    zbx_sso::SsoError::Stale => (401, "stale"),
                    zbx_sso::SsoError::Replayed => (401, "replayed"),
                    zbx_sso::SsoError::BadBody(_) => (400, "bad_request"),
                    zbx_sso::SsoError::NoRole(_) => (403, "no_role"),
                };
                // Never the signature or the body: the reason is enough to configure by.
                tracing::debug!(reason = %e, "zabbix role lookup refused");
                return (status, json!({ "ok": false, "kind": kind, "message": e.to_string() }), None);
            }
        };
        let name = zbx_sso::account_name(&q.zabbix_user);
        // What a first sign-in would make this person, under the map as it is now — from
        // their user groups when the module sent them (2.1.20), else from the Zabbix role.
        let res = self.zbx_options_now().role_map.resolve_claim(q.zabbix_role.as_deref(), q.zabbix_user_type, &q.group_refs());
        // "none" when the map gives nothing — never null, which an older module takes as "the
        // core did not say" and answers from the Zabbix user type.
        let zabbix_role = res.role.map(|r| r.as_str()).unwrap_or("none");
        // Only an account a Zabbix sign-in made counts. A local account that happens to have
        // the namespaced name is somebody else's, exactly as the sign-in refuses to take it over.
        let acct = self.users.list().into_iter()
            .find(|a| a.name.eq_ignore_ascii_case(&name) && a.source.as_deref() == Some(zbx_sso::SOURCE));
        let mut out = match &acct {
            // No access says so in every field the module could fall back on: `role` and
            // `zabbix_role` both "none", so an older module (which takes an unknown role
            // string as "no role") does not fall through to the Zabbix user type.
            // `map_role` is the map's raw answer for this person as they are now, beside the
            // account's own role: the module denies on map_role "none" unless the role is pinned,
            // so a role held from an earlier sign-in cannot outlive the map that gave it.
            Some(a) if a.no_access => json!({ "ok": true, "account": a.name, "role": "none", "pinned": a.role_pinned, "no_access": true,
                                             "source": zbx_sso::SOURCE, "disabled": a.disabled, "locked": a.is_locked(auth::now()),
                                             "zabbix_role": "none", "map_role": zabbix_role, "role_source": res.source.as_str() }),
            Some(a) => json!({ "ok": true, "account": a.name, "role": a.role.as_str(), "pinned": a.role_pinned, "no_access": false,
                               "source": zbx_sso::SOURCE, "disabled": a.disabled, "locked": a.is_locked(auth::now()),
                               "zabbix_role": zabbix_role, "map_role": zabbix_role, "role_source": res.source.as_str() }),
            // Never seen, and the map would refuse them: role "none" too, so every field the
            // module could read says so.
            None => json!({ "ok": true, "account": name, "role": if res.role.is_none() { json!("none") } else { Value::Null },
                            "pinned": false, "no_access": false, "source": null,
                            "disabled": false, "locked": false, "zabbix_role": zabbix_role, "map_role": zabbix_role, "role_source": res.source.as_str() }),
        };
        // Echoed so the module can check the answer is to the question it asked; the
        // signature over them is what makes the echo worth anything.
        out["ts"] = json!(q.ts);
        out["nonce"] = json!(q.nonce);
        tracing::debug!(account = %name, role = ?acct.as_ref().map(|a| a.role.as_str()),
                        pinned = acct.as_ref().is_some_and(|a| a.role_pinned), "zabbix role lookup answered");
        (200, out, Some((q.ts, q.nonce)))
    }

    async fn tunnel_status(&self) -> Vec<Value> {
        let ts = self.tunnels.read().await;
        let mut v: Vec<Value> = ts.values().map(|r| r.tunnel.status_json(Some(r.socks.port))).collect();
        v.sort_by(|a, b| a["id"].as_str().cmp(&b["id"].as_str()));
        v
    }

    async fn make_route(self: &Arc<Self>, mut spec: JumpSpec) -> Result<Route1, String> {
        // An uploaded key is sealed at rest (vault_files::KeyStore): the tunnel gets its text,
        // opened here, rather than a path to a file it could not parse.
        if let Some(path) = spec.key_file.as_deref().filter(|p| !p.is_empty()) {
            spec.key_pem = self.keys.open_if_sealed(std::path::Path::new(path)).map(crate::ssh::SecretText);
        }
        let tunnel = Tunnel::new(spec, self.pins.clone());
        let socks = socks::start(tunnel.clone()).await.map_err(|e| format!("socks listener: {e}"))?;
        Ok(Route1 { tunnel, socks })
    }

    async fn close_tunnels(self: &Arc<Self>) {
        let mut ts = self.tunnels.write().await;
        for (_, r) in ts.drain() {
            r.tunnel.close().await;
        }
    }

    /// Whether a `PRIME` would change what the core holds — any field of any cluster, the
    /// read-only switch, the certificate switch, the jump hosts, or a credential withdrawn —
    /// beyond the credentials `activity::prime_carries_credentials` already judges. Judged by
    /// the state it would leave, not by what it carries: a page load that repeats what is held
    /// (an anonymous decision included) is a read; `ACTIVITY_LOG_FAIL=closed` refuses the rest
    /// while the log cannot be written.
    async fn prime_changes_state(&self, msg: &Value) -> bool {
        // One that does not parse changes nothing: prime() refuses it.
        let Ok(p) = serde_json::from_value::<PrimeMsg>(msg.clone()) else { return false };
        let held_differs = { let cur = self.primed.read(); Self::prime_differs(&cur, &p) };
        if held_differs || self.prime_moves_trust_switch(&p) {
            return true;
        }
        // A jump host as prime() compares it to keep its tunnel; a blank passphrase or password
        // where another is held takes that one away.
        let dropped = |sent: &Option<String>, held: &Option<String>| sent.as_deref().is_some_and(|s| s.trim().is_empty() && held.as_deref() != Some(s));
        let ts = self.tunnels.read().await;
        ts.len() != p.jump_hosts.len() || p.jump_hosts.iter().any(|j| ts.get(&j.id).is_none_or(|r| {
            let o = &r.tunnel.spec;
            o.host != j.host || o.port != j.port || o.user != j.user || o.key_file != j.key_file
                || dropped(&j.passphrase, &o.passphrase) || dropped(&j.password, &o.password)
        }))
    }

    /// `defaults.tls: insecure` as a `PRIME` sets it (prime()): `UI_TLS` when config.txt says,
    /// else what the page sent, absent meaning off. Before `COMPLIANCE_MODE=strict`, which
    /// keeps it off whatever this says (`PinStore::set_accept_all`).
    fn trust_switch_wanted(sent: Option<bool>) -> bool {
        match crate::settings::get().text("UI_TLS") {
            Some(tls) => tls == "insecure",
            None => sent == Some(true),
        }
    }

    /// Whether this `PRIME` would turn the certificate switch on or off. Only a core with no
    /// config file of its own takes the switch from a `PRIME`.
    fn prime_moves_trust_switch(&self, p: &PrimeMsg) -> bool {
        self.config_hint.is_none()
            && (Self::trust_switch_wanted(p.accept_all_certificates) && !crate::compliance::strict()) != self.pins.accept_all()
    }

    /// Everything prime() keeps of a cluster but its credential (judged on its own, below), so a
    /// field added later counts by default. The URL is compared as sent, only a trailing `/`
    /// aside — the finest of the comparisons prime() makes with it (the anonymous carry-over
    /// compares it so; `destination_of`, which a kept credential is bound to, also trims and
    /// lowers it). Two URLs equal here are equal there, so no PRIME that passes as a read moves
    /// a credential or an anonymous decision; host case or an explicit default port is a change.
    fn spec_shape(c: &ClusterSpec) -> Value {
        let url = c.url.trim_end_matches('/').to_string();
        serde_json::to_value(ClusterSpec { auth_header: None, url, ..c.clone() }).unwrap_or(Value::Null)
    }

    fn prime_differs(cur: &Primed, p: &PrimeMsg) -> bool {
        // The list as prime() keeps it: by id, the last of a repeated id winning.
        let incoming: HashMap<&str, &ClusterSpec> = p.clusters.iter().map(|c| (c.id.as_str(), c)).collect();
        let clusters_differ = incoming.len() != cur.clusters.len()
            || incoming.iter().any(|(id, c)| cur.clusters.get(*id).is_none_or(|o| Self::spec_shape(o) != Self::spec_shape(c)
                // The destination a kept credential is bound to, as prime() compares it: nearly
                // implied by the line above (not for whitespace around a trailing `/`), and
                // checked so the gate and the action can never drift apart.
                || spec_destination(o) != spec_destination(c)));
        // As prime() sets it: config.txt's UI_READ_ONLY, else read-only unless the page says no.
        let read_only = crate::settings::get().flag("UI_READ_ONLY").unwrap_or(p.read_only != Some(false));
        // A credential withdrawn: "" for the shared one while one is held; "" (or blank) for a
        // cluster whose held header is not already that.
        let held_shared = cur.shared_auth.as_deref().filter(|h| !h.is_empty());
        let shared_dropped = p.shared_auth_header.as_deref()
            .is_some_and(|s| s.trim().is_empty() && held_shared.is_some_and(|h| h != s));
        let own_dropped = incoming.iter().any(|(id, c)| c.auth_header.as_deref().is_some_and(|s| s.trim().is_empty()
            && cur.clusters.get(*id).and_then(|o| o.auth_header.as_deref()) != Some(s)));
        clusters_differ || read_only != cur.read_only || shared_dropped || own_dropped
    }

    async fn prime(self: &Arc<Self>, msg: Value) -> Value {
        // New credentials or addresses may follow: nothing read under the old ones is kept.
        self.read_cache.clear();
        let p: PrimeMsg = match serde_json::from_value(msg.clone()) {
            Ok(p) => p,
            Err(e) => return json!({ "ok": false, "message": format!("bad PRIME: {e}") }),
        };
        let mut incoming = p.clusters;
        if self.config_hint.is_some() {
            self.refresh_trust_switch().await;
        } else {
            // Every PRIME states the switch; one that does not mention it means off, so a
            // page that never sends it cannot leave an earlier "on" standing.
            let on = Self::trust_switch_wanted(p.accept_all_certificates);
            if self.pins.set_accept_all(on) {
                tracing::warn!(target: "audit", on, "defaults.tls: insecure is {}", if on { "on" } else { "off" });
            }
        }
        let (held, anonymous, effective, default_credential) = {
            let mut cur = self.primed.write();
            // A cluster that arrives with no credential at all keeps the one the core already
            // holds for it — same id, same URL. The browser that sent this may simply not
            // have it: on the hosted build every page load re-reads a config file that holds
            // no password, and the one an admin typed lives here, not there. Wiping it on
            // every reload was the "asks for the password on every page" bug.
            //
            // A different URL never inherits: that would be sending a credential somewhere
            // nobody gave it to. An explicit empty string is "no credential, on purpose"
            // (continue anonymously, forget the credential) and is kept as sent.
            let hosted = self.edition == Edition::Hosted;
            if hosted {
                // A cluster renamed in the file arrives under a new id: the credential kept for
                // it moves with it when nothing else claims that address.
                self.move_kept_credentials(&cur.clusters, &incoming);
            }
            // The shared credential as this message leaves it: the one it carries, none when it
            // says "" on purpose, else the one held. Hosted, a cluster with nothing of its own
            // and nothing kept signs in with it — what CLUSTER_SAVE already does for a cluster
            // an operator adds ("shared"), so the two doors agree.
            //
            // Not once an admin forgot the default on purpose (`default_cleared`): a browser that
            // still carries a shared credential must not bring the forgotten one back.
            let default_forgotten = hosted && self.cluster_secrets.default_cleared().is_some();
            let shared_now: Option<String> = if default_forgotten { None } else {
                match p.shared_auth_header.as_deref().map(str::trim) {
                    Some("") => None,
                    Some(h) => Some(h.to_string()),
                    None => cur.shared_auth.clone().filter(|h| !h.is_empty()),
                }
            };
            for c in incoming.iter_mut() {
                // "None, on purpose" (an explicit empty header) is a decision a config file does
                // not record; the next page load sends nothing and the decision stands.
                // An admin chose a credential for a cluster that was connected without one
                // (`dropAnonymous`): the decision is withdrawn, not carried over.
                let leaves_anonymous = p.drop_anonymous.contains(&c.id);
                if hosted && c.auth_header.is_none() && !leaves_anonymous {
                    if let Some(old) = cur.clusters.get(&c.id) {
                        if old.auth_header.as_deref() == Some("") && old.url.trim_end_matches('/') == c.url.trim_end_matches('/') {
                            c.auth_header = Some(String::new());
                        }
                    }
                }
                // Hosted: the server's kept credential is the one used — the cluster's own, else
                // the default — whatever this page sent, unless the page says "none, on purpose".
                if hosted && c.auth_header.as_deref() != Some("") {
                    if let Some(h) = self.kept_header(&c.id, &spec_destination(c)) {
                        c.auth_header = Some(h);
                        continue;
                    }
                }
                // The header held before carries on only to the same destination — address,
                // route AND certificate setting, the key a cluster's own credential is bound to.
                // Comparing the address alone let a held own credential follow a cluster to a
                // new route or a laxer certificate setting nobody gave it to.
                if c.auth_header.is_none() {
                    if let Some(old) = cur.clusters.get(&c.id) {
                        let dropped = leaves_anonymous && old.auth_header.as_deref() == Some("");
                        if !dropped && spec_destination(old) == spec_destination(c) {
                            c.auth_header = old.auth_header.clone();
                        }
                    }
                }
                if hosted && c.auth_header.is_none() {
                    c.auth_header = shared_now.clone();
                }
            }
            cur.clusters = incoming.drain(..).map(|c| (c.id.clone(), c)).collect();
            // config.txt's UI_READ_ONLY wins over what the page sends, so a managed
            // read-only cannot be lifted by a PRIME from the browser.
            cur.read_only = crate::settings::get().flag("UI_READ_ONLY").unwrap_or(p.read_only != Some(false));
            match p.shared_auth_header.as_deref() {
                None => {}
                Some("") => cur.shared_auth = None,
                Some(_) if default_forgotten => cur.shared_auth = None,
                Some(h) => cur.shared_auth = Some(h.to_string()),
            }
            if hosted {
                if let Some(h) = self.cluster_secrets.header_for(crate::cluster_secrets::DEFAULT) {
                    cur.shared_auth = Some(h);
                }
            }
            let mut held: Vec<String> = cur.clusters.values()
                .filter(|c| c.auth_header.as_deref().is_some_and(|a| !a.is_empty()))
                .map(|c| c.id.clone()).collect();
            held.sort();
            // The explicit empty header is a decision — "this cluster needs no credential" —
            // and it is kept here like any other. The page is told, so a fresh page load
            // (which re-reads a config file that never records that decision) does not ask
            // for a password the cluster was deliberately connected without.
            let mut anonymous: Vec<String> = cur.clusters.values()
                .filter(|c| c.auth_header.as_deref() == Some(""))
                .map(|c| c.id.clone()).collect();
            anonymous.sort();
            let mut effective: Vec<ClusterSpec> = cur.clusters.values().cloned().collect();
            effective.sort_by(|a, b| a.id.cmp(&b.id));
            // Whether a cluster with no credential of its own is covered — the default kept on
            // the server, or a shared one — so the page asks nobody about a cluster added after
            // this answer either. A yes or a no; never the credential. Hosted only: elsewhere a
            // cluster without a header of its own is not given the shared one here, the page
            // stamps it (config.js), so "covered" would not be true of one the file leaves bare.
            let default_credential = hosted && cur.shared_auth.as_deref().is_some_and(|h| !h.is_empty());
            (held, anonymous, effective, default_credential)
        };
        // What is kept on disk is what the core now holds, retained credentials included —
        // not the message, which may have carried none. Jump hosts are taken from the
        // message because the specs here can carry a session passphrase, and that is
        // never written anywhere.
        self.persist_prime(
            &json!({ "readOnly": p.read_only, "clusters": effective, "jumpHosts": msg.get("jumpHosts").cloned().unwrap_or(json!([])),
                     "sharedAuthHeader": self.primed.read().shared_auth.clone().unwrap_or_default() }),
            p.persist != Some(false),
        );
        self.forget_connections();

        // Keep tunnels whose spec is unchanged (a live SSH session is worth keeping);
        // replace the rest. Session secrets (passphrase/password) survive a re-prime
        // that does not carry them.
        let mut ts = self.tunnels.write().await;
        let mut keep: HashMap<String, Route1> = HashMap::new();
        for mut spec in p.jump_hosts {
            if let Some(old) = ts.remove(&spec.id) {
                let o = &old.tunnel.spec;
                if spec.passphrase.is_none() {
                    spec.passphrase = o.passphrase.clone();
                }
                if spec.password.is_none() {
                    spec.password = o.password.clone();
                }
                if o.host == spec.host && o.port == spec.port && o.user == spec.user && o.key_file == spec.key_file
                    && o.passphrase == spec.passphrase && o.password == spec.password
                {
                    keep.insert(spec.id.clone(), old);
                    continue;
                }
                old.tunnel.close().await;
            }
            match self.make_route(spec.clone()).await {
                Ok(r) => {
                    keep.insert(spec.id.clone(), r);
                }
                Err(e) => tracing::error!("jump host {}: {e}", spec.id),
            }
        }
        for (_, r) in ts.drain() {
            r.tunnel.close().await;
        }
        *ts = keep;
        let n_t = ts.len();
        drop(ts);
        let p = self.primed.read();
        json!({ "ok": true, "count": p.clusters.len(), "readOnly": p.read_only, "tunnels": n_t, "held": held, "anonymous": anonymous,
                "defaultCredential": default_credential })
    }

    /// What a display link may measure this cluster with (`auth::DelayShape`): the cluster's
    /// own settings, the clusters file's `defaults:` (a Zabbix host has nothing else), then
    /// config.txt and the shipped values — resolved as the UI resolves them.
    pub(crate) async fn delay_shape_for(&self, id: &str) -> auth::DelayShape {
        let spec = self.spec_for(id);
        let file = self.read_config_file().await.map(|raw| auth::DelayDefaults::from_config(&raw)).unwrap_or_default();
        let managed = crate::settings::get();
        auth::DelayShape::resolve(spec.as_ref().and_then(|s| s.log_index_pattern.clone()), spec.as_ref().and_then(|s| s.time_field.as_deref()),
            spec.as_ref().and_then(|s| s.delay_fields.as_ref()), &file, managed.text("UI_TIME_FIELD"), managed.text("UI_LOG_INDEX_PATTERN"))
    }

    async fn es(self: &Arc<Self>, msg: Value, caller: Option<&Caller>) -> Value {
        // A display link: only the log-delay measurement, on the cluster's own delay fields;
        // anything else is refused and the wall says "not measured".
        if let Some(c) = caller.filter(|c| c.play_only()) {
            let s = |k: &str| msg.get(k).and_then(Value::as_str).unwrap_or("");
            let shape = self.delay_shape_for(s("clusterId")).await;
            if let Err(why) = auth::play_es_shape(&shape, s("method"), s("path"), msg.get("body").and_then(Value::as_str)) {
                return json!({ "ok": false, "kind": "forbidden", "role": c.role.as_str(), "playOnly": true, "message": why });
            }
        }
        let mut req: EsRequest = match serde_json::from_value(msg) {
            Ok(r) => r,
            Err(e) => return json!({ "ok": false, "kind": "bad_message", "message": format!("bad ES request: {e}") }),
        };
        req.user = caller.map(|c| c.name.clone());
        // A display link never writes, whatever it asks: `Writes::decide` is never told it asked.
        // Nor is anything it sends a person typing: the duplicate-request gap holds it, whatever
        // purpose or origin it names. And what goes to the cluster is the body the gate checked,
        // written out again: a body with a key twice was checked as its last one (serde), and
        // the cluster must not read the first.
        if caller.is_some_and(Caller::play_only) {
            req.allow_writes = false;
            req.purpose = None;
            if req.origin.as_deref().is_some_and(|o| !o.starts_with("page:")) {
                req.origin = Some("page:play".into());
            }
            if let Some(b) = req.body.as_deref() {
                req.body = serde_json::from_str::<Value>(b).ok().map(|v| v.to_string());
            }
        }
        // A person asked. Decided here, by the way the request came in — never by its origin.
        req.class = Class::Interactive;
        self.es_req(req).await
    }

    /// Whether leaving the page that asked may cancel the request: a page's or the console's,
    /// never the poller's, the delay sink's or another part of the core's.
    fn abortable(origin: &str) -> bool {
        origin.starts_with("page:") || origin == "console"
    }

    fn abort_key(user: Option<&str>, origin: &str) -> String {
        format!("{}\u{1}{}", user.unwrap_or(""), origin)
    }

    /// `ABORT_REQUESTS {origin}`: the caller's own requests from that origin stop waiting —
    /// for a slot or for the cluster — and answer "aborted". Nothing is sent to the cluster;
    /// a search already running there is the ES task reaper's to cancel.
    fn abort_requests(&self, msg: &Value, caller: Option<&Caller>) -> Value {
        let origin = msg.get("origin").and_then(Value::as_str).unwrap_or("");
        if !Self::abortable(origin) {
            return json!({ "ok": false, "kind": "bad_request", "message": "only a page's or the console's requests can be aborted" });
        }
        let key = Self::abort_key(caller.map(|c| c.name.as_str()), origin);
        let n = {
            let mut a = self.aborts.lock();
            match a.get_mut(&key) {
                Some(slot) => {
                    slot.gen += 1;
                    slot.notify.notify_waiters();
                    slot.count
                }
                None => 0,
            }
        };
        json!({ "ok": true, "aborted": n })
    }

    /// Counted in under a person's abort key until the guard is dropped, however the
    /// request ends.
    fn abort_reg(self: &Arc<Self>, user: Option<&str>, origin: &str) -> AbortReg {
        let key = Self::abort_key(user, origin);
        let (notify, gen) = {
            let mut a = self.aborts.lock();
            let slot = a.entry(key.clone()).or_insert_with(|| AbortSlot { notify: Arc::new(tokio::sync::Notify::new()), count: 0, gen: 0 });
            slot.count += 1;
            (slot.notify.clone(), slot.gen)
        };
        AbortReg { core: self.clone(), key, notify, gen }
    }

    /// Resolves when this registration is aborted; never, without one.
    async fn until_aborted(&self, reg: Option<&AbortReg>) {
        let Some(reg) = reg else { return std::future::pending().await };
        let notified = reg.notify.notified();
        tokio::pin!(notified);
        notified.as_mut().enable();
        // An abort that landed between registering and listening is not missed.
        if self.aborts.lock().get(&reg.key).is_none_or(|s| s.gen != reg.gen) {
            return;
        }
        notified.await
    }

    fn begin_record(&self, ctx: &Outgoing, state: &'static str) -> u64 {
        self.requests.lock().begin(NewRecord {
            cluster: &ctx.req.cluster_id, origin: &ctx.origin, method: &ctx.req.method, path: &ctx.req.path,
            via: ctx.via.as_deref(), user: ctx.req.user.as_deref(), class: ctx.req.class, state,
            timeout_ms: ctx.timeout_ms, read: ctx.read,
        })
    }

    /// Every request to a cluster goes through here: a page's (`es`), the poller's, the
    /// delay sink's and the task reaper's. So all of them take the same jump hosts, pinned
    /// certificates, credentials, read-only guard — and the same gate.
    ///
    /// In order: resolve where it goes; for a person's read, answer from the read cache or
    /// join the same request already on its way; else record it (queued), register its
    /// abort, wait at the gate, send. One guard closes the record however that ends.
    pub(crate) async fn es_req(self: &Arc<Self>, mut req: EsRequest) -> Value {
        // The history store (history_store.rs): its own address and credential, whatever the
        // request names, and its own guard. Only the core sets `history_prefix`; nothing here
        // can send a store request to a monitored cluster or a cluster's request to the store.
        let history = req.history_prefix.is_some();
        let (spec, read_only) = if history {
            match self.history_spec() {
                Ok(s) => {
                    req.cluster_id = crate::history_store::STORE_ID.into();
                    req.auth_header = None;
                    req.url = None;
                    req.allow_writes = false;
                    req.verified_cancel = false;
                    req.history_prefix = Some(self.history_store.stored.read().prefix().to_string());
                    (Some(s), true)
                }
                Err(e) => return json!({ "ok": false, "status": 0, "kind": "not_configured", "message": e }),
            }
        } else {
            (self.spec_for(&req.cluster_id), self.primed.read().read_only)
        };
        // Like the extension: an explicit authHeader in the request wins (diagnostic
        // probes send "" for "no credential"); otherwise the primed one; none = re-prime.
        let (auth, url, via, tls) = match (&req.auth_header, &spec) {
            (Some(a), Some(s)) => (Some(a.clone()), req.url.clone().unwrap_or(s.url.clone()), s.via.clone(), s.tls.clone()),
            (Some(a), None) => (Some(a.clone()), req.url.clone().unwrap_or_default(), None, None),
            (None, Some(s)) => (s.auth_header.clone(), req.url.clone().unwrap_or(s.url.clone()), s.via.clone(), s.tls.clone()),
            (None, None) => return json!({ "ok": false, "kind": "no_creds", "message": "Not primed; re-priming." }),
        };
        if url.is_empty() {
            return json!({ "ok": false, "kind": "bad_message", "message": "no url" });
        }
        let via = via.filter(|v| !v.is_empty());
        // The tunnel is looked up and the lock let go before anything is awaited. Holding
        // it across the request meant a PRIME or a TUNNEL_SECRET — which take it for
        // writing — waited for the slowest request in flight, and every request after
        // them waited too.
        let tunnel: Option<(Arc<Tunnel>, u16)> = match via.as_deref() {
            Some(id) => {
                let ts = self.tunnels.read().await;
                match ts.get(id) {
                    Some(r) => Some((r.tunnel.clone(), r.socks.port)),
                    None => {
                        return json!({ "ok": false, "status": 0, "kind": "tunnel_error", "tunnelKind": "missing",
                                       "message": format!("cluster routes via jump host {id:?}, which is not defined under jump_hosts: in clusters.yaml"),
                                       "url": url })
                    }
                }
            }
            None => None,
        };
        let cfg = self.req_cfg.read().clone();
        // No request is given longer than the gate's ceiling, whatever it asked for: nginx
        // gives up on the core at 120 s, and a reply nobody receives is only load.
        let timeout_ms = req.timeout_ms.unwrap_or(DEFAULT_TIMEOUT_MS).clamp(1, cfg.limits.max_timeout_ms);
        req.timeout_ms = Some(timeout_ms);
        let origin = req.origin.clone().unwrap_or_else(|| "core".into());
        // A store request may write only while both of the store's gates stand (config.txt
        // and an admin's arm after a passing test), checked again here at the chokepoint.
        let writes = if history {
            if self.history_writes_open().is_ok() { Writes::HistoryWrite } else { Writes::HistoryRead }
        } else if req.verified_cancel && crate::guard::is_task_cancel(&req.method, &req.path) {
            Writes::VerifiedTaskCancel
        } else {
            Writes::decide(read_only, self.writes_unlocked(), req.allow_writes)
        };
        let read = crate::guard::is_read(&req.method, &req.path);
        let method = req.method.trim().to_ascii_uppercase();
        // Shared and cached only what the core would send the same for anybody: a person's
        // read, to the cluster's own address, with the cluster's own credential.
        let own_address = req.url.as_deref().is_none_or(|u| spec.as_ref().is_some_and(|s| s.url.trim_end_matches('/') == u.trim_end_matches('/')));
        // What a person types (fleet::policy::GAP_EXEMPT, by the purpose the page names; the
        // console also by its origin) goes to the cluster at once: never held by the gap,
        // never answered from a reading, never joined to somebody else's request.
        let exempt = req.purpose.as_deref().is_some_and(crate::fleet::policy::gap_exempt) || origin == "console";
        let shareable = req.class == Class::Interactive && read && req.auth_header.is_none() && own_address && !req.allow_writes && !exempt;
        // Background reads (docs/JOBS.md "Duplicates"): two identical reads to the same cluster
        // in flight at the same moment — the same method, path, body, address and credential —
        // share one answer. Only reads (GET, HEAD, a search), never a write, never a request
        // with a credential of its own or to another address, never the history store; and
        // only with another background read (a key of their own), so a person's request never
        // waits behind background work. Never cached: in flight only.
        let background_shared = req.class == Class::Background && read && req.auth_header.is_none() && own_address
            && !req.allow_writes && req.history_prefix.is_none() && !history;
        // Never cached: the task list (it is about right now), and `/` — the connection
        // probe, which must notice a cluster that went away or a certificate that changed
        // the moment it happens.
        let bare = req.path.split('?').next().unwrap_or("");
        let cacheable = shareable && (method == "GET" || method == "HEAD")
            && !bare.starts_with("/_tasks") && !bare.is_empty() && bare != "/";
        let key = shareable.then(|| crate::inflight::key(&req.cluster_id, &url, &method, &req.path, req.body.as_deref(), auth.as_deref()));
        let background_key = background_shared.then(|| crate::inflight::background_key(&req.cluster_id, &url, &method, &req.path, req.body.as_deref(), auth.as_deref(), req.user.as_deref()));
        // Duplicate requests: the same read answered less than the gap ago is that reading,
        // whatever max age the page named (a Retry, a Refresh); past the gap the read cache's
        // own few seconds (ES_READ_CACHE_SECONDS), which a page can only shorten.
        let gap_ms = self.fleet_gap_ms();
        if let (true, Some(k)) = (cacheable, key.as_ref()) {
            let own = req.max_age_ms.unwrap_or(u64::MAX).min(cfg.read_cache_secs.saturating_mul(1000));
            let max_ms = own.max(gap_ms);
            if max_ms > 0 {
                if let Some((v, age)) = self.read_cache.get(k, Duration::from_millis(max_ms)) {
                    self.fleet_note_ask(DIRECT_READS, if age < gap_ms { crate::fleet::asks::Answered::Recent } else { crate::fleet::asks::Answered::Held });
                    return self.answer_cached(&req, &origin, via.as_deref(), timeout_ms, v, age);
                }
            }
        }
        // Taken here, in the caller's task: a shared request runs in a task of its own.
        let lane = (req.class == Class::Background).then(crate::jobs::governor::current).flatten();
        let ctx = Outgoing {
            req, url, auth, via, tunnel, tls: TlsMode::parse(tls.as_deref()), writes, origin, timeout_ms, read,
            cache_key: key.filter(|_| cacheable), lane,
        };
        match (key, background_key) {
            (Some(k), _) => self.es_shared(k, ctx).await,
            (None, Some(k)) => self.es_shared(k, ctx).await,
            (None, None) => self.es_inline(ctx).await,
        }
    }

    /// A read answered from the cache: recorded, counted, and marked as such.
    fn answer_cached(&self, req: &EsRequest, origin: &str, via: Option<&str>, timeout_ms: u64, v: Arc<Value>, age_ms: u64) -> Value {
        let mut out = (*v).clone();
        out["cached"] = json!(true);
        out["ageMs"] = json!(age_ms);
        let bytes = out.get("bytes").and_then(Value::as_u64);
        let (ok, status) = status_of(&out);
        {
            let mut log = self.requests.lock();
            let id = log.begin(NewRecord {
                cluster: &req.cluster_id, origin, method: &req.method, path: &req.path, via, user: req.user.as_deref(),
                class: req.class, state: "done", timeout_ms, read: true,
            });
            log.amend(id, |r| { r.cached = true; r.age_ms = Some(age_ms); });
            log.finish_with(id, 0, ok, status, bytes);
        }
        self.gate.note_cached(bytes.unwrap_or(0));
        out
    }

    /// A request nobody else can share: its own record, its own abort, then the gate.
    async fn es_inline(self: &Arc<Self>, mut ctx: Outgoing) -> Value {
        let rid = self.begin_record(&ctx, "queued");
        ctx.req.opaque_id = Some(opaque_id(&self.instance, &ctx.origin, &ctx.req.cluster_id, rid));
        // A person's request can be let go of when its page is: registered before it waits,
        // so an ABORT_REQUESTS that arrives while it is queued finds it too.
        let reg = (ctx.req.class == Class::Interactive).then(|| self.abort_reg(ctx.req.user.as_deref(), &ctx.origin));
        self.run_upstream(ctx, rid, reg.as_ref()).await
    }

    /// A person's read that others may be asking for at the same moment: join the one on
    /// its way, or start it as a task of its own, and wait for its answer with this caller's
    /// own timeout and abort. Leaving never cancels it for the others; the last one out does.
    async fn es_shared(self: &Arc<Self>, key: crate::inflight::Key, ctx: Outgoing) -> Value {
        let started = Instant::now();
        // A person's page can let go of its request; background work has no page.
        let person = ctx.req.class == Class::Interactive;
        let reg = person.then(|| self.abort_reg(ctx.req.user.as_deref(), &ctx.origin));
        let me = ctx.clone();
        // Recorded first, as the request that will go if nobody else's is on its way; turned
        // into a "shared" record below if somebody's is. Nothing is locked while the flights
        // are: the two locks are never held together.
        let rid = self.begin_record(&ctx, "queued");
        let core = self.clone();
        let flights = self.flights.clone();
        let joined = self.flights.join_or_start(key, rid, move |tx| {
            let mut ctx = ctx;
            ctx.req.opaque_id = Some(opaque_id(&core.instance, &ctx.origin, &ctx.req.cluster_id, rid));
            let task = tokio::spawn(async move {
                let out = core.run_upstream(ctx, rid, None).await;
                tx.send_replace(Some(Arc::new(out)));
                flights.done(&key, rid);
            });
            task.abort_handle()
        });
        let leader = joined.leader;
        if person {
            self.fleet_note_ask(DIRECT_READS, if joined.follower { crate::fleet::asks::Answered::Shared } else { crate::fleet::asks::Answered::Sent });
        }
        let seat = crate::inflight::Seat::new(self.flights.clone(), key, leader);
        let mut follower = joined.follower.then(|| {
            self.requests.lock().amend(rid, |r| { r.state = "shared"; r.shared = true; r.leader = Some(leader); });
            RecordGuard { core: self.clone(), rid, started, done: false }
        });
        // The one who started it waits for the request itself, which keeps its own time (the
        // queue wait, then the cluster's timeout). One who joined keeps its own clock too: a
        // shorter timeout than the request it joined is still honoured.
        let queue_wait = self.req_cfg.read().limits.queue_wait_ms;
        let deadline = joined.follower.then(|| started + Duration::from_millis(me.timeout_ms + queue_wait.min(me.timeout_ms) + 1_000));
        let mut rx = joined.rx;
        enum Got { Answer(Arc<Value>), Lost, Timeout, Aborted }
        let answer = async { rx.wait_for(|v| v.is_some()).await.map(|v| v.clone()) };
        let bounded = async {
            match deadline {
                Some(d) => tokio::time::timeout_at(d.into(), answer).await.ok(),
                None => Some(answer.await),
            }
        };
        let got = tokio::select! {
            r = bounded => match r {
                Some(Ok(Some(v))) => Got::Answer(v),
                Some(_) => Got::Lost,
                None => Got::Timeout,
            },
            _ = self.until_aborted(reg.as_ref()) => Got::Aborted,
        };
        let elapsed = started.elapsed().as_millis() as u64;
        let ended = |out: Value, status: &str, follower: Option<RecordGuard>, seat: crate::inflight::Seat| {
            match follower {
                Some(mut g) => g.finish_ms(&out, elapsed),
                // The one who started it: the request itself goes on for anyone still
                // waiting; if nobody is, it was just cancelled, and says why.
                None => {
                    if seat.leave() {
                        self.requests.lock().finish(leader, elapsed, false, status.to_string());
                    }
                }
            }
            out
        };
        match got {
            Got::Answer(v) => {
                let mut out = (*v).clone();
                if let Some(g) = follower.as_mut() {
                    out["shared"] = json!(true);
                    g.finish_ms(&out, elapsed);
                    self.gate.note_shared();
                }
                drop(seat);
                out
            }
            Got::Aborted => ended(aborted_reply(), "aborted", follower.take(), seat),
            Got::Timeout => ended(json!({ "ok": false, "status": 0, "kind": "timeout", "tookMs": elapsed, "url": me.url,
                                          "message": format!("Request timed out after {:.1} s", elapsed as f64 / 1000.0),
                                          "help": "No answer in time. The cluster may be slow, or a firewall drops packets silently." }),
                                   "timeout", follower.take(), seat),
            Got::Lost => ended(json!({ "ok": false, "status": 0, "kind": "aborted", "tookMs": elapsed,
                                       "message": "cancelled: the request this one was waiting on went away" }),
                               "aborted", follower.take(), seat),
        }
    }

    /// Wait at the gate, send, read, record. The record's guard says `client_gone` if this
    /// future is dropped before it finishes — a client that disconnected, a flight whose
    /// last waiter left.
    async fn run_upstream(self: &Arc<Self>, ctx: Outgoing, rid: u64, abort: Option<&AbortReg>) -> Value {
        let mut rec = RecordGuard { core: self.clone(), rid, started: Instant::now(), done: false };
        let cfg = self.req_cfg.read().clone();
        let cluster_id = ctx.req.cluster_id.clone();
        let cluster = cluster_id.as_str();
        // Refused without a socket — and without taking a slot from anyone.
        if let Some(refused) = crate::http::refuse_early(&ctx.req, &ctx.url, ctx.writes) {
            rec.finish(&refused);
            if refused.get("kind").and_then(Value::as_str) != Some("blocked_readonly") {
                self.record_request(cluster);
            }
            return refused;
        }
        let wait = (ctx.req.class == Class::Interactive).then(|| Duration::from_millis(cfg.limits.queue_wait_ms.min(ctx.timeout_ms)));
        // A job's request waits in its lane first: the job never has more in flight than the
        // governor gave it (docs/JOBS.md "Governor"). Held with the slot, to the answer.
        let lane = match ctx.lane.clone() {
            Some(l) => Some(l.acquire(cluster).await),
            None => None,
        };
        let permit = tokio::select! {
            r = self.gate.admit(ctx.req.class, cluster, ctx.via.as_deref(), ctx.req.user.as_deref(), wait) => match r {
                Ok(p) => p,
                Err(refusal) => {
                    let out = refusal.reply(cluster, &cfg.limits);
                    rec.finish(&out);
                    return out;
                }
            },
            _ = self.until_aborted(abort) => {
                let out = aborted_reply();
                rec.finish(&out);
                return out;
            }
        };
        let queued_ms = permit.queued_ms;
        // A history store request waited for its slot: right before it leaves, the store must
        // still be where it was, with the same credential and prefix, and it takes the
        // permission both gates give *now* — a disarm or a move during the wait wins.
        let mut ctx = ctx;
        if ctx.req.history_prefix.is_some() {
            let checked = self.history_recheck(&ctx.req, &ctx.url, ctx.auth.as_deref(), ctx.via.as_deref(), ctx.tls)
                .map_err(|e| json!({ "ok": false, "status": 0, "kind": "history_store_changed", "message": e, "tookMs": 0 }))
                .and_then(|w| match crate::http::refuse_early(&ctx.req, &ctx.url, w) {
                    Some(r) => Err(r),
                    None => Ok(w),
                });
            match checked {
                Ok(w) => ctx.writes = w,
                Err(out) => {
                    drop(permit);
                    rec.finish(&out);
                    return out;
                }
            }
        }
        self.requests.lock().running(rid, queued_ms);
        // Sent from a task of its own that holds the slot until the cluster has answered. A
        // caller that lets go — aborted, or its client gone — gets its answer at once, but
        // the cluster is still working on the request, so its slot stays taken until the
        // answer comes (or the request times out, or the task reaper cancels it there): the
        // gate's numbers are what the clusters actually carry.
        let send = {
            let (core, ctx) = (self.clone(), ctx.clone());
            let (cap_bytes, setting) = if ctx.req.class == Class::Interactive {
                (cfg.max_response_bytes, "ES_MAX_RESPONSE_MB")
            } else {
                (cfg.max_fleet_response_bytes, "ES_MAX_FLEET_RESPONSE_MB")
            };
            tokio::spawn(async move {
                let _slot = permit;
                let _lane = lane;
                let route = Route { tunnel: ctx.tunnel.as_ref().map(|(t, p)| (t, *p)), tls: ctx.tls };
                let limit = BodyLimit { cap_bytes, setting, budget: Some(&core.body_budget) };
                core.transport.request(&ctx.req, &ctx.url, ctx.auth.as_deref(), ctx.writes, route, &limit).await
            })
        };
        let mut out = tokio::select! {
            out = send => out.unwrap_or_else(|e| json!({ "ok": false, "status": 0, "kind": "client_error", "tookMs": 0,
                                                          "message": format!("the request failed inside ElasticPro: {e}") })),
            _ = self.until_aborted(abort) => {
                let out = aborted_reply();
                rec.finish_ms(&out, rec.started.elapsed().as_millis() as u64);
                return out;
            }
        };
        if queued_ms > 0 {
            out["queuedMs"] = json!(queued_ms);
        }
        rec.finish(&out);
        self.record_request(cluster);
        // The cluster's load as this answer shows it (a 429, an answer over 8 s): what background
        // work consults before it asks a busy cluster again (docs/JOBS.md "Busy clusters").
        // A job's own request (sent from its lane) never marks the cluster slow: its heavy
        // searches are the job's, not the cluster's load (0.3.103, jobs::load).
        self.load.note_answer(cluster, out.get("status").and_then(Value::as_u64).unwrap_or(0),
                              out.get("tookMs").and_then(Value::as_u64).unwrap_or(0),
                              out.get("retryAfterS").and_then(Value::as_u64).map(|s| s.min(3600) * 1000), ctx.lane.is_some(), crate::fleet::now_ms());
        if out.get("kind").and_then(Value::as_str) == Some("response_too_large") {
            self.gate.note_too_large();
        }
        let ok = out.get("ok") == Some(&json!(true));
        // A write that went through makes some of the fleet cache, and everything the read
        // cache holds for that cluster, out of date.
        if ok && !ctx.read {
            self.fleet_invalidate(cluster, &ctx.req.method, &ctx.req.path);
            self.read_cache.drop_cluster(cluster);
        }
        if let (true, Some(k)) = (ok, ctx.cache_key) {
            let bytes = out.get("bytes").and_then(Value::as_u64).unwrap_or(u64::MAX);
            if bytes <= crate::gate::READ_CACHE_ENTRY_MAX {
                self.read_cache.put(k, cluster, Arc::new(out.clone()), bytes, cfg.read_cache_bytes);
            }
        }
        out
    }
}

/// A request's timeout when it names none (the transport's own default).
const DEFAULT_TIMEOUT_MS: u64 = 15_000;

/// The name a page's own reads are counted under in the Request Centre's figures (beside the
/// fleet's datasets).
pub const DIRECT_READS: &str = "direct";

fn aborted_reply() -> Value {
    json!({ "ok": false, "status": 0, "kind": "aborted", "message": "cancelled: the page that asked was left", "tookMs": 0 })
}

/// One abort key's registrations: how many requests are under it, and a generation that
/// every `ABORT_REQUESTS` moves on, so a registration made a moment before an abort sees it.
struct AbortSlot {
    notify: Arc<tokio::sync::Notify>,
    count: usize,
    gen: u64,
}

/// A request counted in under its abort key; counted out when dropped.
struct AbortReg {
    core: Arc<Core>,
    key: String,
    notify: Arc<tokio::sync::Notify>,
    gen: u64,
}

impl Drop for AbortReg {
    fn drop(&mut self) {
        let mut a = self.core.aborts.lock();
        if let Some(s) = a.get_mut(&self.key) {
            s.count = s.count.saturating_sub(1);
            if s.count == 0 {
                a.remove(&self.key);
            }
        }
    }
}

/// Closes a request's record. Finished explicitly with the reply; dropped unfinished — the
/// future it lived in was dropped — it records `client_gone`.
struct RecordGuard {
    core: Arc<Core>,
    rid: u64,
    started: Instant,
    done: bool,
}

impl RecordGuard {
    fn finish(&mut self, out: &Value) {
        let ms = out.get("tookMs").and_then(Value::as_u64).unwrap_or_else(|| self.started.elapsed().as_millis() as u64);
        self.finish_ms(out, ms);
    }

    fn finish_ms(&mut self, out: &Value, ms: u64) {
        let (ok, status) = status_of(out);
        self.core.requests.lock().finish_with(self.rid, ms, ok, status, out.get("bytes").and_then(Value::as_u64));
        self.done = true;
    }
}

impl Drop for RecordGuard {
    fn drop(&mut self) {
        if !self.done {
            self.core.requests.lock().finish(self.rid, self.started.elapsed().as_millis() as u64, false, "client_gone".into());
        }
    }
}

/// Everything a request needs once it is resolved, so it can be sent from here or from a
/// task of its own.
#[derive(Clone)]
struct Outgoing {
    req: EsRequest,
    url: String,
    auth: Option<String>,
    via: Option<String>,
    tunnel: Option<(Arc<Tunnel>, u16)>,
    tls: TlsMode,
    writes: Writes,
    origin: String,
    timeout_ms: u64,
    read: bool,
    /// Where to keep the answer in the read cache, if it may be kept.
    cache_key: Option<crate::inflight::Key>,
    /// The lane of the job a background request is part of (`jobs::governor`): it waits there
    /// for room before it asks the gate for a slot.
    lane: Option<Arc<crate::jobs::governor::Lane>>,
}

/* ------------------------------------- the reapers ------------------------------------- */

/// How often the request reaper runs; the ES task reaper runs every second time.
pub const REAPER_EVERY: Duration = Duration::from_secs(30);
const TASK_REAPER_EVERY_TICKS: u64 = 2;
/// A record still in flight this long past its own deadline is closed as `reaped`.
const REAP_GRACE_MS: u64 = 5_000;
/// The poller's and the core's requests may wait for a slot without a deadline of their
/// own; one still waiting after this long is closed all the same.
const REAP_QUEUED_BACKGROUND_MS: u64 = 10 * 60_000;
/// How long after a read was let go of the task reaper still looks on that cluster.
const TASK_WINDOW_MS: u64 = 10 * 60_000;
/// The origin the task reaper's own requests carry. Its own timeouts never make a cluster a
/// suspect again, or a cluster that is down would be asked forever.
pub const TASK_REAPER_ORIGIN: &str = "core:task-reaper";

/// Whether an in-flight record has outlived every deadline it could have had.
pub fn overdue(r: &RequestRecord, queue_wait_ms: u64, now: Instant) -> bool {
    let past = |since: Instant, ms: u64| now.saturating_duration_since(since) > Duration::from_millis(ms + REAP_GRACE_MS);
    match r.state {
        "running" => r.running_since.is_some_and(|t| past(t, r.timeout_ms)),
        "shared" => past(r.begun, r.timeout_ms + queue_wait_ms.min(r.timeout_ms) + 1_000),
        "queued" if r.class == Class::Interactive.as_str() => past(r.begun, queue_wait_ms.min(r.timeout_ms)),
        "queued" => past(r.begun, REAP_QUEUED_BACKGROUND_MS),
        _ => false,
    }
}

struct BusyFlag<'a>(&'a std::sync::atomic::AtomicBool);
impl Drop for BusyFlag<'_> {
    fn drop(&mut self) {
        self.0.store(false, std::sync::atomic::Ordering::SeqCst);
    }
}

impl Core {
    /// Start the reapers. Called once, inside the runtime, by the bridge binary and the
    /// desktop shell — never by `Core::new`, so the tests run them by hand.
    pub fn start_request_reaper(self: &Arc<Self>) {
        use std::sync::atomic::Ordering;
        if self.reaper_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let weak = Arc::downgrade(self);
        tokio::spawn(async move {
            let mut tick = 0u64;
            loop {
                tokio::time::sleep(REAPER_EVERY).await;
                let Some(core) = weak.upgrade() else { break };
                core.reap_requests();
                tick += 1;
                if tick.is_multiple_of(TASK_REAPER_EVERY_TICKS) && !core.task_reaper_busy.swap(true, Ordering::SeqCst) {
                    let c = core.clone();
                    tokio::spawn(async move {
                        let _busy = BusyFlag(&c.task_reaper_busy);
                        c.reap_es_tasks().await;
                    });
                }
            }
        });
    }

    /// One pass of the request reaper: waiters past their deadline answered, in-flight
    /// records past every deadline closed as `reaped`, empty abort keys dropped, the read
    /// cache aged, and the clusters with reads out written down for the next run.
    #[doc(hidden)]
    pub fn reap_requests(&self) -> usize {
        let expired = self.gate.expire();
        let cfg = self.req_cfg.read().clone();
        let now = Instant::now();
        let reaped: Vec<RequestRecord> = {
            let mut log = self.requests.lock();
            let due: Vec<u64> = log.inflight.values().filter(|r| overdue(r, cfg.limits.queue_wait_ms, now)).map(|r| r.id).collect();
            due.into_iter()
                .filter_map(|id| {
                    let ms = log.inflight.get(&id).map(|r| now.saturating_duration_since(r.begun).as_millis() as u64).unwrap_or(0);
                    log.finish_with(id, ms, false, "reaped".into(), None).cloned()
                })
                .collect()
        };
        for r in &reaped {
            tracing::warn!(cluster = %r.cluster, id = r.id, origin = %r.origin, state = r.state, "request reaped: still in flight past its deadline");
            self.activity.record(crate::activity::ActivityEvent::system(
                "request_reaped", self.edition, Some(&r.cluster), Some(&r.method), Some(&r.path),
                format!("record {} ({}, {}) was still in flight past its deadline and was closed", r.id, r.origin, r.class),
            ));
        }
        self.aborts.lock().retain(|_, s| s.count > 0);
        // Kept as long as the gap may still answer from it, or the read cache's own seconds.
        self.read_cache.prune(Duration::from_millis(cfg.read_cache_secs.saturating_mul(1000).max(self.fleet_gap_ms())));
        self.persist_instance_clusters();
        expired + reaped.len()
    }

    /// The clusters this run has reads out on (or let go of lately), in the instance file,
    /// for the next run's task reaper. Written only when the list changes.
    fn persist_instance_clusters(&self) {
        let Some(dir) = &self.data_dir else { return };
        let mut clusters: Vec<String> = {
            let log = self.requests.lock();
            log.inflight.values().filter(|r| r.sent && r.read).map(|r| r.cluster.clone()).chain(log.abandoned.keys().cloned()).collect()
        };
        clusters.sort();
        clusters.dedup();
        let mut written = self.instance_written.lock();
        if *written != clusters {
            write_instance_file(&dir.join(instance_file(self.role)), &self.instance, &clusters);
            *written = clusters;
        }
    }

    /// One pass of the ES task reaper. Looks only at clusters where a read of ours was let
    /// go of lately (or that the last run had reads out on), and cancels only what
    /// `tasks::choose` allows. Every cancel is recorded in the Request Centre and the
    /// activity log.
    #[doc(hidden)]
    pub async fn reap_es_tasks(self: &Arc<Self>) -> Value {
        let cfg = self.req_cfg.read().clone();
        let now = crate::fleet::now_ms();
        if cfg.task_reaper == crate::gate::ReaperMode::Off {
            let v = json!({ "at": now, "mode": "off", "checked": 0, "cancelled": [] });
            *self.task_reaper_last.lock() = v.clone();
            return v;
        }
        let mut suspects: Vec<String> = {
            let mut log = self.requests.lock();
            log.abandoned.retain(|_, t| now.saturating_sub(*t) < TASK_WINDOW_MS);
            log.abandoned.keys().cloned().collect()
        };
        suspects.extend(std::mem::take(&mut *self.restart_suspects.lock()));
        suspects.sort();
        suspects.dedup();
        suspects.retain(|c| self.spec_for(c).is_some());
        let mut cancelled = Vec::new();
        let mut errors = Vec::new();
        for cluster in &suspects {
            let res = self.es_req(EsRequest {
                cluster_id: cluster.clone(), method: "GET".into(), path: crate::tasks::TASKS_PATH.into(), timeout_ms: Some(15_000),
                origin: Some(TASK_REAPER_ORIGIN.into()), class: Class::Background, ..Default::default()
            }).await;
            if res.get("ok") != Some(&json!(true)) {
                // Looked at again next time, while the window lasts.
                errors.push(json!({ "cluster": cluster, "status": status_of(&res).1 }));
                continue;
            }
            let inflight: std::collections::HashSet<u64> = self.requests.lock().inflight.keys().copied().collect();
            let scope = crate::tasks::Scope {
                cluster, instance: &self.instance, previous: self.previous_instance.as_deref(), inflight: &inflight,
                mode: cfg.task_reaper, max_ms: cfg.task_max_secs * 1000,
            };
            let picks = crate::tasks::choose(res.get("json").unwrap_or(&Value::Null), &scope);
            if picks.is_empty() {
                // Clean: nothing of ours left running there.
                self.requests.lock().abandoned.remove(cluster);
            }
            for p in picks {
                let out = self.es_req(EsRequest {
                    cluster_id: cluster.clone(), method: "POST".into(), path: format!("/_tasks/{}/_cancel", p.task_id), timeout_ms: Some(15_000),
                    origin: Some(TASK_REAPER_ORIGIN.into()), class: Class::Background, verified_cancel: true, ..Default::default()
                }).await;
                let (ok, status) = status_of(&out);
                if ok {
                    if p.current {
                        let mut log = self.requests.lock();
                        if let Some(r) = log.recent.iter_mut().rev().find(|r| r.id == p.n) {
                            r.status = Some("es_task_cancelled".into());
                        }
                    }
                    tracing::info!(target: "audit", cluster = %cluster, task = %p.task_id, opaque_id = %p.opaque, action = %p.action,
                                   "cancelled an orphaned search of ours on the cluster");
                    self.activity.record(crate::activity::ActivityEvent::system(
                        "es_task_cancelled", self.edition, Some(cluster), Some("POST"), Some(&format!("/_tasks/{}/_cancel", p.task_id)),
                        format!("task {} ({}, running {} s), X-Opaque-Id {}", p.task_id, p.action, p.running_ms.unwrap_or(0) / 1000, p.opaque),
                    ));
                }
                cancelled.push(json!({ "cluster": cluster, "task": p.task_id, "opaqueId": p.opaque, "action": p.action,
                                       "runningMs": p.running_ms, "ok": ok, "status": status }));
            }
        }
        let v = json!({ "at": now, "mode": cfg.task_reaper.as_str(), "checked": suspects.len(), "cancelled": cancelled, "errors": errors });
        *self.task_reaper_last.lock() = v.clone();
        v
    }

    /// Replace the request configuration. Tests only: the real one is read from the
    /// environment once, and the environment is one per process.
    #[doc(hidden)]
    pub fn set_request_config_for_tests(&self, cfg: crate::gate::RequestConfig) {
        self.gate.set_limits(cfg.limits.clone());
        *self.req_cfg.write() = cfg;
    }

    /// Where the self monitor and the governor read this process's CPU and memory. Tests only:
    /// the real place is the cgroup, and a test that is not about the machine's load points it
    /// at an empty directory, so a busy test runner cannot make the governor read "not calm".
    #[doc(hidden)]
    pub fn set_sampler_for_tests(&self, sampler: crate::health::Sampler) {
        self.health.monitor.lock().sampler = sampler;
    }

    /// The configuration in force.
    pub fn request_config(&self) -> crate::gate::RequestConfig {
        self.req_cfg.read().clone()
    }

    /// The gate's load and its queue bound: what the poller's busy check reads.
    pub(crate) fn gate_load(&self) -> (crate::gate::Load, usize) {
        (self.gate.load(), self.req_cfg.read().limits.queue_max)
    }

    /// (running, waiting) at the gate right now.
    #[doc(hidden)]
    pub fn gate_counts(&self) -> (usize, usize) {
        self.gate.counts()
    }

    /// `es_req` with a request built by the caller, class and all. Tests only: in the
    /// product the class is decided by the code path, and no message reaches this.
    #[doc(hidden)]
    pub async fn es_req_as(self: &Arc<Self>, req: EsRequest) -> Value {
        self.es_req(req).await
    }

    /// Drop every cached connection — a trust decision, a tunnel or the cluster list changed —
    /// and every answer read through them: one fetched under the old trust must not be
    /// handed out under the new.
    pub(crate) fn forget_connections(&self) {
        self.transport.forget_clients();
        self.read_cache.clear();
    }

    /// This run's instance id, as it appears in every opaque id.
    pub fn instance_id(&self) -> &str {
        &self.instance
    }
}

/* ---------------------------- the scheduled measurement ---------------------------- */

/// Where the armed setting lives between restarts. Hosted keeps it; the other editions
/// never schedule anything, so they are given the disarmed default and never write a
/// file — a portable copy carried to another machine cannot bring a timer with it.
pub(crate) fn sink_path(data_dir: Option<&std::path::Path>, edition: Edition) -> Option<PathBuf> {
    data_dir.filter(|_| edition.schedules()).map(|d| d.join("delay-sink.json"))
}

/// Where the schedule's own state lives (`delay_sink::Schedule`, 0.3.103): the last slot begun,
/// the clusters to read again, the write back-off — so a restart neither loses a slot nor runs
/// one twice. Hosted only, like the config.
pub(crate) fn schedule_path(data_dir: Option<&std::path::Path>, edition: Edition) -> Option<PathBuf> {
    data_dir.filter(|_| edition.schedules()).map(|d| d.join(delay_sink::SCHEDULE_FILE))
}

pub(crate) fn read_sink_config(data_dir: Option<&std::path::Path>, edition: Edition) -> SinkConfig {
    let Some(path) = sink_path(data_dir, edition) else { return SinkConfig::default() };
    match std::fs::read_to_string(&path) {
        Ok(text) => match serde_json::from_str::<SinkConfig>(&text) {
            Ok(c) => c.normalised(),
            Err(e) => {
                // Disarmed, loudly. A setting we cannot read is not a setting we may
                // guess at, and guessing here would mean writing to a cluster.
                tracing::error!("delay sink: {} is unreadable ({e}); staying disarmed", path.display());
                SinkConfig::default()
            }
        },
        Err(_) => SinkConfig::default(),
    }
}

impl Core {
    /// Start the timer. Called once, from the hosted binary, inside the runtime.
    ///
    /// It ticks every minute and does nothing unless a run is due, so arming, disarming
    /// and re-tuning the interval take effect without restarting anything — there is no
    /// task to cancel and none to leak.
    /// The Zabbix sync, on a timer. Hosted only. It always runs, because the API can be
    /// configured later from Config → Zabbix; while it is not, a tick does nothing. The
    /// interval is read again before every wait, so a new one from the UI applies from the
    /// next tick without a restart.
    pub fn start_zabbix_sync(self: &Arc<Self>) {
        if self.edition != Edition::Hosted {
            return;
        }
        let core = self.clone();
        tokio::spawn(async move {
            loop {
                let every = core.zbx_link.resolved().sync_secs;
                // When the timer starts it next: JOBS_LIST's nextRunAt, known from the start.
                core.jobs.set_next_at(crate::jobs::ZABBIX_SYNC, crate::fleet::now_ms() + every.saturating_mul(1000));
                tokio::time::sleep(std::time::Duration::from_secs(every)).await;
                if core.zbx_api().configured() && core.jobs.held(crate::jobs::ZABBIX_SYNC).is_none() {
                    core.zabbix_sync().await;
                }
            }
        });
        tracing::info!(target: "audit", every_secs = self.zbx_link.resolved().sync_secs,
                       configured = self.zbx_api().configured(), template = self.zbx_api().template(), "zabbix sync: timer started");
    }

    /// A sync that must see what is configured now: one already going is waited for, at most
    /// `wait`, and then this one runs; still going after `wait`, the answer is `already_running`.
    pub(crate) async fn zabbix_sync_after_open(self: &Arc<Self>, trigger: crate::jobs::Trigger, wait: std::time::Duration) -> Value {
        let until = std::time::Instant::now() + wait;
        loop {
            let out = self.zabbix_sync_as(trigger.clone()).await;
            if out["kind"] != json!("already_running") || std::time::Instant::now() >= until {
                return out;
            }
            tokio::time::sleep(std::time::Duration::from_millis(250)).await;
        }
    }

    /// A sync the product started on its own (its timer, the start, a reload). See
    /// `zabbix_sync_as`.
    pub async fn zabbix_sync(self: &Arc<Self>) -> Value {
        self.zabbix_sync_as(crate::jobs::Trigger::Timer).await
    }

    /// One Zabbix sync, recorded in the run log (docs/JOBS.md): one at a time — a second asked
    /// for while one runs answers `already_running` with its run id. An API that is not
    /// configured is not a run: nothing is attempted and nothing recorded.
    pub(crate) async fn zabbix_sync_as(self: &Arc<Self>, trigger: crate::jobs::Trigger) -> Value {
        if !self.zbx_api().configured() {
            return self.zabbix_sync_run().await;
        }
        let run = match self.jobs.begin(crate::jobs::ZABBIX_SYNC, trigger, vec![], crate::fleet::now_ms()) {
            Ok(r) => r,
            Err(busy) => return busy.answer("a Zabbix sync"),
        };
        let mut out = self.zabbix_sync_run().await;
        out["runId"] = json!(run.id());
        run.end(if out["ok"] == json!(true) {
            crate::jobs::Outcome::completed(out["clusters"].as_u64())
        } else {
            crate::jobs::Outcome::failed(out["message"].as_str().unwrap_or("the sync failed"), None)
        });
        out
    }

    /// Ask Zabbix which hosts are clusters, and Vault for their passwords.
    ///
    /// A cluster whose password cannot be read this time keeps the credential it had, as
    /// long as its address has not changed — Vault being briefly unreachable must not take
    /// every cluster offline. A failed sync keeps the previous list for the same reason,
    /// and says so.
    async fn zabbix_sync_run(self: &Arc<Self>) -> Value {
        self.refresh_trust_switch().await;
        let zapi = self.zbx_api();
        if !zapi.configured() {
            return json!({ "ok": false, "kind": "not_configured",
                           "message": "the Zabbix API is not configured: pair with Zabbix in Config → Zabbix, or set ELASTICPRO_ZABBIX_API_URL and a token on the server" });
        }
        let mut opts = self.zbx_options().await;
        // The worker reads Zabbix to know the clusters; making hosts is the core's alone.
        if self.role == crate::worker::Role::Worker {
            opts.create_hosts = false;
        }
        // Roles first, and only downwards: a person whose live groups give less than they
        // hold loses it now, not at their next sign-in (docs/ROLES.md, "At every sync").
        let roles = if self.role == crate::worker::Role::Worker { SyncRoles::default() } else { self.lower_roles_at_sync(&zapi, &opts.role_map, opts.scope_users_by_group).await };
        {
            let mut z = self.zbx_sync.write();
            z.role_changes = roles.changes.clone();
            z.user_list_complete = roles.complete;
            z.unverifiable = roles.unverifiable.clone();
        }
        let fetched = match zapi.clusters().await {
            Ok(x) => x,
            Err(e) => {
                // The last list is kept in memory only: after a restart there is none, and the
                // Zabbix clusters are missing until a sync works. Said so, not "keeping".
                let mut z = self.zbx_sync.write();
                if z.last_ok.is_some() {
                    tracing::warn!(target: "audit", error = %e, "zabbix sync failed; keeping the last list");
                } else {
                    tracing::warn!(target: "audit", error = %e,
                                   "zabbix sync failed; no sync has worked since the start, so no Zabbix cluster is listed until one does");
                }
                z.error = Some(e.clone());
                drop(z);
                return json!({ "ok": false, "kind": "zabbix_error", "message": e });
            }
        };
        // Config clusters Zabbix does not have yet become hosts, when the config says so —
        // and are then read back, so they take over in this same sync.
        let provisioned = if opts.create_hosts { self.provision_hosts(&fetched.0, &opts).await } else { vec![] };
        let (found, skipped, templates) = if provisioned.iter().any(|p| p.starts_with("created")) {
            zapi.clusters().await.unwrap_or(fetched)
        } else {
            fetched
        };
        let templates: Vec<Value> = templates.iter().map(|(n, k)| json!({ "name": n, "hosts": k })).collect();
        let (n, in_use, problems) = {
            let _one = self.zbx_build.lock().await;
            {
                let mut z = self.zbx_sync.write();
                z.last_ok = Some(auth::now());
                z.error = None;
                z.skipped = skipped.clone();
                z.options = opts.clone();
                z.provisioned = provisioned.clone();
                z.templates = templates.clone();
                z.found = found.clone();
            }
            self.zabbix_build(found, &opts).await
        };
        tracing::info!(target: "audit", clusters = n, skipped = skipped.len(), problems,
                       credentials = if opts.use_elasticpro_credentials { "elasticpro" } else { "zabbix" }, "zabbix sync");
        json!({ "ok": true, "clusters": n, "inUse": in_use, "skipped": skipped, "problems": problems, "provisioned": provisioned, "templates": templates,
                "roleChanges": roles.changes, "userListComplete": roles.complete, "unverifiable": roles.unverifiable, "deleted": roles.deleted,
                "ambiguous": roles.ambiguous,
                "credentials": if opts.use_elasticpro_credentials { "elasticpro" } else { "zabbix" } })
    }

    /// Lay what was changed in ElasticPro over the hosts the last sync read, now — after an edit
    /// (`ZABBIX_CLUSTER_SAVE`) or a credential of a Zabbix cluster's own was set or cleared —
    /// without asking Zabbix again. Nothing before the first successful sync.
    pub(crate) async fn zabbix_rebuild(self: &Arc<Self>) {
        let _one = self.zbx_build.lock().await;
        let (found, opts, synced) = {
            let z = self.zbx_sync.read();
            (z.found.clone(), z.options.clone(), z.last_ok.is_some())
        };
        if synced {
            self.zabbix_build(found, &opts).await;
        }
    }

    /// The Zabbix clusters, built from the hosts Zabbix gave and what ElasticPro keeps about them:
    /// the credential (Vault, a macro, one the module handed over, ElasticPro's own), the route,
    /// and the overlay of edits made in ElasticPro (`zbx_overlay`) — whose `name`, `via`, `tls`
    /// and `enabled` decide what is polled, and whose other fields ride on the row for the pages.
    /// The address is always Zabbix's. A cluster's own credential kept in ElasticPro
    /// (`cfg:<id>`, bound to its destination) wins over Zabbix's, at that destination only.
    /// A host at the address of a cluster that exists already is held for review, not built
    /// (`zbx_conflicts`). Returns (clusters, polled, with problems). The caller holds `zbx_build`.
    async fn zabbix_build(self: &Arc<Self>, found: Vec<crate::zabbix_api::ZbxCluster>, opts: &ZbxOptions) -> (usize, usize, usize) {
        let b = self.zabbix_assemble(found, opts, false).await;
        let out = (b.view.len(), b.specs.len(), b.problems);
        {
            let mut z = self.zbx_sync.write();
            z.specs = b.specs;
            z.view = b.view;
            z.kinds = b.kinds;
            z.dests = b.dests;
            z.own_cred = b.own_cred;
            z.held = b.review;
        }
        self.forget_connections();
        out
    }

    /// The clusters that exist already, as the review compares a Zabbix host with them: the
    /// config file's (the ids its pages give them), then any primed cluster the file does not
    /// name. Zabbix's own (`zbx-…`) are not among them.
    async fn config_known(&self) -> Vec<crate::zbx_conflicts::Known> {
        use crate::zbx_conflicts::{config_key, legacy_key, without_credential, Known};
        let mut out: Vec<Known> = vec![];
        if let Ok(raw) = self.read_config_file().await {
            let list = raw.get("clusters").or_else(|| raw.get("hosts")).and_then(Value::as_array).cloned().unwrap_or_default();
            let ids = crate::cluster_save::config_ids(&list);
            for (c, id) in list.iter().zip(ids) {
                let Some(url) = c.get("url").and_then(Value::as_str) else { continue };
                if id.starts_with("zbx-") {
                    continue;
                }
                let via = crate::cluster_save::route_of(c);
                out.push(Known {
                    kind: "config", id: id.clone(), host_id: String::new(), identity: config_key(url, &format!("config:{id}")), legacy: legacy_key(url),
                    values: json!({ "name": c.get("name").and_then(Value::as_str).unwrap_or(&id), "url": without_credential(url),
                                    "via": if via.is_empty() { Value::Null } else { json!(via) },
                                    "tls": c.get("tls").cloned().unwrap_or(Value::Null), "tags": c.get("tags").cloned().unwrap_or(json!([])),
                                    "enabled": c.get("enabled") != Some(&json!(false)),
                                    "username": c.get("username").cloned().unwrap_or(Value::Null) }),
                });
            }
        }
        let mut primed: Vec<ClusterSpec> = self.primed.read().clusters.values().filter(|s| !s.id.starts_with("zbx-")).cloned().collect();
        primed.sort_by(|a, b| a.id.cmp(&b.id));
        for s in primed {
            if out.iter().any(|k| k.id == s.id) {
                continue;
            }
            out.push(Known {
                kind: "config", id: s.id.clone(), host_id: String::new(), identity: config_key(&s.url, &format!("config:{}", s.id)), legacy: legacy_key(&s.url),
                values: json!({ "name": s.name.clone().unwrap_or_else(|| s.id.clone()), "url": without_credential(&s.url),
                                "via": s.via, "tls": s.tls, "tags": [], "enabled": true, "username": Value::Null }),
            });
        }
        out
    }

    /// Build the Zabbix clusters from what Zabbix gave, without keeping them: `zabbix_build` keeps
    /// what this returns; a dry run (`ZABBIX_SYNC_PREVIEW`) only compares it. A dry run changes
    /// nothing anywhere — no record of conflicts, no overlay, no credential moved.
    async fn zabbix_assemble(self: &Arc<Self>, found: Vec<crate::zabbix_api::ZbxCluster>, opts: &ZbxOptions, dry: bool) -> ZbxBuilt {
        use crate::zbx_conflicts as zc;
        use crate::zbx_overlay as overlay;
        let hosted = self.edition == Edition::Hosted;
        // Which hosts are clusters: one at the address of a cluster that exists already waits for
        // an administrator (zbx_conflicts). The core keeps the record; the worker only reads it.
        let known = self.config_known().await;
        let prev_used: std::collections::HashSet<String> = self.zbx_sync.read().view.iter()
            .filter_map(|v| v["zabbixHostId"].as_str().map(String::from)).collect();
        let candidates: Vec<zc::Found> = found.iter().map(|c| {
            let ov = self.zbx_overlay.get(&c.hostid);
            zc::Found { host_id: c.hostid.clone(), host: c.host.clone(), id: c.id(), identity: zc::match_key(&c.url, &format!("zabbix:{}", c.hostid)),
                        legacy: zc::legacy_key(&c.url), values: review_values(c, None), effective: review_values(c, ov.as_ref()) }
        }).collect();
        let mode = if dry { zc::Mode::Dry } else if self.role == crate::worker::Role::Worker { zc::Mode::Read } else { zc::Mode::Keep };
        let (resolved, unwritten) = self.zbx_conflicts.settle(&known, &candidates, &prev_used, mode, auth::now());
        if let Some(e) = unwritten {
            tracing::warn!(target: "audit", error = %e, "zabbix sync: the review record was not written; every conflicting host is held");
        }
        if mode == zc::Mode::Keep {
            for h in &resolved.newly_held {
                let e = resolved.entries.get(h);
                tracing::warn!(target: "audit", host_id = %h, host = %e.map(|e| e.host.as_str()).unwrap_or(""),
                               against = %e.map(|e| format!("{} {}", e.against.kind, e.against.id)).unwrap_or_default(),
                               address = %e.map(|e| e.identity.as_str()).unwrap_or(""),
                               "zabbix sync: a host at an existing cluster's address is held for review; nothing about that cluster changed");
            }
        }
        let known_by_id: HashMap<&str, &zc::Known> = known.iter().map(|k| (k.id.as_str(), k)).collect();
        let found_name: HashMap<String, (String, String)> = found.iter()
            .map(|c| (c.hostid.clone(), (overlay::name(self.zbx_overlay.get(&c.hostid).as_ref(), &c.name), c.url.clone()))).collect();
        let jumps: Vec<(String, String, u16)> = self.tunnels.read().await.iter()
            .map(|(id, r)| (id.clone(), r.tunnel.spec.host.clone(), r.tunnel.spec.port)).collect();
        let jump_ids: std::collections::HashSet<String> = jumps.iter().map(|j| j.0.clone()).collect();
        let previous = self.zbx_sync.read().specs.clone();
        // ElasticPro's own credential for a Zabbix cluster: the one held for the config cluster an
        // administrator let it take over (`zbx_conflicts::lent_credential`: an Update, at the same
        // identity), else the config's shared one. Never because two addresses compare equal.
        // Both arrived from a browser that built them with authHeaderFor, so nothing here
        // re-derives a header.
        let (held_by_id, shared): (zc::HeldCredentials, Option<String>) = {
            let p = self.primed.read();
            (p.clusters.values().filter_map(|s| {
                s.auth_header.as_ref().filter(|a| !a.is_empty())
                    .map(|a| (s.id.clone(), (zc::trusted_identity(&s.url), a.clone())))
            }).collect(), p.shared_auth.clone())
        };
        let primed_ids: std::collections::HashSet<String> = self.primed.read().clusters.keys().cloned().collect();
        let kept_users: HashMap<String, Option<String>> = if hosted {
            self.cluster_secrets.list().into_iter().map(|l| (l.name, l.user)).collect()
        } else {
            HashMap::new()
        };
        let mut specs = HashMap::new();
        let mut view = Vec::new();
        let mut kinds = HashMap::new();
        let mut dests = HashMap::new();
        let mut own_cred = HashMap::new();
        let mut problems = 0;
        for c in found {
            // Held for review, or taken over by a host an administrator let in: not a cluster now.
            let (replaces, decision) = match resolved.fate.get(&c.hostid) {
                Some(zc::Fate::Held) | Some(zc::Fate::Replaced { .. }) => continue,
                Some(zc::Fate::Build { replaces, decision }) => (replaces.clone(), *decision),
                None => (None, None),
            };
            let id = c.id();
            if let Some(k) = c.kind.as_deref() {
                kinds.insert(id.clone(), k.to_string());
            }
            let ov = self.zbx_overlay.get(&c.hostid);
            // The host's technical name changed since the overlay last saw it: the credential kept
            // under the old id follows (still bound to the same destination). The core's alone.
            if ov.is_some() && self.role != crate::worker::Role::Worker && !dry {
                match self.zbx_overlay.seen(&c.hostid, &id, &c.host) {
                    Ok(Some(was)) => self.move_kept_credential(&was, &id),
                    Ok(None) => {}
                    Err(e) => tracing::warn!(cluster = %id, error = %e, "zabbix overlay: the host's new name was not recorded"),
                }
            }
            let ov = ov.as_ref();
            let mut notes: Vec<String> = vec![];
            // The route: Zabbix's, matched to one of ElasticPro's jump hosts — unless the overlay says.
            let mut via_notes: Vec<String> = vec![];
            let zabbix_via = match c.jump.as_deref() {
                Some(j) if jump_ids.contains(j) => Some(j.to_string()),
                Some(j) => { via_notes.push(format!("jump host {j:?} is not in ElasticPro's jump_hosts")); None }
                // Behind the Windows jump host Zabbix uses: the same host here, when there is one.
                None => match &c.jump_addr {
                    Some(a) => {
                        let found = crate::zabbix_api::match_jump(a, jumps.iter().map(|(i, h, p)| (i.as_str(), h.as_str(), *p)));
                        if found.is_none() {
                            via_notes.push(format!("behind jump host {}:{} (Zabbix goes through it over SSH); add it under jump_hosts to reach it from here", a.0, a.1));
                        }
                        found
                    }
                    None => None,
                },
            };
            let (via, via_note, via_set) = overlay::route(ov, zabbix_via.clone(), &jump_ids);
            if !via_set {
                notes.append(&mut via_notes);
            }
            notes.extend(via_note);
            let tls = overlay::tls(ov);
            let name = overlay::name(ov, &c.name);
            let enabled = overlay::enabled(ov);
            let dest = destination_of(&c.url, via.as_deref(), tls.as_deref());
            dests.insert(id.clone(), dest.clone());
            // A credential of its own typed in ElasticPro, for this destination: it wins.
            let own_key = crate::cluster_secrets::config_key(&id);
            let own = if hosted { self.cluster_secrets.header_at(&own_key, &dest) } else { None };
            // Kept for another destination — unless it is a primed config cluster's under the same id
            // (that cluster's own, at its own address, not this one's moved away).
            let own_elsewhere = own.is_none() && hosted && self.cluster_secrets.bound_of(&own_key).is_some()
                && !primed_ids.contains(&id);
            if own_elsewhere {
                notes.push("its own credential, set in ElasticPro, was kept for another address, route or certificate setting \
                            and is not sent here; Zabbix's is used until it is typed again".into());
            }
            let mut user_override: Option<String> = None;
            // With ElasticPro's credentials: a config cluster's own header at this address, not the shared one.
            let lent = zc::lent_credential(replaces.as_ref(), &c.url, &held_by_id).map(String::from);
            let per_address = opts.use_elasticpro_credentials && lent.is_some();
            let (credential, auth) = if let Some(h) = own {
                user_override = Some(kept_users.get(&own_key).cloned().flatten().unwrap_or_else(|| "(api key or token)".into()));
                ("elasticpro-own", Some(h))
            } else {
                let own_url = lent.clone().or_else(|| shared.clone());
                let (credential, secret) = if opts.use_elasticpro_credentials {
                    // The config says so: ElasticPro's credential, not Vault's. The header is
                    // taken as it is; there is no password to combine with a username.
                    if own_url.is_none() {
                        notes.push("ElasticPro has no credential for this cluster — add `credentials:` to the config, \
                                    or, for a config cluster at this address, choose Update for this host under Held for review".into());
                    }
                    ("elasticpro", None)
                } else { match &c.password {
                    PasswordRef::Vault(r) => match self.vault.read(r).await {
                        Ok(p) => ("vault", Some(p)),
                        Err(e) => { notes.push(format!("password: {e}")); ("vault", None) }
                    },
                    PasswordRef::Plain(p) => ("plain-macro", Some(p.clone())),
                    PasswordRef::SecretMacro => {
                        // Zabbix never returns a Secret macro; what the module handed over is used instead.
                        let (credential, held, note) = secret_macro_credential(&c, self.held_secret(&c.host, c.password_on_host));
                        if let Some(n) = note { notes.push(n); }
                        match held {
                            Some(h) => {
                                if !h.user.is_empty() { user_override = Some(h.user.clone()); }
                                (credential, Some(h.password))
                            }
                            None => (credential, None),
                        }
                    }
                    PasswordRef::Missing => ("none", None),
                } };
                let username = user_override.clone().unwrap_or_else(|| c.username.clone());
                let mut auth = if opts.use_elasticpro_credentials { own_url.clone() } else { secret.as_ref().map(|p| basic(&username, p)) };
                // The last good password carries on only through a Vault outage. ElasticPro's own
                // credential is local and definite: when it is gone, an admin removed it.
                // Never for "password not set": nobody gave the core one, so there is nothing to carry on.
                // Never to another destination: the address is Zabbix's, the route and certificates may be ElasticPro's.
                if auth.is_none() && credential != "none" && credential != "password-not-set" && !opts.use_elasticpro_credentials {
                    if let Some(old) = previous.get(&id).filter(|o| o.url == c.url && spec_destination(o) == dest) {
                        auth = old.auth_header.clone();
                        if auth.is_some() {
                            notes.push("using the last password that could be read".into());
                        }
                    }
                }
                (credential, auth)
            };
            let signs_in_own = overlay::signs_in_with_own(credential, per_address);
            own_cred.insert(id.clone(), signs_in_own);
            let usable = auth.is_some() || credential == "none";
            if enabled && (!usable || !notes.is_empty()) {
                problems += 1;
            }
            if !enabled {
                notes.push("switched off in ElasticPro: listed, not polled".into());
            }
            // Only a cluster the core can sign in to is polled and reachable. One whose
            // credential cannot be read stays in the listing below, with why — polling it
            // meant a 401 on every interval (69 an hour on one cluster), each one a failed
            // sign-in against the cluster's own account. One switched off in ElasticPro is
            // listed and not polled.
            if usable && enabled {
                specs.insert(id.clone(), ClusterSpec {
                    id: id.clone(), name: Some(name.clone()), url: c.url.clone(), auth_header: auth, via: via.clone(), tls: tls.clone(),
                    zabbix_groups: c.readers.clone(), log_index_pattern: None, time_field: None, delay_fields: None,
                    log_time_zone: overlay::log_time_zone(ov),
                    collection: overlay::collection(ov),
                });
            }
            let mut row = json!({
                "_id": id, "name": name, "url": c.url, "via": via, "source": "zabbix",
                "zabbixHost": c.host, "zabbixHostId": c.hostid, "client": c.client,
                "zabbixGroups": c.readers, "username": user_override.unwrap_or_else(|| c.username.clone()),
                "credential": credential, "credentialOk": usable, "notes": notes, "type": c.kind,
                "ownCredential": credential == "elasticpro-own", "ownCredentialMoved": own_elsewhere,
                // Its credential is its own (Zabbix's or ElasticPro's): only an admin changes its route.
                "credentialIsOwn": signs_in_own || own_elsewhere,
                // The address as the review compares it (zbx_conflicts::url_identity): the pages read it
                // from here rather than keep a definition of their own.
                "identity": zc::url_identity(&c.url),
            });
            if let Some(m) = row.as_object_mut() {
                m.extend(overlay::row_fields(ov, &c.name, zabbix_via.as_deref(), c.client.as_deref()));
                if let Some(d) = decision {
                    m.insert("review".into(), json!(d.as_str()));
                }
                // Let in by an administrator's **update**: the cluster it took over. A config-file one
                // the pages set aside; a Zabbix one is not built.
                if let Some(a) = replaces {
                    let (name, url) = match a.kind.as_str() {
                        "config" => known_by_id.get(a.id.as_str()).map(|k| (k.values["name"].clone(), k.values["url"].clone())),
                        _ => found_name.get(&a.host_id).map(|(n, u)| (json!(n), json!(u))),
                    }.unwrap_or((json!(a.id), Value::Null));
                    m.insert("replaces".into(), json!({ "kind": a.kind, "id": a.id, "hostId": a.host_id, "name": name, "url": url }));
                }
            }
            view.push(row);
        }
        view.sort_by(|a, b| a["name"].as_str().cmp(&b["name"].as_str()));
        ZbxBuilt { specs, view, kinds, dests, own_cred, problems, review: resolved.review }
    }

    /// Demote-only re-evaluation of every unpinned Zabbix account from the groups Zabbix lists
    /// now (`user.get`), with the same `RoleMap::resolve_claim` the sign-in uses. A role the
    /// live groups no longer justify is lowered at once — to the lower role, or to no access
    /// (`Account::no_access` without a pin) — and the person's sessions end. Nothing is ever
    /// raised here: a raise waits for the next signed sign-in, which is the only claim the core
    /// trusts upwards.
    ///
    /// Fails closed towards *no change*: when `user.get` is refused (a token without it: modules
    /// before 2.1.20), fails, answers nothing, or names none of the accounts this core knows, no
    /// role moves. A person the answer lists is judged on the groups it lists. A person it does
    /// not list depends on whether the list is **complete** — the token's own user is of the
    /// Super admin type (`token_user_is_super_admin`), the one type that sees every user:
    ///
    /// * complete: they are gone from Zabbix. Their sessions end and, unless pinned, they get no
    ///   access (not a pin; a deleted user cannot sign in again) — the last-admin guard still
    ///   applies and is logged;
    /// * partial, or not known to be complete: nothing is known about them. The role is kept,
    ///   they are listed as *unverifiable* (`Account::absent_syncs`), and at
    ///   `ABSENT_SYNCS_BEFORE_SIGN_OUT` consecutive absences their sessions end so the next
    ///   request needs a fresh signed sign-in.
    ///
    /// The groups themselves are judged only from a complete list: a token that is not a Super
    /// admin is answered `usrgrps: []` for users it may not see, and an empty group list is never
    /// evidence — a listed user with no groups is skipped (and said so), and an answer in which
    /// every listed user has none is unusable as a whole. Two Zabbix users whose names differ
    /// only in case fold to one account here (accounts compare names case-insensitively, Zabbix
    /// does not); such an account is not judged by whichever comes first — it is skipped.
    async fn lower_roles_at_sync(&self, zapi: &Zabbix, map: &zbx_sso::RoleMap, scope_by_group: bool) -> SyncRoles {
        let mut out = SyncRoles::default();
        let known: Vec<auth::Account> = self.users.list().into_iter()
            .filter(|a| a.source.as_deref() == Some(zbx_sso::SOURCE) && !a.disabled)
            .collect();
        if known.is_empty() {
            return out;
        }
        let users = match zapi.users().await {
            Ok(u) => u,
            Err(e) => {
                tracing::debug!(error = %e, "roles not re-checked at sync: Zabbix's users could not be listed");
                return out;
            }
        };
        let short = |a: &auth::Account| a.name.strip_suffix(zbx_sso::SUFFIX).unwrap_or(&a.name).to_string();
        let matching = |name: &str| users.iter().filter(|u| u.username.eq_ignore_ascii_case(name)).collect::<Vec<_>>();
        if users.is_empty() || !known.iter().any(|a| !matching(&short(a)).is_empty()) {
            // An empty or unfamiliar answer is not evidence that anybody lost a group.
            tracing::warn!(target: "audit", listed = users.len(), known = known.len(),
                           "roles not re-checked at sync: Zabbix's user list names none of the accounts this core knows");
            return out;
        }
        let mut listed: Vec<(&auth::Account, &crate::zabbix_api::ZbxUser)> = vec![];
        let mut absent: Vec<&auth::Account> = vec![];
        for a in &known {
            match matching(&short(a)).as_slice() {
                [] => absent.push(a),
                [u] => listed.push((a, u)),
                several => {
                    tracing::warn!(target: "audit", subject = %a.name, zabbix_users = ?several.iter().map(|u| u.username.as_str()).collect::<Vec<_>>(),
                                   "not judged at sync: more than one Zabbix user folds to this account (Zabbix user names are case-sensitive, accounts are not)");
                    out.ambiguous.push(short(a));
                }
            }
        }
        if !listed.is_empty() && listed.iter().all(|(_, u)| u.groups.is_empty()) {
            // A token that may not see the groups is answered none for everybody: not a list to act on.
            tracing::warn!(target: "audit", listed = listed.len(), "roles not re-checked at sync: Zabbix lists no group for anybody this core knows (a token that cannot read user groups?)");
            return out;
        }
        out.complete = match zapi.token_user_is_super_admin().await {
            Ok(c) => c,
            Err(e) => {
                tracing::debug!(error = %e, "the sync token's user type could not be read: the user list is taken as partial");
                false
            }
        };
        let now = auth::now();
        // Three passes, because the last-admin guard counts administrators as they stand: first
        // everybody the list names is confirmed (verified again), then everybody it does not
        // name is marked or deleted, and only then are the listed judged against the count —
        // else the order of the accounts could decide who is kept.
        for (a, _) in &listed {
            self.users.note_seen(&a.name);
        }
        for a in absent {
            let name = short(a);
            let old = a.zabbix.clone().unwrap_or_default();
            if !out.complete {
                match self.users.note_absent(&a.name) {
                    Ok(n) => {
                        tracing::warn!(target: "audit", subject = %a.name, absent_syncs = n,
                                       "not in Zabbix's user list, which is partial (the sync token is not a Super admin): role kept, unverified");
                        if n >= auth::ABSENT_SYNCS_BEFORE_SIGN_OUT {
                            self.sessions.end_all_for(&a.name);
                            tracing::warn!(target: "audit", subject = %a.name, absent_syncs = n, "sessions ended: unverified for too many syncs; a fresh signed sign-in is needed");
                        }
                        out.unverifiable.push(name);
                    }
                    Err(e) => tracing::warn!(subject = %a.name, error = %e, "absence not recorded"),
                }
                continue;
            }
            // Gone from a list that names everybody: deleted in Zabbix. The sessions go whatever
            // the pin says; the role, unless pinned, goes below (the last-admin guard first, with
            // the person still counted — then they are marked, so they count no more).
            self.sessions.end_all_for(&a.name);
            let facts = auth::ZabbixFacts { user_type: old.user_type, role: old.role, groups: vec![], at: now };
            let why = "not in Zabbix any more".to_string();
            self.apply_lowering(&mut out, a, &name, None, facts, why, false, None);
            // Marked gone after the guard above has had the person counted: from here on they
            // are no administrator, pinned or not (a deleted pinned admin must not be the one the
            // guards rely on).
            if let Err(e) = self.users.note_gone(&a.name) {
                tracing::warn!(subject = %a.name, error = %e, "absence not recorded");
            }
            if let Err(e) = self.users.note_absent(&a.name) {
                tracing::warn!(subject = %a.name, error = %e, "absence not recorded");
            }
            out.deleted.push(name);
        }
        if !out.complete {
            tracing::debug!("groups not judged at sync: the user list is partial (the sync token is not a Super admin)");
            return out;
        }
        for (a, u) in listed {
            let name = short(a);
            if u.groups.is_empty() {
                tracing::warn!(target: "audit", subject = %a.name, "not judged at sync: Zabbix lists no user group for them, which is never evidence");
                continue;
            }
            let old = a.zabbix.clone().unwrap_or_default();
            let facts = auth::ZabbixFacts {
                user_type: if u.user_type > 0 { u.user_type } else { old.user_type },
                role: u.role.clone().or(old.role), groups: u.groups.clone(), at: now,
            };
            let res = map.resolve_claim(facts.role.as_deref(), facts.user_type, &facts.groups);
            let why = match (&res.source, res.role) {
                (zbx_sso::Source::Group(g), _) => format!("the highest of their Zabbix user groups now gives {} ({g})", res.role.map(Role::as_str).unwrap_or("none")),
                (zbx_sso::Source::ZabbixRole, Some(r)) => format!("in none of the mapped user groups; their Zabbix role gives {}", r.as_str()),
                (zbx_sso::Source::ZabbixRole, None) => "in none of the mapped user groups, and their Zabbix role gives no role".to_string(),
                (zbx_sso::Source::Unmapped, _) => "in none of the mapped user groups, and the map gives those users no access".to_string(),
            };
            // The scope follows the live groups as a sign-in's would, for the role they end with.
            // A pin covers the role only: a pinned person's role is not moved, but which clusters
            // they see is still what their Zabbix groups say now — a pinned user removed from a
            // group loses its clusters. A pinned admin's scope is None whatever the groups say
            // (scope_for), so an administrator is never narrowed.
            let names: Vec<String> = u.groups.iter().map(|g| g.name.clone()).collect();
            let ends_with = if a.role_pinned { a.role } else { res.role.map_or(a.role, |t| t.min(a.role)) };
            let scope = Some(zbx_sso::scope_for(ends_with, &names, scope_by_group));
            self.apply_lowering(&mut out, a, &name, res.role, facts, why, true, scope);
        }
        out
    }

    /// One account's lowering at a sync (`UserStore::lower_at_sync`), with the sessions, the
    /// audit line and the sync's record that go with it.
    #[allow(clippy::too_many_arguments)]
    fn apply_lowering(&self, out: &mut SyncRoles, a: &auth::Account, name: &str, target: Option<Role>, facts: auth::ZabbixFacts, why: String,
                      confirmed: bool, scope: Option<Option<Vec<String>>>) {
        match self.users.lower_at_sync(&a.name, target, facts, why.clone(), confirmed, scope.clone()) {
            Ok(auth::SyncOutcome { change: Some(change), .. }) => {
                self.sessions.end_all_for(&a.name);
                tracing::warn!(target: "audit", user = "zabbix-sync", subject = %a.name, from = %change.from, to = %change.to, why = %why, "role lowered at sync");
                let mut v = change.to_json();
                v["account"] = json!(a.name);
                v["username"] = json!(name);
                out.changes.push(v);
            }
            // Nothing lowered: the open sessions still take the live scope, as after a sign-in —
            // with the role and scope the account holds now (read under the store's lock), never
            // the snapshot this pass started from, which could re-raise a role changed meanwhile.
            Ok(auth::SyncOutcome { change: None, role, scope: now_scope, no_access }) => {
                if scope.is_some() && !no_access {
                    self.sessions.refresh_for(&a.name, role, now_scope);
                }
            }
            Err(auth::AuthError::LastAdmin) => {
                tracing::warn!(target: "audit", subject = %a.name, why = %why, "role kept at sync: the last administrator able to sign in");
            }
            Err(e) => tracing::warn!(subject = %a.name, error = %e, "role not re-checked at sync"),
        }
    }

    /// `zabbix.createHosts`: one Zabbix host per config cluster that Zabbix does not have.
    ///
    /// The password goes to Vault and the host only ever carries a reference to it. The
    /// cluster's `zabbixGroups` are granted read on its client group, so the people who
    /// could see it before it moved to Zabbix still can — Zabbix wins from the next sync,
    /// and it decides by those permissions.
    ///
    /// Returns one line per cluster considered: "created …", or why not.
    /// The primed config clusters Zabbix has no host at the address of — what `createHosts` makes
    /// hosts for, and what a dry run says it would.
    fn provision_candidates(&self, in_zabbix: &[crate::zabbix_api::ZbxCluster]) -> Vec<ClusterSpec> {
        // Which addresses Zabbix has: the identity, else the text as the earlier rule compared it.
        let key = |u: &str| crate::zbx_conflicts::url_identity(u).unwrap_or_else(|| crate::zbx_conflicts::legacy_key(u));
        let have: std::collections::HashSet<String> = in_zabbix.iter().map(|c| key(&c.url)).collect();
        let mut out: Vec<ClusterSpec> = self.primed.read().clusters.values()
            .filter(|s| !s.id.starts_with("zbx-") && !have.contains(&key(&s.url))).cloned().collect();
        out.sort_by(|a, b| a.id.cmp(&b.id));
        out
    }

    async fn provision_hosts(&self, in_zabbix: &[crate::zabbix_api::ZbxCluster], opts: &ZbxOptions) -> Vec<String> {
        use crate::zabbix_api::{slug, split_url, technical_name, NewHost};
        let candidates = self.provision_candidates(in_zabbix);
        if candidates.is_empty() {
            return vec![];
        }
        if !self.zbx_writer.configured() {
            return vec!["createHosts is on, but no Zabbix write token is configured (ELASTICPRO_ZABBIX_API_WRITE_TOKEN_FILE)".into()];
        }
        let mut out = vec![];
        let cluster_tpl = match self.zbx_writer.template_id(self.zbx_api().template()).await {
            Ok(Some(t)) => t,
            Ok(None) => return vec![format!("createHosts: no template named {:?} in Zabbix", self.zbx_api().template())],
            Err(e) => return vec![format!("createHosts: {e}")],
        };
        // ElasticPro's own two templates, when Zabbix has them: the client plan, and the
        // alert rules Zabbix raises as problems — so a created host alarms like any other.
        let mut own_tpls = vec![];
        for (var, default) in [("ELASTICPRO_ZABBIX_PLAN_TEMPLATE", "ElasticPro client plan"),
                               ("ELASTICPRO_ZABBIX_ALERT_TEMPLATE", "ElasticPro alerts")] {
            if let Ok(Some(t)) = self.zbx_writer.template_id(&std::env::var(var).unwrap_or_else(|_| default.into())).await {
                own_tpls.push(t);
            }
        }
        let cluster_group = match self.zbx_writer.ensure_group(&opts.host_group).await {
            Ok(g) => g,
            Err(e) => return vec![format!("createHosts: {e}")],
        };
        for s in candidates {
            let name = s.name.clone().unwrap_or_else(|| s.id.clone());
            let host = technical_name(&name);
            let Some((scheme, es_host, port)) = split_url(&s.url) else {
                out.push(format!("{name}: {} is not an http(s) address", s.url));
                continue;
            };
            match self.zbx_writer.host_exists(&host).await {
                Ok(true) => {
                    out.push(format!("{name}: a Zabbix host named {host:?} exists but does not carry the cluster template — link it there"));
                    continue;
                }
                Err(e) => { out.push(format!("{name}: {e}")); continue; }
                Ok(false) => {}
            }
            // Only a username and password can become Zabbix macros; an API key or a bearer
            // token has no place in the template, so the host is created without one.
            let basic = s.auth_header.as_deref().and_then(|h| h.strip_prefix("Basic ")).and_then(|b| {
                use base64::Engine as _;
                base64::engine::general_purpose::STANDARD.decode(b).ok()
            }).and_then(|b| String::from_utf8(b).ok()).and_then(|up| up.split_once(':').map(|(u, p)| (u.to_string(), p.to_string())));
            let mut note = String::new();
            let password_ref = match (&basic, self.vault_writer.configured()) {
                (Some((u, p)), true) => {
                    let path = format!("secret/elasticpro/{}", slug(&name));
                    match self.vault_writer.write(&path, json!({ "username": u, "password": p })).await {
                        Ok(()) => Some(format!("{path}:password")),
                        Err(e) => { note = format!(" (password not stored: {e})"); None }
                    }
                }
                (Some(_), false) => { note = " (no Vault writer configured, so no password macro)".into(); None }
                (None, _) => { note = " (its credential is not a username and password, so no password macro)".into(); None }
            };
            let client_group = match self.zbx_writer.ensure_group(&name).await {
                Ok(g) => g,
                Err(e) => { out.push(format!("{name}: {e}")); continue; }
            };
            let new = NewHost {
                host: host.clone(), name: name.clone(), scheme, es_host, port,
                username: basic.as_ref().map(|(u, _)| u.clone()), password_ref, client: name.clone(),
                group_ids: vec![cluster_group.clone(), client_group.clone()],
                template_ids: std::iter::once(cluster_tpl.clone()).chain(own_tpls.iter().cloned()).collect(),
            };
            match self.zbx_writer.create_host(&new).await {
                Ok(id) => {
                    for g in &s.zabbix_groups {
                        let _ = self.zbx_writer.grant_read(g, &client_group).await;
                    }
                    tracing::info!(target: "audit", cluster = %name, hostid = %id, "zabbix host created from the config");
                    // The host is at this cluster's address on purpose: it takes the cluster over, as
                    // createHosts asks — recorded as that decision, not held for review.
                    if let Err(e) = self.zbx_conflicts.preapprove(&id, &host, &crate::zbx_conflicts::url_identity(&s.url).unwrap_or_default(), &s.id, auth::now()) {
                        tracing::warn!(cluster = %name, error = %e, "createHosts: the decision for the new host was not recorded; it is held for review");
                    }
                    out.push(format!("created {host:?} for {name}{note}"));
                }
                Err(e) => out.push(format!("{name}: {e}")),
            }
        }
        out
    }

    /// What Zabbix last measured for one Zabbix cluster: `{key: {value, clock}}`, cached for
    /// thirty seconds per host so a page refresh in every open tab is one Zabbix call.
    /// The gate has already checked the caller may see this cluster.
    async fn zabbix_metrics(self: &Arc<Self>, msg: &Value) -> Value {
        let id = msg.get("clusterId").and_then(|v| v.as_str()).unwrap_or("");
        let keys: Vec<String> = msg.get("keys").and_then(|v| v.as_array()).into_iter().flatten()
            .filter_map(|k| k.as_str().map(String::from)).collect();
        let hostid = self.zbx_sync.read().view.iter()
            .find(|v| v["_id"].as_str() == Some(id)).and_then(|v| v["zabbixHostId"].as_str().map(String::from));
        let Some(hostid) = hostid else {
            return json!({ "ok": false, "kind": "not_zabbix", "message": format!("{id:?} is not a Zabbix cluster") });
        };
        let cache_key = format!("{hostid}|{}", keys.join(","));
        if let Some((at, v)) = self.zbx_metrics_cache.lock().get(&cache_key) {
            if at.elapsed() < std::time::Duration::from_secs(30) {
                return json!({ "ok": true, "items": v, "now": auth::now(), "cached": true });
            }
        }
        // One Zabbix call per host and key set at a time: every tab that asks while it is on
        // its way waits for the same answer (and the call itself waits for one of
        // ZABBIX_CONCURRENCY slots).
        let mut rx = {
            let mut f = self.zbx_metrics_flights.lock();
            match f.get(&cache_key) {
                Some(rx) => rx.clone(),
                None => {
                    let (tx, rx) = tokio::sync::watch::channel(None);
                    f.insert(cache_key.clone(), rx.clone());
                    let (core, api, k) = (self.clone(), self.zbx_api(), cache_key.clone());
                    tokio::spawn(async move {
                        let v = match api.latest(&hostid, &keys).await {
                            Ok(v) => {
                                let mut c = core.zbx_metrics_cache.lock();
                                c.retain(|_, (at, _)| at.elapsed() < std::time::Duration::from_secs(120));
                                c.insert(k.clone(), (std::time::Instant::now(), v.clone()));
                                json!({ "ok": true, "items": v })
                            }
                            Err(e) => json!({ "ok": false, "kind": "zabbix_error", "message": e }),
                        };
                        tx.send_replace(Some(v));
                        core.zbx_metrics_flights.lock().remove(&k);
                    });
                    rx
                }
            }
        };
        let got = rx.wait_for(|v| v.is_some()).await.ok().and_then(|v| v.clone());
        match got {
            Some(mut v) => {
                if v["ok"] == json!(true) {
                    v["now"] = json!(auth::now());
                }
                v
            }
            None => json!({ "ok": false, "kind": "zabbix_error", "message": "the Zabbix call this was waiting on went away" }),
        }
    }

    /// The Zabbix clusters this caller may see, with nothing secret in them.
    fn zabbix_clusters(&self, caller: Option<&Caller>) -> Value {
        let z = self.zbx_sync.read();
        let admin = caller.is_none_or(|c| c.role >= Role::Admin);
        let reviewer = admin && !caller.is_some_and(Caller::limited);
        let clusters: Vec<Value> = z.view.iter().filter(|v| {
            let groups: Vec<String> = v["zabbixGroups"].as_array().into_iter().flatten()
                .filter_map(|g| g.as_str().map(String::from)).collect();
            let id = v.get("_id").and_then(Value::as_str).unwrap_or("");
            caller.is_none_or(|c| c.sees_cluster(id, &groups))
        }).map(|v| {
            let mut v = v.clone();
            // Which Zabbix groups can see a cluster, and why its credential failed, are an
            // administrator's business.
            if !admin {
                if let Some(m) = v.as_object_mut() {
                    m.remove("zabbixGroups");
                    m.remove("notes");
                    m.remove("username");
                }
            }
            v
        }).collect();
        let mut out = json!({
            "ok": true, "vault": self.vault.configured(),
            "useElasticProCredentials": z.options.use_elasticpro_credentials,
            "createHosts": z.options.create_hosts,
            "canCreateHosts": self.zbx_writer.configured(),
            "provisioned": if admin { json!(z.provisioned) } else { json!([]) },
            "roleChanges": if admin { json!(z.role_changes) } else { json!([]) },
            "userListComplete": z.user_list_complete,
            "unverifiable": if admin { json!(z.unverifiable) } else { json!([]) },
            "clusters": clusters,
            "skipped": if admin { json!(z.skipped) } else { json!([]) },
            "templates": if admin { json!(z.templates) } else { json!([]) },
            // Hosts held for review (zbx_conflicts): an administrator's of the whole fleet — they name
            // hosts and addresses whatever the caller's scope — so not for one limited to some.
            "held": if reviewer { json!(z.held) } else { json!([]) },
            "reviewNeeded": if reviewer { z.held.iter().filter(|e| e["state"] != json!("decided")).count() } else { 0 },
        });
        drop(z);
        // Whether the list could be read: the one definition FLEET_STATE carries too.
        if let (Some(o), Value::Object(s)) = (out.as_object_mut(), self.zabbix_list_state(caller)) {
            o.extend(s);
        }
        out
    }

    /// `ZABBIX_CONFLICT_DECIDE {hostId, decision: "skip"|"update"|"keepBoth", fingerprint}` (admin, not
    /// limited, hosted): an administrator's decision on a Zabbix host held because it is at the
    /// address of a cluster that exists already (`zbx_conflicts`). Made on the values the review
    /// showed (`fingerprint`); applied at once from the last sync's reading, without asking Zabbix,
    /// and kept for every later sync until Zabbix's values for the host change. Zabbix is never
    /// written to, nor the config file.
    async fn zabbix_conflict_decide(self: &Arc<Self>, msg: &Value, caller: Option<&Caller>) -> Value {
        if self.edition != Edition::Hosted {
            return json!({ "ok": false, "kind": "not_available", "message": "clusters come from Zabbix only in the hosted build" });
        }
        let who = caller.map(|c| c.name.as_str()).unwrap_or("-");
        let refused = |kind: &str, message: String| {
            tracing::warn!(target: "audit", user = %who, kind, reason = %message, "zabbix conflict decision refused");
            json!({ "ok": false, "kind": kind, "message": message })
        };
        if caller.is_some_and(Caller::limited) {
            return refused("forbidden", "a conflict concerns the whole fleet: an administrator limited to some clusters cannot decide it".into());
        }
        let Some(host_id) = msg.get("hostId").and_then(Value::as_str).map(str::trim).filter(|h| !h.is_empty()) else {
            return refused("bad_message", "say which Zabbix host (hostId)".into());
        };
        let Some(decision) = msg.get("decision").and_then(Value::as_str).and_then(crate::zbx_conflicts::Decision::parse) else {
            return refused("bad_message", "decision: skip, update or keepBoth".into());
        };
        let Some(seen) = msg.get("fingerprint").and_then(Value::as_str).filter(|f| !f.trim().is_empty()) else {
            return refused("bad_message", "fingerprint: the values the review showed".into());
        };
        let (entry, others) = {
            let z = self.zbx_sync.read();
            (z.held.iter().find(|e| e["hostId"].as_str() == Some(host_id)).cloned(), z.held.clone())
        };
        let Some(entry) = entry else {
            return refused("not_found", format!("the last Zabbix sync holds no host {host_id:?} for review"));
        };
        if decision == crate::zbx_conflicts::Decision::Update {
            let taken = others.iter().find(|o| o["hostId"].as_str() != Some(host_id) && o["decision"] == json!("update")
                && o["existing"]["kind"] == entry["existing"]["kind"] && o["existing"]["id"] == entry["existing"]["id"]);
            if let Some(o) = taken {
                return refused("already_updated", format!("the Zabbix host {} already took that cluster over: skip this one, keep both, or change that decision first",
                                                          o["host"].as_str().unwrap_or("")));
            }
        }
        let was = entry["decision"].clone();
        let by = self.saver_name(caller);
        let kept = match self.zbx_conflicts.decide(host_id, decision, seen, &by, auth::now()) {
            Ok(k) => k,
            Err(r) => return refused(r.kind, r.message),
        };
        tracing::info!(target: "audit", user = %who, host_id = %host_id, host = %kept.host, decision = decision.as_str(),
                       previous = %was, against = %format!("{} {}", kept.against.kind, kept.against.id), address = %kept.identity,
                       "zabbix conflict decided");
        self.zabbix_rebuild().await;
        let after = self.zbx_sync.read().held.iter().find(|e| e["hostId"].as_str() == Some(host_id)).cloned().unwrap_or(Value::Null);
        json!({ "ok": true, "hostId": host_id, "decision": decision.as_str(), "entry": after })
    }

    /// `ZABBIX_SYNC_PREVIEW` (admin, not limited): what a sync would do now — the clusters it would
    /// add, change and remove, the hosts it would hold for review, the hosts `createHosts` would
    /// make — without doing any of it. Zabbix (and Vault) are read; nothing is written anywhere:
    /// not the cluster list, not the review record, not an overlay, not Zabbix, and no run is
    /// recorded.
    async fn zabbix_sync_preview(self: &Arc<Self>, caller: Option<&Caller>) -> Value {
        if caller.is_some_and(Caller::limited) {
            return json!({ "ok": false, "kind": "forbidden", "message": "a sync concerns the whole fleet: an administrator limited to some clusters cannot preview it" });
        }
        let zapi = self.zbx_api();
        if !zapi.configured() {
            return json!({ "ok": false, "kind": "not_configured", "message": "the Zabbix API is not configured" });
        }
        let opts = self.zbx_options().await;
        let (found, skipped, _) = match zapi.clusters().await {
            Ok(x) => x,
            Err(e) => return json!({ "ok": false, "kind": "zabbix_error", "message": e }),
        };
        let would_create: Vec<Value> = if opts.create_hosts && self.role != crate::worker::Role::Worker {
            self.provision_candidates(&found).iter().map(|s| json!({ "id": s.id, "name": s.name.clone().unwrap_or_else(|| s.id.clone()),
                                                                   "url": crate::zbx_conflicts::without_credential(&s.url) })).collect()
        } else {
            vec![]
        };
        let built = {
            let _one = self.zbx_build.lock().await;
            self.zabbix_assemble(found, &opts, true).await
        };
        let now: Vec<Value> = self.zbx_sync.read().view.clone();
        let by_host = |list: &[Value]| -> HashMap<String, Value> {
            list.iter().filter_map(|v| v["zabbixHostId"].as_str().map(|h| (h.to_string(), v.clone()))).collect()
        };
        let (before, after) = (by_host(&now), by_host(&built.view));
        let brief = |v: &Value| json!({ "hostId": v["zabbixHostId"], "id": v["_id"], "name": v["name"], "url": v["url"], "host": v["zabbixHost"] });
        let add: Vec<Value> = built.view.iter().filter(|v| v["zabbixHostId"].as_str().is_some_and(|h| !before.contains_key(h))).map(brief).collect();
        let remove: Vec<Value> = now.iter().filter(|v| v["zabbixHostId"].as_str().is_some_and(|h| !after.contains_key(h))).map(brief).collect();
        let mut change = vec![];
        let mut unchanged = 0;
        for v in &built.view {
            let Some(old) = v["zabbixHostId"].as_str().and_then(|h| before.get(h)) else { continue };
            let fields: Vec<Value> = ["name", "url", "via", "tls", "enabled", "client", "credential", "credentialOk", "zabbixGroups", "replaces"].iter()
                .filter(|k| old.get(**k).unwrap_or(&Value::Null) != v.get(**k).unwrap_or(&Value::Null))
                .map(|k| json!({ "field": k, "from": old.get(*k).cloned().unwrap_or(Value::Null), "to": v.get(*k).cloned().unwrap_or(Value::Null) }))
                .collect();
            if fields.is_empty() {
                unchanged += 1;
            } else {
                change.push(json!({ "hostId": v["zabbixHostId"], "id": v["_id"], "name": v["name"], "fields": fields }));
            }
        }
        let hold: Vec<Value> = built.review.iter().filter(|e| e["decision"].is_null() || e["decision"] == json!("skip") || e["state"] == json!("changed"))
            .cloned().collect();
        json!({ "ok": true, "dryRun": true, "at": auth::now(), "lastSync": self.zbx_sync.read().last_ok,
                "add": add, "change": change, "remove": remove, "hold": hold, "unchanged": unchanged,
                "skipped": skipped, "wouldCreate": would_create, "clusters": built.view.len(), "inUse": built.specs.len() })
    }

    pub fn start_delay_sink(self: &Arc<Self>) {
        if !self.edition.schedules() {
            return;
        }
        let core = self.clone();
        tokio::spawn(async move {
            let mut ticker = tokio::time::interval(std::time::Duration::from_secs(60));
            ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
            loop {
                ticker.tick().await;
                core.delay_sink_tick().await;
            }
        });
        tracing::info!(target: "audit", "delay sink: timer started");
    }

    /// One minute's worth of deciding whether to run (0.3.103: wall-clock slots,
    /// `delay_sink::Schedule`). A slot is run once, by the first tick that may: none while a run
    /// is still going (it waits for that run, it is not lost), none while paused. Between slots,
    /// the clusters a run could not read are read again on their own.
    async fn delay_sink_tick(self: &Arc<Self>) {
        let now = delay_sink::now_ms();
        let (enabled, every) = {
            let s = self.delay_sink.read();
            (s.config.enabled, s.config.every_hours)
        };
        if !enabled {
            return;
        }
        self.delay_sink_refresh_next_due();
        // Paused, or its automatic runs off (docs/JOBS.md): the timer does not start it.
        if self.jobs.held(crate::jobs::LOGDELAY_MEASURE).is_some() {
            return;
        }
        // A run going (a slot that overran, a person's run): the slot waits for it.
        if self.jobs.running(crate::jobs::LOGDELAY_MEASURE).is_some() {
            return;
        }
        let local = crate::volume::schedule::local_now();
        let slot = crate::volume::schedule::local_to_ms(delay_sink::slot_start(local, every)).unwrap_or(now);
        if self.delay_sink.read().state.schedule.due(slot).is_none() {
            self.delay_sink_retry(now).await;
            return;
        }
        // The first run since the core started waits for the cluster list: Zabbix's clusters are
        // read in the first seconds, and a run before that measured none of them and left them
        // for the next interval.
        let (first, named) = {
            let s = self.delay_sink.read();
            (s.state.last_run_at.is_none(), s.config.clusters.clone())
        };
        if first {
            let partial = self.zabbix_list_pending() || named.iter().any(|id| self.spec_for(id).is_none());
            let since = *self.delay_sink.write().state.list_wait_since.get_or_insert(now);
            if delay_sink::wait_for_list(partial, since, now) {
                return;
            }
        }
        self.run_delay_sink(crate::jobs::Trigger::Timer, delay_sink::MeasureScope::default()).await;
    }

    /// The scheduled measurement's next start as the pages show it (`nextDueAt`), from the
    /// schedule as it stands.
    pub(crate) fn delay_sink_refresh_next_due(&self) {
        let now = delay_sink::now_ms();
        let mut s = self.delay_sink.write();
        let (enabled, every) = (s.config.enabled, s.config.every_hours);
        s.state.next_due_at = enabled.then(|| s.state.schedule.next_due(crate::volume::schedule::local_now(), now, every, &crate::volume::schedule::local_to_ms));
    }

    /// Keep the schedule's state on disk (hosted). A write that fails is logged: the schedule
    /// still runs from memory, and at worst a restart runs the current slot again.
    fn delay_sink_save_schedule(&self) {
        let Some(path) = schedule_path(self.data_dir.as_deref(), self.edition) else { return };
        let body = serde_json::to_vec_pretty(&self.delay_sink.read().state.schedule).unwrap_or_default();
        if let Err(e) = crate::volume::store::write_atomic(&path, &body) {
            tracing::warn!(error = %e, "delay sink: the schedule's state could not be kept");
        }
    }

    /// The clusters the last scheduled run could not read, read again on their own
    /// (`delay_sink::cluster_retry_waits_ms`: 5, 30 and 90 min by default) instead
    /// of at the next slot. What fails them all waits for the next slot. Only while armed, with nothing
    /// in the way — the same asks as the run itself.
    async fn delay_sink_retry(self: &Arc<Self>, now: i64) {
        let due = self.delay_sink.read().state.schedule.retries_due(now);
        if due.is_empty() || self.delay_sink_halt().is_some() {
            return;
        }
        // Still measured: the config may have changed since.
        let targets = self.delay_sink_targets(&self.delay_sink.read().config.clone());
        let ids: Vec<String> = due.iter().map(|(id, _)| id.clone()).filter(|id| targets.contains(id)).collect();
        if ids.is_empty() {
            let mut s = self.delay_sink.write();
            s.state.schedule.retries.retain(|r| !due.iter().any(|(id, _)| *id == r.id));
            drop(s);
            self.delay_sink_save_schedule();
            return;
        }
        let scope = delay_sink::MeasureScope { clusters: Some(ids), retry: true, ..Default::default() };
        self.run_delay_sink(crate::jobs::Trigger::Timer, scope).await;
    }

    /// What to show an admin as standing in the way, if anything.
    ///
    /// Only meaningful for a schedule that is armed. A disarmed job is not blocked from
    /// running — nobody asked it to — and saying "cannot run right now" about something
    /// switched off puts a warning on a fresh install before anyone has touched it.
    fn delay_sink_blocker(&self, cfg: &SinkConfig) -> Option<SinkNote> {
        if !cfg.enabled {
            return None;
        }
        self.delay_sink_refusal(cfg)
    }

    /// Why a run cannot happen now, if it cannot. Each answer names the thing a person
    /// would have to change, because these are read off a settings page.
    ///
    /// Unlike `delay_sink_blocker` this applies to a disarmed config too: pressing "Run
    /// now" is asking for a run, and a run with no destination still has nowhere to go.
    /// Why the timer's paced run must end before its next cluster (jobs::spread): disarmed, the
    /// emergency stop, or a refusal that came up since it began. Read from the live config, not
    /// the run's copy. Worded as who stopped it (`Outcome::cancelled` says "cancelled by …").
    fn delay_sink_halt(&self) -> Option<String> {
        let live = self.delay_sink.read().config.clone();
        if !live.enabled {
            return Some("the admin switch (the measurement was disarmed while the run waited)".into());
        }
        if self.volume_stopped() {
            return Some("the emergency stop".into());
        }
        self.delay_sink_refusal(&live).map(|n| format!("a refusal that came up while the run waited ({})", n.text()))
    }

    /// A person refused as "already running" while the timer's run spreads its clusters is told
    /// for about how long (the pacing lasts up to 10 min: jobs::spread::measure_spread_ms).
    pub(crate) fn delay_sink_busy(&self, mut v: Value) -> Value {
        let now = delay_sink::now_ms();
        let until = self.delay_sink.read().state.pacing_until.filter(|u| *u > now);
        if let (Some(u), Some(m)) = (until, v["message"].as_str().map(String::from)) {
            let min = (u - now + 59_999) / 60_000;
            v["message"] = json!(format!("{m} — the scheduled run is measuring its clusters, a few at a time; its last one starts in about {min} min"));
            v["pacingUntil"] = json!(u);
        }
        v
    }

    fn delay_sink_refusal(&self, cfg: &SinkConfig) -> Option<SinkNote> {
        if let Some(r) = cfg.refusal() {
            return Some(SinkNote::general(r));
        }
        // Zabbix hosts count: they are clusters the core can reach (all_specs), primed or not.
        if self.all_specs().is_empty() {
            return Some(SinkNote::general(
                "nothing is primed: the core has no cluster credentials until somebody opens the app",
            ));
        }
        let p = self.primed.read();
        // The built-in store: the server's own files, nothing written to any cluster.
        if cfg.destination == delay_sink::Destination::Builtin {
            return self.logdelay_store().is_none().then(|| SinkNote::general("no data directory: the built-in store needs one"));
        }
        // To the history store: its own two gates, never the monitored clusters' readOnly.
        if cfg.destination == delay_sink::Destination::History {
            let (y, m, _) = delay_sink::month_and_hour_bucket(delay_sink::now_ms());
            return self.history_delay_index(y, m).err()
                .map(|e| SinkNote::write(None, None, format!("the history store cannot take the measurements: {e}")));
        }
        if self.spec_for(&cfg.sink_cluster_id).is_none() {
            // About the sink cluster, as it was named when this was decided.
            let sink = cfg.sink_cluster_id.as_str();
            return Some(SinkNote::write(Some(sink), Some(sink), "the sink cluster is not one of the primed clusters"));
        }
        // The session unlock is never persisted and no background task may hold it, so
        // the only gate left is the config's own. See guard.rs.
        if crate::guard::Writes::decide(p.read_only, false, true) == crate::guard::Writes::Blocked {
            return Some(SinkNote::general(
                "the config is read-only: set readOnly to false to let measurements be written",
            ));
        }
        None
    }

    /// Which primed clusters this run measures.
    pub(crate) fn delay_sink_targets(&self, cfg: &SinkConfig) -> Vec<String> {
        // Every cluster the core can reach, Zabbix hosts included (delay_sink::SinkConfig::targets).
        let known: Vec<String> = self.all_specs().into_iter().map(|s| s.id).collect();
        cfg.targets(&known)
    }

    /// One run of the scheduled measurement, recorded in the run log (docs/JOBS.md): one at a
    /// time, so a "Run now" pressed while the timer's run goes answers `already_running` with
    /// that run's id instead of measuring (and writing) the same hour twice at once. `scope`
    /// narrows it to some clusters or one device (*Fetch now*); the query is the same.
    pub(crate) async fn run_delay_sink(self: &Arc<Self>, trigger: crate::jobs::Trigger, scope: delay_sink::MeasureScope) -> SinkRun {
        // Fetch now of clusters whose log delay is switched off (Edit cluster › Collection): refused,
        // nothing begun — the page says it is switched off, and where.
        if let Some(ids) = scope.clusters.as_ref().filter(|ids| !ids.is_empty()) {
            if ids.iter().all(|id| !self.collection_for(id).on(crate::collection::Switch::LogDelay)) {
                let message = crate::collection::off_text(crate::collection::Switch::LogDelay);
                return SinkRun { body: json!({ "ok": false, "kind": "switched_off", "message": message }), skipped: None, error: None };
            }
        }
        let paced = matches!(trigger, crate::jobs::Trigger::Timer) && scope.is_full();
        let run = match self.jobs.begin(crate::jobs::LOGDELAY_MEASURE, trigger, vec![], crate::fleet::now_ms()) {
            Ok(r) => r,
            Err(busy) => return SinkRun { body: self.delay_sink_busy(busy.answer("the scheduled log delay measurement")), skipped: None, error: None },
        };
        if !scope.is_full() {
            run.scope(scope.to_json());
        }
        // A job of the core: its requests in a lane fixed at its maximum (docs/JOBS.md "Governor").
        let (out, clusters) =
            self.governed(run.id(), crate::jobs::LOGDELAY_MEASURE, self.measure_delay_sink(&scope, Some(&run), paced)).await;
        run.clusters(&clusters);
        let note_ids = |n: &SinkNote| n.cluster_id.iter().chain(n.sink_id.iter()).cloned().collect::<Vec<String>>();
        let mut note = out.body.get("note").and_then(Value::as_str).map(String::from);
        let num = |k: &str| out.body[k].as_u64().unwrap_or(0) as usize;
        // Some clusters unreadable, the rest measured and written: a run that worked, with the
        // clusters it could not read named — not Failed (0.3.80; delay_sink::backs_off).
        let partial = out.body["ok"] != json!(true) && out.skipped.is_none()
            && !delay_sink::backs_off(num("measured"), num("failed"), num("writeFailed"));
        if partial {
            // A count, no names: the run is listed to every user, and which clusters failed is
            // per-cluster detail (the run's error is narrowed by its clusters like any run's).
            let n = out.body["failedClusters"].as_array().map_or(0, Vec::len);
            let said = format!("{n} of {} cluster(s) not measured — the rest were", num("clusters"));
            note = Some(match note { Some(n) => format!("{n}; {said}"), None => said });
            if let Some(n) = &out.error {
                run.clusters(&note_ids(n));
            }
        }
        let outcome = if let Some(by) = run.cancel_asked() {
            crate::jobs::Outcome::cancelled(&by, out.body["measured"].as_u64())
        } else if let Some(by) = out.body["halted"].as_str() {
            // Ended before its next cluster by a disarm, the stop or a refusal: as a cancel ends.
            crate::jobs::Outcome::cancelled(by, out.body["measured"].as_u64())
        } else if let Some(n) = &out.skipped {
            run.clusters(&note_ids(n));
            crate::jobs::Outcome::skipped(n.text())
        } else if out.body["ok"] == json!(true) || partial {
            crate::jobs::Outcome::completed(out.body["measured"].as_u64())
        } else {
            if let Some(n) = &out.error {
                run.clusters(&note_ids(n));
            }
            crate::jobs::Outcome::failed(out.error.as_ref().map(SinkNote::text).unwrap_or_else(|| "the run failed".into()),
                                         out.body["measured"].as_u64())
        };
        // A retry setting with entries left out: said on every run, so it is seen (0.3.106).
        let warn = delay_sink::cluster_retry_warnings();
        if !warn.is_empty() {
            let w = format!("warning: {}", warn.join(" "));
            note = Some(match note { Some(n) => format!("{n}; {w}"), None => w });
        }
        run.end(outcome.with_note(note));
        out
    }

    /// Measure every target once and ship the result. Also the body of the admin's
    /// "run it now" button, which is why it does not look at the schedule itself. Returns the
    /// clusters it measured and wrote to, for the run log. A scoped run (*Fetch now*) measures
    /// the clusters it names (primed ones) or one device, by the same query, and leaves the
    /// schedule's state alone.
    /// `paced`: the timer's own full run, whose clusters start in `jobs::spread` order, spread
    /// over the first part of the interval (`spread::measure_spread_ms`); a person's run, and a
    /// Fetch now, read at once.
    async fn measure_delay_sink(self: &Arc<Self>, scope: &delay_sink::MeasureScope, run: Option<&crate::jobs::Run>, paced: bool) -> (SinkRun, Vec<String>) {
        let cfg = self.delay_sink.read().config.clone();
        let now = delay_sink::now_ms();
        let full = scope.is_full();

        // The timer's run is its slot's (0.3.103): begun on disk before anything is sent, so a
        // restart neither runs it twice nor loses it (`delay_sink::Schedule`).
        let every_ms = (cfg.every_hours.clamp(1, 24) as i64) * 3_600_000;
        let slot = paced.then(|| {
            let local = crate::volume::schedule::local_now();
            let at = crate::volume::schedule::local_to_ms(delay_sink::slot_start(local, cfg.every_hours)).unwrap_or(now);
            let resume = self.delay_sink.read().state.schedule.due(at).is_some_and(|r| r.resume);
            delay_sink::SlotRun { slot: at, resume }
        });
        if let Some(run) = slot {
            self.delay_sink.write().state.schedule.begin(run);
            self.delay_sink_save_schedule();
        }
        if let Some(why) = self.delay_sink_refusal(&cfg) {
            if full {
                let mut s = self.delay_sink.write();
                s.state.last_skipped = Some(why.clone());
                s.state.last_run_at = Some(now);
                // A refusal is not a failure: nothing was attempted, so nothing backs off. The
                // slot is spent; the next one tries again, by which time somebody may have
                // primed the app or turned off read-only.
                if slot.is_some() {
                    s.state.schedule.end(false, every_ms, &[], false, now);
                }
            }
            if slot.is_some() {
                self.delay_sink_save_schedule();
            }
            self.delay_sink_refresh_next_due();
            tracing::info!(target: "audit", message = "delay sink skipped", reason = %why.text());
            return (SinkRun { body: json!({ "ok": false }), skipped: Some(why), error: None }, vec![]);
        }

        // A retry's words for the run log (Jobs › All jobs): which retry, of which clusters, why.
        let retry_note = scope.retry.then(|| {
            let s = self.delay_sink.read();
            let ids = scope.clusters.clone().unwrap_or_default();
            let parts: Vec<String> = s.state.schedule.retries.iter().filter(|r| ids.contains(&r.id))
                .map(|r| format!("{} (retry {} of {}, after: {})", r.id, r.attempt, delay_sink::cluster_retry_waits_ms().len(), r.reason))
                .collect();
            format!("retry of {} cluster(s) the scheduled run could not read: {}; the retries come {} after each failure, after the last a cluster waits for the next slot",
                    ids.len(), parts.join("; "), delay_sink::retry_waits_text(delay_sink::cluster_retry_waits_ms()))
        });
        let (year, month, _) = delay_sink::month_and_hour_bucket(now);
        // While this run writes lines stamped `now`, a day it began in is not final for Log
        // Delay › Reports (late_io::final_day): no digest kept, no report built or mailed.
        let _in_flight = self.logdelay_store().map(|st| crate::logdelay::late_io::InFlight::begin(&st, now));
        let to_history = cfg.destination == delay_sink::Destination::History;
        let to_builtin = cfg.destination == delay_sink::Destination::Builtin;
        // The destination's prefix: the store's `<prefix>-delay`, or the sink's own. The index
        // names come from it (logdelay::docs). Checked by the refusal above; asked again so
        // the prefix is the store's now.
        let prefix = if to_history {
            match self.history_delay_prefix() {
                Ok(p) => p,
                Err(e) => {
                    // The destination cannot be named: a write failure. The slot is ended so the
                    // next tick does not run it again as an unfinished one.
                    if slot.is_some() {
                        self.delay_sink.write().state.schedule.end(true, every_ms, &[], false, delay_sink::now_ms());
                        self.delay_sink_save_schedule();
                    }
                    return (SinkRun { body: json!({ "ok": false }), skipped: Some(SinkNote::write(None, None, e)), error: None }, vec![]);
                }
            }
        } else {
            cfg.index_prefix.clone()
        };
        let index = delay_sink::index_name(&prefix, year, month);
        let targets = match &scope.clusters {
            None => self.delay_sink_targets(&cfg),
            Some(ids) => ids.iter().filter(|id| self.spec_for(id).is_some()).cloned().collect(),
        };
        if targets.is_empty() && !full {
            let why = SinkNote::general("none of the clusters named is primed: open the app (or prime the core) so it holds their credentials");
            return (SinkRun { body: json!({ "ok": false }), skipped: Some(why), error: None }, vec![]);
        }
        let settings = self.logdelay_settings();
        let in_file = self.read_config_file().await.map(|raw| crate::logdelay::thresholds_in_config(&raw)).unwrap_or_default();
        // The window every page of this run reads: the last `everyHours`, fixed now.
        let (from_ms, to_ms) = (now - (cfg.every_hours.clamp(1, 24) as i64) * 3_600_000, now);
        let max_devices = cfg.max_devices.clamp(1, crate::logdelay::measure::MAX_DEVICES_PER_RUN);
        let mut measured = 0usize;
        let mut read_total = 0u64;
        let mut failed = 0usize;
        // Failures writing what was read (the store or the sink): these, not one cluster that
        // cannot be read, are what makes the schedule back off (delay_sink::backs_off).
        let mut write_failed = 0usize;
        // Every cluster the run could not read or write, named in the log and the answer.
        let mut failed_ids: Vec<String> = vec![];
        // Of those, the ones that could not be read (whole or in part), with why: read again on
        // their own, soon (`delay_sink::Schedule::end`).
        let mut unread: Vec<(String, String)> = vec![];
        // Every failure, with its cluster's place: the reads end in any order, the answer names the
        // first by the targets' order.
        let mut errors: Vec<(usize, SinkNote)> = vec![];
        let mut opened = 0usize;
        let mut solved = 0usize;
        let mut truncated: Vec<String> = vec![];
        let mut pages = 0u64;
        // A person's run is one cluster: its progress is counted in devices (done of total, the
        // total the devices it set out to read: the late list, or the cluster's devices as last
        // known). The timer's run counts clusters.
        let one_cluster = scope.clusters.as_ref().is_some_and(|c| c.len() == 1);
        if let Some(r) = run {
            if !one_cluster {
                r.progress(0, targets.len() as u64);
            }
        }
        let mut scope_note: Option<String> = None;
        // The timer's run (docs/JOBS.md "Spread"): its clusters in the spread's order, so two
        // behind the same jump host do not follow each other, each started no sooner than its
        // place in the first quarter of the interval (at most 10 min). A cluster that took
        // longer than its slot is followed at once: the run never waits to catch up.
        let members: Vec<crate::jobs::spread::Member> = if paced {
            let specs: Vec<Option<ClusterSpec>> = targets.iter().map(|id| self.spec_for(id)).collect();
            targets.iter().zip(&specs).map(|(id, s)| crate::jobs::spread::Member::new(id, s.as_ref().and_then(|s| s.via.as_deref()))).collect()
        } else {
            vec![]
        };
        let targets: Vec<String> = if paced { crate::jobs::spread::order(&members) } else { targets };
        let spread_ms = crate::jobs::spread::measure_spread_ms(cfg.every_hours.clamp(1, 24) * 3_600_000);
        let begun = std::time::Instant::now();
        let mut halted: Option<(String, usize)> = None;
        if paced {
            self.delay_sink.write().state.pacing_until = Some(now + spread_ms as i64);
        }
        if let Some(r) = run {
            r.window(from_ms, to_ms);
        }

        // Clusters are read together, up to the job's own request limit (its governor lane, 4 unless
        // an admin set it otherwise): one that is slow, or down, holds up no other. What was read is
        // applied and written here, one cluster at a time, as each read ends — nothing to race.
        // Every cluster reads the same window, fixed above.
        use tracing::Instrument as _;
        let lane = crate::jobs::governor::current();
        let read_so_far = Arc::new(std::sync::atomic::AtomicU64::new(0));
        let mut reading: tokio::task::JoinSet<(delay_sink::ClusterRead, crate::logdelay::collect::Collected)> = tokio::task::JoinSet::new();
        // Which cluster a task reads, for one that dies without an answer.
        let mut reading_ids: std::collections::HashMap<tokio::task::Id, (String, u64)> = std::collections::HashMap::new();
        let (mut next, mut done, mut stopped, mut one_expected) = (0usize, 0usize, false, 0u64);
        loop {
            // Start what may start.
            while !stopped && next < targets.len() && reading.len() < delay_sink::clusters_at_once(lane.as_ref().map(|l| l.limit())) {
                // A person's JOB_CANCEL: no further cluster (and the reads stop between pages).
                if self.jobs.cancel_asked(crate::jobs::LOGDELAY_MEASURE).is_some() {
                    stopped = true;
                    break;
                }
                let id = &targets[next];
                // Switched off for this cluster (Edit cluster › Collection): never asked — a skipped
                // part, not a failure. The interval stays the run's.
                if !self.collection_for(id).on(crate::collection::Switch::LogDelay) {
                    ld_part(run, id, crate::fleet::now_ms(), 0, Some((PartStatus::Skipped, &crate::collection::off_text(crate::collection::Switch::LogDelay))));
                    (next, done) = (next + 1, done + 1);
                    if let Some(r) = run {
                        if !one_cluster {
                            r.progress(done as u64, targets.len() as u64);
                        }
                    }
                    continue;
                }
                // The timer's run (a slot's, or its retry of a cluster): a cluster the health check
                // cannot reach is not tried — one skipped part, "unreachable since HH:MM", code
                // UNREACHABLE, never a failure, and no retry of its own; the next slot reads it once
                // it answers (docs/JOBS.md "Unreachable clusters"). A person's Fetch now still tries.
                if paced || scope.retry {
                    if let Some(since) = self.cluster_unreachable_since(id) {
                        let at = crate::fleet::now_ms();
                        if let Some(r) = run {
                            r.unreachable(id, since);
                        }
                        ld_part(run, id, at, 0, Some((PartStatus::Skipped, &crate::jobs::unreachable_text(since, at))));
                        (next, done) = (next + 1, done + 1);
                        if let Some(r) = run {
                            if !one_cluster {
                                r.progress(done as u64, targets.len() as u64);
                            }
                        }
                        continue;
                    }
                }
                if paced {
                    // Asked before every cluster, and while it waits for its place: the run was
                    // decided up to ten minutes ago, and an admin's disarm, the emergency stop or a
                    // new refusal ends it here, like a cancel. The clusters it did not reach are
                    // skipped, not failed.
                    if let Some(why) = self.delay_sink_halt() {
                        for left in &targets[next..] {
                            ld_part(run, left, crate::fleet::now_ms(), 0, Some((PartStatus::Skipped, &why)));
                        }
                        halted = Some((why, targets.len() - next));
                        stopped = true;
                        break;
                    }
                    if begun.elapsed() < std::time::Duration::from_millis(crate::jobs::spread::offset_ms(&members, id, spread_ms)) {
                        break;
                    }
                }
                next += 1;
                let fields = self.logdelay_fields(id, &settings).await;
                // This cluster's part of the run's details (docs/JOBS.md "Run details").
                let part_at = crate::fleet::now_ms();
                // Which devices (docs/LOGDELAY.md "Fetch now"): one named, the cluster's late ones as
                // stored at this moment (late = delay, critical or part delayed by the cluster's own levels, on the
                // corrected delay — levels.rs is the one definition), or every one.
                let (filter, expected) = match (&scope.device, scope.devices) {
                    (Some(d), _) => (crate::logdelay::measure::DeviceFilter::One(d.clone()), Some(1u64)),
                    (None, delay_sink::Devices::Late) if !full => {
                        let t = self.logdelay_store().map(|st| st.read_tracker(id));
                        let known = t.as_ref().map(|t| t.devices.len()).unwrap_or(0);
                        let late: Vec<String> = t.as_ref().map(|t| t.devices.iter()
                            .filter(|(_, d)| d.state.late() || d.state == crate::logdelay::levels::State::PartDelay)
                            .map(|(n, _)| n.clone()).collect()).unwrap_or_default();
                        let part = t.as_ref().map_or(0, |t| t.devices.values().filter(|d| d.state == crate::logdelay::levels::State::PartDelay).count());
                        let part = if part > 0 { format!(", {part} of them part delayed") } else { String::new() };
                        if late.is_empty() {
                            scope_note = Some(format!("fetch now: {}, late devices — none of its {known} known devices was late (delayed, critical or part delayed) at the start, so nothing was read; \
                                                       Fetch now on the whole cluster (devices: all) or the scheduled run reads every device", self.cluster_name(id)));
                            if let Some(r) = run { r.progress(0, 0); }
                            ld_part(run, id, part_at, 0, None);
                            done += 1;
                            continue;
                        }
                        if late.len() > LATE_FILTER_MAX {
                            // More late devices than one query's terms filter should carry: the whole cluster.
                            scope_note = Some(format!("fetch now: {}, late devices ({} of {known}{part}) — more than {LATE_FILTER_MAX}, so the whole cluster was read", self.cluster_name(id), late.len()));
                            (crate::logdelay::measure::DeviceFilter::All, Some(known as u64))
                        } else {
                            scope_note = Some(format!("fetch now: {}, late devices ({} of {known} at the start{part})", self.cluster_name(id), late.len()));
                            let n = late.len() as u64;
                            (crate::logdelay::measure::DeviceFilter::Some(late), Some(n))
                        }
                    }
                    (None, _) => {
                        if !full {
                            scope_note = Some(format!("fetch now: {}, whole cluster", self.cluster_name(id)));
                        }
                        (crate::logdelay::measure::DeviceFilter::All, (!full).then(|| self.logdelay_store().map(|st| st.read_tracker(id).devices.len() as u64).unwrap_or(0)))
                    }
                };
                one_expected = expected.unwrap_or(0);
                if let (Some(r), Some(total), true) = (run, expected, one_cluster) {
                    r.progress(0, total);
                }
                let (core, total) = (self.clone(), read_so_far.clone());
                let cluster = delay_sink::ClusterRead { id: id.clone(), part_at, filter };
                let of = cluster.id.clone();
                let task = reading.spawn(crate::jobs::governor::within(lane.clone(), async move {
                    let mut seen = 0usize;
                    let got = core.logdelay_collect(&cluster.id, &fields, from_ms, to_ms, max_devices, &cluster.filter, |n| {
                        total.fetch_add(n.saturating_sub(seen) as u64, std::sync::atomic::Ordering::Relaxed);
                        seen = n;
                    }).await;
                    (cluster, got)
                }).instrument(tracing::Span::current()));
                reading_ids.insert(task.id(), (of, part_at));
            }
            if reading.is_empty() && (stopped || next >= targets.len()) {
                break;
            }
            // One read ended, or a moment passed: then look again (a cluster's place has come, a
            // cancel, the stop) and say how far the reads are.
            let tick = tokio::time::sleep(std::time::Duration::from_millis(250));
            let joined = tokio::select! {
                j = reading.join_next_with_id(), if !reading.is_empty() => j,
                _ = tick => None,
            };
            if let Some(r) = run {
                let n = read_so_far.load(std::sync::atomic::Ordering::Relaxed);
                if n > 0 {
                    r.records(n);
                }
                if one_cluster && n > 0 {
                    // Devices read so far, of the number set out for (or of themselves, past it).
                    r.progress(n, one_expected.max(n));
                }
            }
            let (cluster, got) = match joined {
                None => continue,
                Some(Ok((task, x))) => {
                    reading_ids.remove(&task);
                    x
                }
                Some(Err(e)) => {
                    // The read died (a bug, never an answer): that cluster failed, the rest go on.
                    let Some((id, at)) = reading_ids.remove(&e.id()) else { continue };
                    let cluster = delay_sink::ClusterRead { id, part_at: at, filter: crate::logdelay::measure::DeviceFilter::All };
                    let error = Some("the read ended unexpectedly: see the core's log".to_string());
                    (cluster, crate::logdelay::collect::Collected { error, ..Default::default() })
                }
            };
            done += 1;
            let delay_sink::ClusterRead { id, part_at, filter } = &cluster;
            let part_at = *part_at;
            let place = targets.iter().position(|t| t == id).unwrap_or(usize::MAX);
            // Read before a disarm or the stop, not yet kept: not written after it.
            if paced {
                if let Some(why) = self.delay_sink_halt() {
                    ld_part(run, id, part_at, 0, Some((PartStatus::Skipped, &why)));
                    halted = Some(match halted.take() { Some((w, n)) => (w, n + 1), None => (why, 1) });
                    continue;
                }
            }
            pages += got.pages;
            read_total += got.readings.len() as u64;
            let n_read = got.readings.len() as u64;
            if let Some(r) = run {
                if one_cluster {
                    // Ended: every device that answered is done; one set out for that sent nothing
                    // in the window is not "to do", it is silent or gone.
                    let n = got.readings.len() as u64;
                    r.progress(n, n);
                } else {
                    r.progress(done as u64, targets.len() as u64);
                }
            }
            if got.readings.is_empty() && got.error.is_some() {
                failed += 1;
                failed_ids.push(id.clone());
                unread.push((id.clone(), got.error.clone().unwrap_or_default()));
                errors.push((place, SinkNote::read(id, got.error.clone().unwrap_or_default())));
                if !filter.is_partial() {
                    self.logdelay_failed(id, now, got.error.as_deref().unwrap_or(""));
                    self.logdelay_try(id, now, false, 0, got.error.as_deref());
                }
                ld_part(run, id, part_at, 0, Some((PartStatus::Failed, got.error.as_deref().unwrap_or(""))));
                continue;
            }
            if got.truncated {
                truncated.push(id.clone());
            }
            let read = got.info(now, from_ms, to_ms, max_devices, filter);
            // Part of the list read: the cluster's part is partial, whatever is written.
            let partly = got.error.clone();
            if let Some(e) = &got.error {
                // Part of the list read: kept, nobody it did not read turned silent; the run says so.
                failed += 1;
                failed_ids.push(id.clone());
                unread.push((id.clone(), e.clone()));
                errors.push((place, SinkNote::read(id, e.clone())));
            }
            let (levels, _) = crate::logdelay::levels_for(&settings, id, in_file.get(id));
            let zone = self.log_time_zone_for(id);
            // The memory between runs: the log time zone detected and taken out, periods opened
            // and solved, silent devices, the day's totals — kept on the server whatever the
            // destination (the pages read it).
            let whole = !filter.is_partial();
            let (applied, daily) = match self.logdelay_apply(id, got.readings, now, &levels, &settings, read, &zone) {
                Ok(x) => {
                    if whole {
                        self.logdelay_try(id, now, true, x.0.rows.len() as u64, partly.as_deref());
                    }
                    x
                }
                Err(e) => {
                    if whole {
                        self.logdelay_try(id, now, false, n_read, Some(&format!("the built-in store could not be written: {e}")));
                    }
                    failed += 1;
                    write_failed += 1;
                    failed_ids.push(id.clone());
                    let why = format!("the built-in store could not be written: {e}");
                    ld_part(run, id, part_at, n_read, Some((PartStatus::Failed, &why)));
                    errors.push((place, SinkNote::write(Some(id), None, why)));
                    continue;
                }
            };
            let done_part = |records: u64| ld_part(run, id, part_at, records, partly.as_deref().map(|e| (PartStatus::Partial, e)));
            opened += applied.opened.len();
            solved += applied.solved.len();
            if applied.rows.is_empty() {
                // No device at all: a fact about the cluster, not a failure of the job, and
                // not written as a row of zeroes.
                done_part(0);
                continue;
            }
            if to_builtin {
                measured += applied.rows.len();
                done_part(applied.rows.len() as u64);
                continue;
            }
            let mut wrote_all = true;
            let mut rejected: Option<(usize, String)> = None;
            for body in self.logdelay_bulk(id, &applied, &daily, &prefix, now) {
                let wrote = if to_history {
                    self.history_delay_bulk(body).await
                } else {
                    self.es_req(delay_sink::bulk_request(&cfg, body)).await
                };
                // Some documents refused: the rest are written, the next ones too, and it is said.
                if let Some((n, why)) = delay_sink::bulk_rejected(&wrote) {
                    rejected = Some(rejected.map_or((n, why), |(a, first)| (a + n, first)));
                    continue;
                }
                if let Some(e) = delay_sink::bulk_failure(&wrote) {
                    failed += 1;
                    write_failed += 1;
                    failed_ids.push(id.clone());
                    wrote_all = false;
                    // Into the sink cluster (as named for this run), or the history store.
                    let sink = (!to_history).then_some(cfg.sink_cluster_id.as_str());
                    ld_part(run, id, part_at, n_read, Some((PartStatus::Failed, &format!("writing the measurements failed: {e}"))));
                    errors.push((place, SinkNote::write(Some(id), sink, e)));
                    break;
                }
            }
            match rejected.filter(|_| wrote_all) {
                Some((n, why)) => {
                    let e = format!("{n} documents rejected, the rest written: {why}");
                    if partly.is_none() {
                        failed += 1;
                        failed_ids.push(id.clone());
                    }
                    let written = applied.rows.len().saturating_sub(n);
                    measured += written;
                    ld_part(run, id, part_at, written as u64, Some((PartStatus::Partial, &e)));
                    let sink = (!to_history).then_some(cfg.sink_cluster_id.as_str());
                    errors.push((place, SinkNote::write(Some(id), sink, e)));
                }
                None if wrote_all => {
                    measured += applied.rows.len();
                    done_part(applied.rows.len() as u64);
                }
                None => {}
            }
        }
        let at = |id: &String| targets.iter().position(|t| t == id);
        failed_ids.sort_by_key(at);
        unread.sort_by_key(|(id, _)| at(id));
        truncated.sort_by_key(at);
        let first_error = errors.into_iter().min_by_key(|(p, _)| *p).map(|(_, n)| n);
        if paced {
            self.delay_sink.write().state.pacing_until = None;
        }
        // The recommended fixes, from what is now stored and what the poller last read.
        self.logdelay_refresh_fixes(now, cfg.every_hours);

        let ok = failed == 0;
        if full {
            let mut s = self.delay_sink.write();
            s.state.runs += 1;
            s.state.last_run_at = Some(now);
            s.state.last_ok = ok;
            s.state.last_skipped = None;
            s.state.last_error = first_error.clone();
            s.state.last_measured = measured;
            s.state.last_failed = failed;
            // 0.3.103: the schedule stays on the clock. Only a failure to write what was read slows
            // it — to every other slot at most; a cluster that could not be read is read again on
            // its own (+5 min, then +30 min), never moving the others (before, a run of daytime
            // timeouts doubled the interval up to a day). The timer's slot run only; a person's
            // Run now leaves the schedule alone.
            if slot.is_some() {
                let cancelled = self.jobs.cancel_asked(crate::jobs::LOGDELAY_MEASURE).is_some();
                s.state.schedule.end(write_failed > 0, every_ms, &unread, !cancelled && halted.is_none(), delay_sink::now_ms());
                s.state.consecutive_failures = s.state.schedule.write_failures;
            }
        } else if scope.retry {
            // A retry: what it read is no longer failed; what failed again is tried once more
            // after its first retry, and after its second waits for the next slot.
            let mut s = self.delay_sink.write();
            s.state.last_failed = failed;
            s.state.last_ok = ok;
            s.state.last_error = first_error.clone();
            s.state.schedule.after_retry(&targets, &unread, delay_sink::now_ms());
        }
        if slot.is_some() || scope.retry {
            self.delay_sink_save_schedule();
            self.delay_sink_refresh_next_due();
        }
        tracing::info!(
            target: "audit",
            message = "delay sink run",
            clusters = targets.len(), measured, read = read_total, pages, failed, opened, solved, index = %index, destination = ?cfg.destination,
            scoped = !full, truncated = truncated.len(),
            failed_clusters = %failed_ids.join(","),
            error = first_error.as_ref().map(SinkNote::text).unwrap_or_default(),
        );
        let mut notes: Vec<String> = vec![];
        if !full {
            notes.push(match scope_note {
                _ if scope.retry => retry_note.clone().unwrap_or_else(|| format!("retry of {} cluster(s) the scheduled run could not read", targets.len())),
                Some(n) if scope.device.is_none() => n,
                _ => format!("fetch now: {}{}", targets.first().map(|id| self.cluster_name(id)).unwrap_or_else(|| format!("{} cluster(s)", targets.len())),
                             scope.device.as_ref().map(|d| format!(", device {d}")).unwrap_or_default()),
            });
        }
        if let Some((why, left)) = &halted {
            notes.push(format!("stopped by {why}: {left} cluster(s) not reached"));
        }
        if !truncated.is_empty() {
            notes.push(format!("{} cluster(s) have more than {max_devices} devices in the window: the first {max_devices} by name were measured, \
                                the rest not (raise Max devices per run): {}", truncated.len(), truncated.join(", ")));
        }
        // The clusters the run read, and the one it wrote to when that is a cluster.
        let mut touched = targets.clone();
        if cfg.destination == delay_sink::Destination::Cluster {
            touched.push(cfg.sink_cluster_id.clone());
        }
        (SinkRun {
            body: json!({ "ok": ok, "measured": measured, "read": read_total, "pages": pages, "failed": failed, "writeFailed": write_failed, "failedClusters": failed_ids, "clusters": targets.len(),
                          "opened": opened, "solved": solved, "index": index, "destination": cfg.destination,
                          "window": { "from": from_ms, "to": to_ms }, "maxDevices": max_devices, "truncated": truncated,
                          "scope": (!full).then(|| scope.to_json()), "note": (!notes.is_empty()).then(|| notes.join("; ")),
                          "halted": halted.as_ref().map(|(why, _)| why.clone()) }),
            skipped: None, error: first_error,
        }, touched)
    }

    /// What `caller` may read of the scheduled measurement (`delay_sink::SinkView`): every
    /// answer about it — DELAY_SINK_*, LOGDELAY_SETTINGS_GET, LOGDELAY_SUMMARY — goes through
    /// this, so a caller limited to some clusters reads no note, id or name of another's.
    pub(crate) fn sink_view(&self, caller: Option<&Caller>) -> delay_sink::SinkView {
        delay_sink::SinkView { visible: self.visible_ids(caller) }
    }

    /// The schedule's state as `caller` may read it.
    pub(crate) fn delay_sink_state_for(&self, caller: Option<&Caller>) -> Value {
        // From the schedule as it stands (a restart's first answer included).
        self.delay_sink_refresh_next_due();
        self.sink_view(caller).state(&self.delay_sink.read().state)
    }

    /// What stands in the way of the armed schedule now, if anything, as `caller` may read it.
    pub(crate) fn delay_sink_blocked_for(&self, caller: Option<&Caller>) -> Value {
        let cfg = self.delay_sink.read().config.clone();
        self.sink_view(caller).note_opt(self.delay_sink_blocker(&cfg).as_ref())
    }

    /// `DELAY_SINK_GET` / `DELAY_SINK_SET` / `DELAY_SINK_RUN`. Admin only; see
    /// `auth::required_role`.
    async fn delay_sink_msg(self: &Arc<Self>, t: &str, msg: &Value, caller: Option<&Caller>) -> Value {
        // The schedule measures and writes for the whole fleet: not an admin limited to some
        // clusters' to change.
        if t == "DELAY_SINK_SET" && caller.is_some_and(Caller::limited) {
            return json!({ "ok": false, "kind": "forbidden",
                           "message": "the scheduled log delay is fleet-wide: an admin limited to some clusters cannot change it" });
        }
        if !self.edition.schedules() {
            return json!({ "ok": false, "supported": false,
                           "message": "scheduled measurement runs only in the hosted edition, \
                                       which is the only one still running when nobody is looking" });
        }
        match t {
            "DELAY_SINK_GET" => {
                let config = self.sink_view(caller).config(&self.delay_sink.read().config);
                json!({ "ok": true, "supported": true, "config": config, "state": self.delay_sink_state_for(caller),
                        "blocked": self.delay_sink_blocked_for(caller), "historyStore": self.history_for_delay() })
            }
            "DELAY_SINK_SET" => {
                let incoming = msg.get("config").cloned().unwrap_or(Value::Null);
                let cfg: SinkConfig = match serde_json::from_value(incoming) {
                    Ok(c) => SinkConfig::normalised(c),
                    Err(e) => return json!({ "ok": false, "message": format!("bad delay sink config: {e}") }),
                };
                if let Some(why) = cfg.refusal() {
                    return json!({ "ok": false, "message": why });
                }
                if let Err(e) = self.set_delay_sink_config(cfg) {
                    return json!({ "ok": false, "message": e });
                }
                let view = self.sink_view(caller);
                let config = self.delay_sink.read().config.clone();
                tracing::info!(target: "audit", message = "delay sink configured", enabled = config.enabled);
                json!({ "ok": true, "config": view.config(&config), "state": self.delay_sink_state_for(caller),
                        "blocked": self.delay_sink_blocked_for(caller) })
            }
            _ => {
                // DELAY_SINK_RUN: the operator pressing it is what makes this one legible
                // — it is the same work the timer does, at a moment somebody chose.
                let who = caller.map(|c| c.name.as_str()).unwrap_or("local");
                let run = self.run_delay_sink(crate::jobs::Trigger::manual(who), delay_sink::MeasureScope::default()).await;
                let view = self.sink_view(caller);
                let mut out = run.body;
                // The clusters it names, narrowed to the caller's: a limited admin reads nothing
                // of a cluster outside their view (as with every note here).
                for k in ["failedClusters", "truncated"] {
                    if let Some(a) = out.get_mut(k).and_then(Value::as_array_mut) {
                        a.retain(|v| v.as_str().is_some_and(|id| view.sees(id)));
                    }
                }
                if let Some(n) = &run.skipped {
                    out["skipped"] = json!(view.note(n));
                } else {
                    out["error"] = view.note_opt(run.error.as_ref());
                }
                out["state"] = self.delay_sink_state_for(caller);
                out
            }
        }
    }
}

impl Core {
    /// The scheduled log-delay settings as held (a backup reads them from here).
    pub(crate) fn delay_sink_config(&self) -> SinkConfig {
        self.delay_sink.read().config.clone()
    }

    /// Keep a sink config: the file (hosted), then the timer's copy. Shared by `DELAY_SINK_SET`
    /// and a restore, so arming follows one rule: the first run is one interval out, never
    /// immediately — a person setting this up should not have a write leave the process while
    /// they are still typing. "Run now" is a separate button.
    pub(crate) fn set_delay_sink_config(&self, cfg: SinkConfig) -> Result<(), String> {
        if let Some(path) = sink_path(self.data_dir.as_deref(), self.edition) {
            crate::volume::store::write_atomic(&path, &serde_json::to_vec_pretty(&cfg).unwrap_or_default())
                .map_err(|e| format!("could not save: {e}"))?;
        }
        let now = delay_sink::now_ms();
        let mut s = self.delay_sink.write();
        let every = cfg.every_hours;
        let armed = cfg.enabled;
        s.config = cfg;
        // The first run an interval out, at the slot after it; no retry or back-off of the old
        // schedule carries over (0.3.103, `delay_sink::Schedule::armed`).
        s.state.schedule.armed(now, (every.clamp(1, 24) as i64) * 3_600_000);
        s.state.next_due_at = armed.then(|| s.state.schedule.next_due(crate::volume::schedule::local_now(), now, every, &crate::volume::schedule::local_to_ms));
        s.state.consecutive_failures = 0;
        // A skip reason was about the config it was decided under; this one is new.
        s.state.last_skipped = None;
        drop(s);
        self.delay_sink_save_schedule();
        Ok(())
    }
}

/// One scheduled measurement's outcome: the answer's figures, and its skip reason or first
/// error as notes, which `SinkView` turns into words for whoever asked.
pub(crate) struct SinkRun {
    pub body: Value,
    pub skipped: Option<SinkNote>,
    pub error: Option<SinkNote>,
}

/* --------------------------- the Zabbix link (Config → Zabbix) --------------------------- */

impl Core {
    /// The Zabbix API client as the link says it is now.
    pub(crate) fn zbx_api(&self) -> Arc<Zabbix> {
        self.zbx_api.read().clone()
    }

    /// The Zabbix API at the link's address, with its TLS trust, signed in with another
    /// token: the Zabbix push's own (`ELASTICPRO_ZABBIX_METRICS_TOKEN_FILE`), when it has one.
    pub(crate) fn zbx_api_with_token(&self, token: String) -> Zabbix {
        let r = self.zbx_link.resolved();
        Zabbix::build(r.api_url.clone(), token, String::new(), r.verify_tls, Some(self.pins.clone()))
    }

    /// The link holds the address and the credentials; the cluster template's name comes
    /// from `ELASTICPRO_ZABBIX_CLUSTER_TEMPLATE`, which is how a site whose template is not
    /// called `Elasticsearch Cluster by HTTP EP` says so without a rebuild.
    fn zabbix_from(r: &crate::zbx_link::Resolved, pins: Option<Arc<PinStore>>) -> Zabbix {
        let template = std::env::var("ELASTICPRO_ZABBIX_CLUSTER_TEMPLATE").ok().filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| crate::zabbix_api::DEFAULT_TEMPLATE.to_string());
        Zabbix::build(r.api_url.clone(), r.api_token.clone().unwrap_or_default(), template, r.verify_tls, pins)
    }

    /// After any change to the link: a new API client, and the sign-in secret the
    /// resolution now names — or none.
    pub(crate) fn apply_link(&self) {
        let r = self.zbx_link.resolved();
        *self.zbx_api.write() = Arc::new(Core::zabbix_from(&r, Some(self.pins.clone())));
        self.zbx_metrics_cache.lock().clear();
        match &r.sso_secret {
            Some(s) => {
                if let Err(why) = self.zbx.set_secret(s) {
                    tracing::warn!("Zabbix sign-in left off: {why}");
                    self.zbx.clear_secret();
                }
            }
            None => self.zbx.clear_secret(),
        }
    }

    /// Sync in the background, so the message that caused it answers at once.
    pub(crate) fn sync_soon(self: &Arc<Self>) {
        if !self.zbx_api().configured() {
            return;
        }
        let core = self.clone();
        tokio::spawn(async move {
            // A sync already going read the old link: wait for it (bounded), then sync again.
            let out = core.zabbix_sync_after_open(crate::jobs::Trigger::Timer, ZBX_SYNC_WAIT_FOLLOW_UP).await;
            tracing::info!(result = %out, "zabbix sync after a link change");
        });
    }

    /// The link, for tests and for the bridge binary's routes.
    pub fn zabbix_link(&self) -> &crate::zbx_link::ZbxLink {
        &self.zbx_link
    }

    /// `frame-ancestors` for every response the core serves: the paired Zabbix frontend's
    /// origin, `'none'` when there is none, or the server's own value when it sets one.
    pub fn frame_ancestors(&self) -> String {
        if self.edition != Edition::Hosted {
            return "'none'".into();
        }
        self.zbx_link.resolved().frame_ancestors
    }

    /// `ZABBIX_LINK_*` and `ZABBIX_PAIR_BEGIN` / `ZABBIX_UNPAIR`. Admin only (auth.rs).
    async fn zabbix_link_msg(self: &Arc<Self>, t: &str, msg: &Value, caller: Option<&Caller>) -> Value {
        if self.edition != Edition::Hosted {
            return json!({ "ok": false, "kind": "not_supported", "supported": false,
                           "message": "the Zabbix connection is configured on the hosted edition only" });
        }
        let by = caller.map(|c| c.name.clone()).unwrap_or_else(|| "-".into());
        let now = auth::now();
        match t {
            "ZABBIX_LINK_GET" => self.zabbix_link_status(),
            "ZABBIX_LINK_SET" => match self.zbx_link.set(msg, &by, now) {
                Ok((changed, api)) => {
                    if api {
                        self.apply_link();
                        self.sync_soon();
                    }
                    let mut out = self.zabbix_link_status();
                    out["changed"] = json!(changed);
                    out
                }
                Err(e) => json!({ "ok": false, "kind": "bad_request", "message": e }),
            },
            "ZABBIX_LINK_TEST" => {
                let mut out = self.zbx_api().probe().await;
                out["apiUrl"] = json!(self.zbx_link.resolved().api_url);
                out
            }
            "ZABBIX_PAIR_BEGIN" => {
                let z = msg.get("zabbixUrl").and_then(|v| v.as_str());
                let e = msg.get("epUrl").and_then(|v| v.as_str());
                match self.zbx_link.begin_pair(z, e, &by, now) {
                    // The one answer that carries a secret: the pairing code, to the admin who
                    // asked for it, once. It is never logged — the audit line records only
                    // that a pairing began, for which Zabbix, until when.
                    Ok((code, exp, zabbix_url, ep_url)) => json!({
                        "ok": true, "code": code, "exp": exp, "ttlSecs": crate::zbx_link::PAIR_TTL_SECS,
                        "zabbixUrl": zabbix_url, "epUrl": ep_url,
                        "pasteAt": "Zabbix → Administration → ElasticPro → Pairing code",
                    }),
                    Err(e) => json!({ "ok": false, "kind": "bad_request", "message": e }),
                }
            }
            "ZABBIX_UNPAIR" => match self.zbx_link.unpair(&by, now) {
                Ok(()) => {
                    self.apply_link();
                    if !self.zbx_api().configured() {
                        // The clusters came from a Zabbix this server no longer talks to.
                        *self.zbx_sync.write() = ZbxSync::default();
                        self.forget_connections();
                    }
                    self.zabbix_link_status()
                }
                Err(e) => json!({ "ok": false, "kind": "io_error", "message": e }),
            },
            _ => json!({ "ok": false, "kind": "bad_message", "message": format!("unknown message {t}") }),
        }
    }

    fn zabbix_link_status(&self) -> Value {
        let mut out = self.zbx_link.status(auth::now());
        let z = self.zbx_sync.read();
        out["ok"] = json!(true);
        out["supported"] = json!(true);
        out["signIn"] = json!(self.zbx.configured());
        out["sync"] = json!({
            "configured": self.zbx_api().configured(),
            "lastOk": z.last_ok, "error": z.error, "clusters": z.specs.len(), "skipped": z.skipped.len(),
        });
        out
    }

    /// `POST /zabbix/pair`: the Zabbix module finishing a pairing an admin began here.
    /// `source` is the caller's address as the bridge binary worked it out.
    pub fn zabbix_pair(self: &Arc<Self>, body: &[u8], signature: &str, source: Option<std::net::IpAddr>) -> (u16, Value) {
        if self.edition != Edition::Hosted {
            return (404, json!({ "ok": false, "message": "not available in this build" }));
        }
        match self.zbx_link.complete_pair(body, signature, source, auth::now()) {
            Ok(p) => {
                self.apply_link();
                self.sync_soon();
                tracing::info!(target: "audit", user = %p.by, zabbix = %p.zabbix_url, api = %p.api_url,
                               version = %p.zabbix_version, "paired with zabbix");
                (200, json!({ "ok": true, "epVersion": crate::VERSION }))
            }
            Err(e) => (e.status(), json!({ "ok": false, "kind": e.kind(), "message": e.public_message() })),
        }
    }
}

/// Where a config cluster's requests go — address, route and certificate setting — as one
/// string. A cluster's own kept credential is bound to it (`cluster_secrets::Entry::bound`), so it
/// is only ever sent where it was set for; the same three things `cluster_save::destination` locks.
pub(crate) fn destination_of(url: &str, via: Option<&str>, tls: Option<&str>) -> String {
    format!("{}|{}|{}", url.trim().trim_end_matches('/').to_ascii_lowercase(), via.unwrap_or("").trim(),
            tls.unwrap_or("auto").trim().to_ascii_lowercase())
}

fn spec_destination(c: &ClusterSpec) -> String {
    destination_of(&c.url, c.via.as_deref(), c.tls.as_deref())
}

/// `Basic <base64 user:password>`.
fn basic(user: &str, password: &str) -> String {
    use base64::Engine as _;
    format!("Basic {}", base64::engine::general_purpose::STANDARD.encode(format!("{user}:{password}")))
}

/// One entry CREDENTIAL_STATUS offers as a possible default: its name in the store (what
/// CREDENTIAL_PROMOTE takes as `from`), the cluster it is for, where it came from, and the
/// username — never the secret.
fn promotable_line(l: &crate::cluster_secrets::Listed) -> Value {
    let (cluster, source) = match l.name.strip_prefix(crate::cluster_secrets::CONFIG_PREFIX) {
        Some(id) => (id, "config"),
        None => (l.name.as_str(), "zabbix"),
    };
    json!({ "id": l.name, "cluster": cluster, "source": source, "user": l.user,
            "kind": if l.user.is_some() { "basic" } else { "header" }, "setBy": l.set_by, "setAt": l.set_at })
}

/// A cluster whose password Zabbix keeps as a Secret macro: the credential the core was handed
/// for it — its own when the macro is on the host, else the default — or, with none, "password
/// not set" and nothing to sign in with, so it is listed and NOT polled (polling it meant a 401 on
/// every interval). The label, the credential, and the note to show.
pub(crate) fn secret_macro_credential(c: &crate::zabbix_api::ZbxCluster, held: Option<crate::cluster_secrets::Held>)
    -> (&'static str, Option<crate::cluster_secrets::Held>, Option<String>) {
    match held {
        Some(h) => (if c.password_on_host { "core-secret" } else { "core-default" }, Some(h), None),
        None => ("password-not-set", None, Some(if c.password_on_host {
            "password not set: Zabbix keeps this cluster's own password as a Secret macro, which it never returns, and \
             ElasticPro has not been given it — press \"Change password\" on the client's page in Cluster Management".to_string()
        } else {
            "password not set: the default Elasticsearch credential is a Secret macro, which Zabbix never returns, and \
             ElasticPro has not been given it — set it on Cluster Management → Settings → Default Elasticsearch credential".to_string()
        })),
    }
}

#[cfg(test)]
mod prime_change_tests {
    use super::*;

    #[test]
    fn a_prime_that_repeats_the_held_list_changes_nothing_and_any_difference_does() {
        let spec = |id: &str, url: &str| ClusterSpec { id: id.into(), url: url.into(), ..Default::default() };
        let held = Primed { clusters: [("a".to_string(), spec("a", "https://a:9200")), ("b".to_string(), spec("b", "https://b:9200"))].into(),
                            read_only: true, shared_auth: None };
        let msg = |v: Value| serde_json::from_value::<PrimeMsg>(v).unwrap();
        let same = msg(json!({ "clusters": [{ "id": "b", "url": "https://b:9200/" }, { "id": "a", "url": "https://a:9200" }], "readOnly": true }));
        assert!(!Core::prime_differs(&held, &same), "order and a trailing slash are the same list");
        for differs in [
            json!({ "clusters": [{ "id": "a", "url": "https://a:9200" }] }),
            json!({ "clusters": [{ "id": "a", "url": "https://a:9200" }, { "id": "b", "url": "https://elsewhere:9200" }] }),
            json!({ "clusters": [{ "id": "a", "url": "https://a:9200" }, { "id": "b", "url": "https://b:9200", "via": "j1" }] }),
            json!({ "clusters": [{ "id": "a", "url": "https://a:9200" }, { "id": "b", "url": "https://b:9200", "tls": "insecure" }] }),
            json!({ "clusters": [{ "id": "a", "url": "https://a:9200" }, { "id": "c", "url": "https://b:9200" }] }),
            json!({ "clusters": [{ "id": "a", "url": "https://a:9200" }, { "id": "b", "url": "https://b:9200" }], "readOnly": false }),
        ] {
            assert!(Core::prime_differs(&held, &msg(differs.clone())), "{differs}");
        }
    }

    /// Every field prime() keeps counts, not only the address: who may see a cluster, which
    /// fields its log delay reads, its name, its collection switches. Only the URL's scheme and
    /// host ignore case; a path is the server's to read.
    #[test]
    fn any_field_prime_keeps_is_a_change_but_the_credential_and_the_hosts_case() {
        let msg = |v: Value| serde_json::from_value::<PrimeMsg>(v).unwrap();
        let base = json!({ "id": "a", "name": "A", "url": "https://es.example:9200/prefix", "zabbixGroups": ["ops"],
                           "timeField": "@timestamp", "logIndexPattern": "logstash-*", "logTimeZone": "UTC" });
        let mut held_spec: ClusterSpec = serde_json::from_value(base.clone()).unwrap();
        held_spec.auth_header = Some("Basic aGVsZA==".into());
        let held = Primed { clusters: [("a".to_string(), held_spec)].into(), read_only: true, shared_auth: None };
        let with = |k: &str, v: Value| { let mut c = base.clone(); c[k] = v; msg(json!({ "clusters": [c] })) };

        assert!(!Core::prime_differs(&held, &msg(json!({ "clusters": [base.clone()] }))), "the same cluster, its credential not sent");
        assert!(!Core::prime_differs(&held, &with("url", json!("https://es.example:9200/prefix/"))), "a trailing slash");
        assert!(!Core::prime_differs(&held, &msg(json!({ "clusters": [{ "id": "a", "url": "https://old:9200" }, base.clone()] }))),
                "a repeated id: the last one is what prime() keeps");
        for (field, value) in [
            ("zabbixGroups", json!(["ops", "everyone"])),
            ("zabbixGroups", json!([])),
            ("name", json!("Renamed")),
            ("timeField", json!("event.created")),
            ("delayFields", json!({ "device": "host.name" })),
            ("logIndexPattern", json!("*")),
            ("logTimeZone", json!("Asia/Kolkata")),
            ("collection", json!({ "logDelay": false })),
            ("url", json!("https://es.example:9200/PREFIX")),
            ("url", json!("https://es.example:9200/prefix?x=1")),
        ] {
            let changed = with(field, value.clone());
            // A value the parser does not take (collection is checked on read) would be no test.
            assert_ne!(Core::spec_shape(&changed.clusters[0]), Core::spec_shape(&msg(json!({ "clusters": [base.clone()] })).clusters[0]),
                       "{field} = {value} must reach the comparison");
            assert!(Core::prime_differs(&held, &changed), "{field} = {value}");
        }
    }

    /// 0.3.113 review: the gate compares a URL at least as finely as prime() does when it decides
    /// whether a kept credential or an anonymous decision carries on (`destination_of` lowers the
    /// URL but keeps an explicit port; the anonymous carry-over compares the text). Host case and
    /// an explicit default port are both changes, for a cluster with its own credential and for
    /// one connected without one alike; where prime() does move a header, that is checked too.
    #[tokio::test]
    async fn a_url_prime_would_treat_as_another_destination_is_a_change() {
        let dir = std::env::temp_dir().join(format!("ep-prime-url-{}-{}", std::process::id(), crate::auth::random_hex(4)));
        std::fs::create_dir_all(&dir).unwrap();
        let c = Core::new_with_server_zbx(Some(dir.clone()), Edition::Hosted, 1, crate::zbx_link::ServerZbx::default());
        let prime = |own: &str, anon: &str| json!({ "type": "PRIME", "readOnly": true, "clusters": [
            { "id": "own", "url": own, "authHeader": "Basic ZTpw" }, { "id": "anon", "url": anon, "authHeader": "" } ] });
        let (own0, anon0) = ("https://own.example", "https://anon.example");
        let first = prime(own0, anon0);
        assert_eq!(c.prime(first.clone()).await["ok"], json!(true));
        // A later page load: the page holds no credential of its own.
        let later = |own: &str, anon: &str| { let mut m = prime(own, anon);
            for k in 0..2 { m["clusters"][k].as_object_mut().unwrap().remove("authHeader"); } m };
        let headers = |c: &Arc<Core>| { let p = c.primed.read(); (p.clusters["own"].auth_header.clone(), p.clusters["anon"].auth_header.clone()) };
        let held = headers(&c);
        assert_eq!(held, (Some("Basic ZTpw".into()), Some(String::new())));
        let same = later("https://own.example/", "https://anon.example/");
        assert!(!c.prime_changes_state(&same).await, "only a trailing slash");
        c.prime(same).await;
        assert_eq!(headers(&c), held, "and prime() keeps both as they were");

        // (what, own URL, anon URL, whether prime() then holds other headers)
        for (what, own, anon, moves) in [
            ("own: host case", "https://OWN.example", anon0, false),
            ("own: explicit default port", "https://own.example:443", anon0, true),
            // the text differs, the destination (lowered) does not: carried over by the latter
            ("anon: host case", own0, "https://ANON.example", false),
            ("anon: explicit default port", own0, "https://anon.example:443", true),
        ] {
            assert_eq!(c.prime(first.clone()).await["ok"], json!(true));
            let m = later(own, anon);
            assert!(c.prime_changes_state(&m).await, "{what} is a change");
            c.prime(m).await;
            // Where prime() treats it as another destination, the held credential or the
            // anonymous decision does not carry over: passing that as a read would hide it.
            assert_eq!(headers(&c) != held, moves, "{what}: {:?}", headers(&c));
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A credential taken away is a change; one already taken away, repeated, is not.
    #[test]
    fn withdrawing_a_credential_is_a_change_and_repeating_an_anonymous_decision_is_not() {
        let msg = |v: Value| serde_json::from_value::<PrimeMsg>(v).unwrap();
        let spec = |id: &str, auth: Option<&str>| ClusterSpec { id: id.into(), url: format!("https://{id}:9200"),
                                                               auth_header: auth.map(String::from), ..Default::default() };
        let held = |shared: Option<&str>| Primed {
            clusters: [("a".to_string(), spec("a", Some("Basic aGVsZA=="))), ("n".to_string(), spec("n", Some("")))].into(),
            read_only: true, shared_auth: shared.map(String::from),
        };
        let both = |a: Value, n: Value| json!([{ "id": "a", "url": "https://a:9200", "authHeader": a }, { "id": "n", "url": "https://n:9200", "authHeader": n }]);
        let plain = json!([{ "id": "a", "url": "https://a:9200" }, { "id": "n", "url": "https://n:9200" }]);

        // The shared credential.
        assert!(Core::prime_differs(&held(Some("Basic c2hhcmVk")), &msg(json!({ "clusters": plain, "sharedAuthHeader": "" }))), "held, then \"\"");
        assert!(!Core::prime_differs(&held(None), &msg(json!({ "clusters": plain, "sharedAuthHeader": "" }))), "none held: \"\" changes nothing");
        assert!(!Core::prime_differs(&held(Some("")), &msg(json!({ "clusters": plain, "sharedAuthHeader": "" }))), "an empty one is none");
        assert!(!Core::prime_differs(&held(Some("Basic c2hhcmVk")), &msg(json!({ "clusters": plain }))), "absent keeps it");
        // A cluster's own.
        assert!(Core::prime_differs(&held(None), &msg(json!({ "clusters": both(json!(""), Value::Null) }))), "a's header taken away");
        assert!(Core::prime_differs(&held(None), &msg(json!({ "clusters": both(json!("  "), Value::Null) }))), "blank is taken away too");
        assert!(!Core::prime_differs(&held(None), &msg(json!({ "clusters": both(Value::Null, json!("")) }))),
                "n is already anonymous: the page repeating that is a read");
        let mut fresh = held(None);
        fresh.clusters.get_mut("n").unwrap().auth_header = None;
        assert!(Core::prime_differs(&fresh, &msg(json!({ "clusters": both(Value::Null, json!("")) }))), "n held nothing: \"\" is a decision made now");
    }

    /// What prime() itself keeps, sent again, is no change: a false "change" here would refuse
    /// every page load while the log cannot be written. Every field, an own credential, an
    /// anonymous decision, the shared one taken away, writes allowed and the switch on.
    #[tokio::test]
    async fn a_page_load_repeating_what_prime_kept_changes_nothing() {
        let dir = std::env::temp_dir().join(format!("ep-prime-repeat-{}-{}", std::process::id(), crate::auth::random_hex(4)));
        std::fs::create_dir_all(&dir).unwrap();
        let msg = json!({ "type": "PRIME", "readOnly": false, "acceptAllCertificates": true, "sharedAuthHeader": "", "clusters": [
            { "id": "full", "name": "Full", "url": "HTTPS://Full.Example:9200/Prefix/", "authHeader": "Basic ZTpw", "tls": "insecure",
              "zabbixGroups": ["ops", "dc1"], "timeField": "@timestamp", "delayFields": { "device": "host.name", "eventTime": ["event.created"] },
              "logIndexPattern": "logstash-*", "logTimeZone": "Asia/Kolkata", "collection": { "logDelay": false, "heavyHours": { "from": 1, "to": 5 } } },
            { "id": "anon", "url": "https://anon:9200", "authHeader": "" },
            { "id": "bare", "url": "https://bare:9200" },
        ] });
        for (edition, data) in [(Edition::Portable, None), (Edition::Hosted, Some(dir.clone()))] {
            let c = Core::new_with_server_zbx(data, edition, 1, crate::zbx_link::ServerZbx::default());
            assert!(c.prime_changes_state(&msg).await, "{edition:?}: the first PRIME changes what is held");
            let r = c.prime(msg.clone()).await;
            assert_eq!(r["ok"], json!(true), "{edition:?}: {r}");
            assert!(!c.prime_changes_state(&msg).await, "{edition:?}: the same PRIME again changes nothing");
            let mut without = msg.clone();
            without["clusters"][0].as_object_mut().unwrap().remove("authHeader");
            assert!(!c.prime_changes_state(&without).await, "{edition:?}: nor one that leaves the held credential out");
            let mut regrouped = msg.clone();
            regrouped["clusters"][0]["zabbixGroups"] = json!(["ops"]);
            assert!(c.prime_changes_state(&regrouped).await, "{edition:?}: Zabbix groups changed");
        }
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Only a core with no config file of its own takes the certificate switch from a PRIME;
    /// there, moving it either way is a change, and absent means off.
    #[tokio::test]
    async fn moving_the_certificate_switch_is_a_change() {
        let c = Core::new_with_rounds(None, Edition::Portable, 1);
        assert!(c.config_hint.is_none(), "the test binary is started without --config");
        assert!(!c.pins.accept_all());
        let prime = |accept: Option<bool>| { let mut m = json!({ "clusters": [], "readOnly": true });
                                             if let Some(a) = accept { m["acceptAllCertificates"] = json!(a); } m };
        assert!(!c.prime_changes_state(&prime(None)).await, "off, and absent means off");
        assert!(!c.prime_changes_state(&prime(Some(false))).await);
        assert!(c.prime_changes_state(&prime(Some(true))).await, "turning it on");
        c.pins.set_accept_all(true);
        assert!(!c.prime_changes_state(&prime(Some(true))).await, "on, and the page says on");
        assert!(c.prime_changes_state(&prime(Some(false))).await, "turning it off");
        assert!(c.prime_changes_state(&prime(None)).await, "absent turns it off");
    }
}
