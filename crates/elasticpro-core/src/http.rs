//! Elasticsearch HTTP transport with exact error reporting.
//!
//! A browser's `fetch()` hides *why* a connection failed. Here every failure is
//! classified — refused, timed out, DNS, TLS untrusted (with the certificate to look
//! at), pin mismatch, tunnel down (with the tunnel's own reason) — and the response
//! carries a `kind` the UI can act on, plus a one-line `help`.

use crate::guard::{write_guard, Writes};
use crate::ssh::{Tunnel, TunnelState};
use crate::tls::{PinStore, PinningVerifier, TlsMode, MARK_PIN_MISMATCH, MARK_UNTRUSTED};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

#[derive(Clone, Debug, Serialize, Deserialize, Default)]
#[serde(rename_all = "camelCase")]
pub struct ClusterSpec {
    pub id: String,
    /// The name people know it by. Only used to name what the core creates for it — a
    /// Zabbix host — never to find it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub url: String,
    #[serde(default)]
    pub auth_header: Option<String>,
    /// jump host id, or none for a direct route
    #[serde(default)]
    pub via: Option<String>,
    #[serde(default)]
    pub tls: Option<String>,
    /// Zabbix user groups whose members may see this cluster. Only a scoped account — a
    /// Zabbix User — reads it; see `auth::scope_allows`.
    #[serde(default)]
    pub zabbix_groups: Vec<String>,
    /// The config's `logIndexPattern`: which indices the ILM-assignment check reads. The
    /// fleet poller builds the same request the page used to, so it needs the same input.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_index_pattern: Option<String>,
    /// The config's `timeField` and `delayFields`: the only fields a display link's log-delay
    /// measurement may name for this cluster (`auth::DelayShape`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub time_field: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub delay_fields: Option<crate::auth::DelayFields>,
    /// The config's `logTimeZone` (a Zabbix cluster's: its overlay's): `UTC`, an IANA name, or
    /// absent = detect from the devices (`logdelay::tz::LogTimeZone`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_time_zone: Option<String>,
    /// The config's `collection` (a Zabbix cluster's: its overlay's): what may be asked of the
    /// cluster and when its heavy jobs may run (`collection::Collection`). Absent = all on.
    /// Checked as it is read (PRIME, primed.json): a value that does not pass `collection::check`
    /// is everything on, no window.
    #[serde(default, deserialize_with = "crate::collection::de_checked", skip_serializing_if = "crate::collection::Collection::is_default")]
    pub collection: crate::collection::Collection,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct EsRequest {
    pub cluster_id: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default = "default_method")]
    pub method: String,
    #[serde(default = "default_path")]
    pub path: String,
    #[serde(default)]
    pub body: Option<String>,
    #[serde(default)]
    pub timeout_ms: Option<u64>,
    /// `Some` = override (also `Some(None)`-like empty string for "no auth" probes);
    /// absent = use the primed credential.
    #[serde(default)]
    pub auth_header: Option<String>,
    /// Set only for a request a person asked for in the UI (a console request, a snapshot
    /// action). On its own it grants nothing — the session must also be unlocked
    /// (`WRITE_UNLOCK`). See `guard`.
    #[serde(default)]
    pub allow_writes: bool,
    /// Who asked: `poller:<key>`, `page:<id>`, `console`, … Recorded with the request and
    /// carried to Elasticsearch as `X-Opaque-Id`, so a query of ours can be found in the
    /// cluster's task list and told apart from everyone else's.
    #[serde(default)]
    pub origin: Option<String>,
    /// Set by the core for each request it sends; never read from the wire.
    #[serde(skip)]
    pub opaque_id: Option<String>,
    /// The signed-in person behind a page's request, set by the core from the session;
    /// never read from the wire. Recorded with the request, and part of the abort key so
    /// one person leaving a page cannot cancel another's requests from the same page.
    #[serde(skip)]
    pub user: Option<String>,
    /// How old an answer from the read cache may be, in milliseconds. `0` asks the cluster
    /// whatever is cached (the Reload button); absent takes ES_READ_CACHE_SECONDS. It can
    /// only shorten that, never lengthen it.
    #[serde(default)]
    pub max_age_ms: Option<u64>,
    /// What a person is doing, where it decides how the request is handled: one of
    /// `fleet::policy::GAP_EXEMPT` (the REST console)
    /// is never held by the duplicate-request gap nor answered from another's reading. Named
    /// by the page; ignored for a display link.
    #[serde(default)]
    pub purpose: Option<String>,
    /// Who this request is for, decided by the code path that built it — `es()` for a
    /// person, the poller and the core's own jobs for themselves. Never read from the wire:
    /// `origin` is the client's to name, and a page calling itself `poller:x` stays a page.
    #[serde(skip)]
    pub class: crate::gate::Class,
    /// Set only by the ES task reaper, for a `POST /_tasks/<id>/_cancel` on a task it has
    /// just verified as ours and read-only. See `guard::Writes::VerifiedTaskCancel`. Never
    /// read from the wire, and even when set it permits that one path shape and nothing else.
    #[doc(hidden)]
    #[serde(skip)]
    pub verified_cancel: bool,
    /// Set only by `history_store` for a request to the history store: its index prefix. The
    /// core then sends it to the store's own address with the store's own credential —
    /// whatever `cluster_id` says — under `guard::history_guard`, never under the monitored
    /// clusters' guard. Never read from the wire.
    #[doc(hidden)]
    #[serde(skip)]
    pub history_prefix: Option<String>,
}

impl Default for EsRequest {
    fn default() -> EsRequest {
        EsRequest {
            cluster_id: String::new(),
            url: None,
            method: default_method(),
            path: default_path(),
            body: None,
            timeout_ms: None,
            auth_header: None,
            allow_writes: false,
            origin: None,
            opaque_id: None,
            user: None,
            max_age_ms: None,
            purpose: None,
            class: crate::gate::Class::default(),
            verified_cancel: false,
            history_prefix: None,
        }
    }
}

/// The `timeout` a search of the core's own jobs carries, from the client's limit for that
/// same request: five sixths of it (25 s under a 30 s limit, 91.665 s under the volume's 110 s).
/// Elasticsearch then stops the search a little before we would give up on it, and answers
/// what it has with `timed_out: true` (`volume::collect::partial_answer`: kept, not final, asked
/// again) instead of working on for nobody. Never `terminate_after`: counts stay exact.
pub fn search_timeout_ms(client_ms: u64) -> u64 {
    client_ms / 6 * 5
}

impl EsRequest {
    /// This search with its body's `timeout` set from its own `timeout_ms` (`search_timeout_ms`),
    /// the client limit taken as the gate's ceiling where it asks for more (the gate clamps it
    /// there, `gate::Limits::max_timeout_ms`). Call it after `timeout_ms` is set. A request
    /// without a limit or without a JSON object body is left as it is.
    pub fn with_search_timeout(mut self) -> EsRequest {
        let Some(client) = self.timeout_ms else { return self };
        let client = client.min(crate::gate::Limits::default().max_timeout_ms);
        let parsed = self.body.as_deref().and_then(|b| serde_json::from_str::<Value>(b).ok());
        if let Some(Value::Object(mut m)) = parsed {
            m.insert("timeout".into(), json!(format!("{}ms", search_timeout_ms(client))));
            self.body = Some(Value::Object(m).to_string());
        }
        self
    }
}

fn default_method() -> String {
    "GET".into()
}
fn default_path() -> String {
    "/".into()
}

struct CachedClient {
    client: reqwest::Client,
    verifier: Arc<PinningVerifier>,
    signature: String,
}

pub struct Transport {
    pins: Arc<PinStore>,
    clients: Mutex<HashMap<String, Arc<CachedClient>>>,
}

pub struct Route<'a> {
    pub tunnel: Option<(&'a Arc<Tunnel>, u16)>,
    pub tls: TlsMode,
}

/// Response bytes being read from clusters at once, all requests together, counted in KiB.
///
/// A body is charged before it is read when its length is declared, and chunk by chunk
/// when it is not, and the charge is given back when the request is done. One answer
/// larger than the whole budget is refused rather than waited for: it could never fit.
pub struct ByteBudget {
    sem: Arc<tokio::sync::Semaphore>,
    total_kib: u32,
}

const KIB: u64 = 1024;

impl ByteBudget {
    pub fn new(bytes: u64) -> ByteBudget {
        let total_kib = (bytes / KIB).clamp(1024, u32::MAX as u64 / 2) as u32;
        ByteBudget { sem: Arc::new(tokio::sync::Semaphore::new(total_kib as usize)), total_kib }
    }
    pub fn total_bytes(&self) -> u64 {
        self.total_kib as u64 * KIB
    }
    pub fn in_use_bytes(&self) -> u64 {
        (self.total_kib as u64).saturating_sub(self.sem.available_permits() as u64) * KIB
    }
}

/// How much of an answer a request may bring back, and where the bytes are charged.
pub struct BodyLimit<'a> {
    pub cap_bytes: u64,
    /// The config.txt key that sets `cap_bytes`, for the refusal's hint.
    pub setting: &'static str,
    pub budget: Option<&'a ByteBudget>,
}

impl BodyLimit<'_> {
    /// No cap and no budget: for callers that read small, known answers.
    pub fn unlimited() -> BodyLimit<'static> {
        BodyLimit { cap_bytes: u64::MAX, setting: "", budget: None }
    }
}

/// Why a body was not read to the end.
enum BodyStop {
    /// Bigger than the cap (`declared` when Content-Length said so up front).
    TooLarge { declared: Option<u64> },
    /// Bigger than the whole in-flight budget.
    OverBudget,
    /// The deadline passed while waiting for budget.
    BudgetWait,
    Transport(reqwest::Error),
}

fn mb(b: u64) -> String {
    format!("{:.0} MB", b as f64 / (1024.0 * 1024.0))
}

/// The two refusals that need no socket: a path the URL parser would rewrite, and a write
/// the guard does not allow. Checked here and again by `request`, which is the chokepoint;
/// the core asks first so a refused request never waits for a slot.
pub fn refuse_early(req: &EsRequest, base_url: &str, writes: Writes) -> Option<Value> {
    let method = req.method.to_ascii_uppercase();
    let path = if req.path.starts_with('/') { req.path.clone() } else { format!("/{}", req.path) };
    let full = format!("{}{path}", base_url.trim_end_matches('/'));
    // Whitespace and control characters are dropped or rewritten by the URL parser, so the
    // path that was checked would not be the path that was sent. No real request needs
    // them raw; the UI percent-encodes what it sends.
    if path.chars().any(|c| c.is_ascii_control() || c.is_whitespace()) {
        return Some(json!({ "ok": false, "status": 0, "kind": "bad_request", "url": full, "tookMs": 0,
                            "message": "the path holds a space or a control character — percent-encode it" }));
    }
    let refused = if matches!(writes, Writes::HistoryRead | Writes::HistoryWrite) {
        crate::guard::history_guard(writes, req.history_prefix.as_deref().unwrap_or(""), &method, &path, req.body.as_deref())
    } else {
        write_guard(writes, &method, &path)
    };
    refused.map(|msg| json!({ "ok": false, "status": 0, "kind": "blocked_readonly", "message": msg, "url": full, "tookMs": 0 }))
}

/// Read a body in chunks, stopping at the cap, charging the byte budget as it goes.
async fn read_body(res: &mut reqwest::Response, limit: &BodyLimit<'_>, deadline: Instant, head: bool) -> Result<Vec<u8>, BodyStop> {
    // A HEAD answer's Content-Length is the size its GET would have; no body follows.
    let declared = if head { None } else { res.content_length() };
    if let Some(n) = declared {
        if n > limit.cap_bytes {
            return Err(BodyStop::TooLarge { declared: Some(n) });
        }
    }
    let mut held: Option<tokio::sync::OwnedSemaphorePermit> = None;
    let mut held_kib: u32 = 0;
    // Charge `want` bytes in all, waiting for budget no later than the deadline.
    async fn charge(b: &ByteBudget, held: &mut Option<tokio::sync::OwnedSemaphorePermit>, held_kib: &mut u32, want: u64, deadline: Instant) -> Result<(), BodyStop> {
        let want_kib = want.div_ceil(KIB).max(1);
        if want_kib > b.total_kib as u64 {
            return Err(BodyStop::OverBudget);
        }
        let more = want_kib as u32 - (*held_kib).min(want_kib as u32);
        if more == 0 {
            return Ok(());
        }
        let p = tokio::time::timeout_at(deadline.into(), b.sem.clone().acquire_many_owned(more)).await
            .map_err(|_| BodyStop::BudgetWait)?
            .map_err(|_| BodyStop::BudgetWait)?;
        match held {
            Some(h) => h.merge(p),
            None => *held = Some(p),
        }
        *held_kib += more;
        Ok(())
    }
    if let Some(b) = limit.budget {
        charge(b, &mut held, &mut held_kib, declared.unwrap_or(64 * KIB), deadline).await?;
    }
    let mut buf: Vec<u8> = Vec::with_capacity(declared.unwrap_or(16 * KIB).min(8 * 1024 * KIB) as usize);
    loop {
        let chunk = match tokio::time::timeout_at(deadline.into(), res.chunk()).await {
            Ok(Ok(Some(c))) => c,
            Ok(Ok(None)) => break,
            Ok(Err(e)) => return Err(BodyStop::Transport(e)),
            // reqwest's own timeout covers the body; this is its backstop.
            Err(_) => return Err(BodyStop::BudgetWait),
        };
        let total = buf.len() as u64 + chunk.len() as u64;
        if total > limit.cap_bytes {
            return Err(BodyStop::TooLarge { declared: None });
        }
        if let Some(b) = limit.budget {
            if total > held_kib as u64 * KIB {
                // Grow by doubling, so a long body is charged in a handful of steps.
                let want = total.max(held_kib as u64 * KIB * 2).min(limit.cap_bytes).max(total);
                charge(b, &mut held, &mut held_kib, want, deadline).await?;
            }
        }
        buf.extend_from_slice(&chunk);
    }
    drop(held);
    Ok(buf)
}

/// In a connect error that came from [`GuardedResolver`] or [`guarded_redirects`]: the address
/// rules refused it, so the answer says `address_refused`, not a network failure.
pub const MARK_ADDRESS_REFUSED: &str = "ElasticPro refused the address";

/// The resolver of a client that reaches a cluster directly: it resolves the name as the
/// default one would, then keeps only the addresses [`crate::compliance::judge_ip`] passes —
/// never link-local, and inside `ALLOWED_CLUSTER_CIDRS` when it is set. The check is on the
/// address the socket connects to, so a name whose answer changes after it was saved (or a
/// short-TTL name that answers differently the second time) cannot reach what was refused.
pub struct GuardedResolver {
    pub allowed: &'static [String],
}

/// Keep the addresses that pass; an error naming them when none does.
pub fn guard_addrs(host: &str, addrs: Vec<std::net::SocketAddr>, allowed: &[String]) -> Result<Vec<std::net::SocketAddr>, String> {
    let mut why = None;
    let good: Vec<_> = addrs.into_iter().filter(|a| match crate::compliance::judge_ip(a.ip(), allowed) {
        Ok(()) => true,
        Err(e) => { why.get_or_insert(e); false }
    }).collect();
    if good.is_empty() {
        return Err(format!("{MARK_ADDRESS_REFUSED}: {host} resolves to {}", why.unwrap_or_else(|| "no address".into())));
    }
    Ok(good)
}

impl reqwest::dns::Resolve for GuardedResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let allowed = self.allowed;
        let host = name.as_str().to_string();
        type BoxError = Box<dyn std::error::Error + Send + Sync>;
        Box::pin(async move {
            let h = host.clone();
            let looked_up = tokio::task::spawn_blocking(move || {
                use std::net::ToSocketAddrs as _;
                (h.as_str(), 0).to_socket_addrs().map(|i| i.collect::<Vec<_>>())
            }).await;
            let addrs = match looked_up {
                Ok(Ok(a)) => a,
                Ok(Err(e)) => return Err::<reqwest::dns::Addrs, BoxError>(Box::new(e)),
                Err(e) => return Err(Box::new(e)),
            };
            match guard_addrs(&host, addrs, allowed) {
                Ok(good) => Ok(Box::new(good.into_iter()) as reqwest::dns::Addrs),
                Err(why) => Err(Box::new(std::io::Error::new(std::io::ErrorKind::PermissionDenied, why)) as BoxError),
            }
        })
    }
}

/// A redirect is followed (at most `max` hops) only to an address that passes the same rules:
/// a literal address in the new URL is judged here; a name is judged by the resolver when the
/// client connects to it (directly), or on the jump host's side (routed). `max` 0: none.
pub fn guarded_redirects(max: usize, allowed: &'static [String]) -> reqwest::redirect::Policy {
    if max == 0 {
        return reqwest::redirect::Policy::none();
    }
    reqwest::redirect::Policy::custom(move |attempt| {
        if attempt.previous().len() > max {
            return attempt.error(format!("too many redirects (more than {max})"));
        }
        match crate::compliance::check_request_address(attempt.url().as_str(), allowed) {
            Ok(()) => attempt.follow(),
            Err(why) => attempt.error(format!("{MARK_ADDRESS_REFUSED}: a redirect to {why}")),
        }
    })
}

pub fn host_key(url: &str) -> String {
    match reqwest::Url::parse(url) {
        Ok(u) => format!(
            "{}:{}",
            u.host_str().unwrap_or(""),
            u.port_or_known_default().unwrap_or(9200)
        ),
        Err(_) => url.to_string(),
    }
}

impl Transport {
    pub fn new(pins: Arc<PinStore>) -> Transport {
        Transport { pins, clients: Mutex::new(HashMap::new()) }
    }

    pub fn forget_clients(&self) {
        self.clients.lock().clear();
    }

    /// Housekeeping: forget the cached client of every cluster that is not in `keep` (it is
    /// built again on the next request, so this costs nothing but a handshake). With
    /// `dry_run` it only counts.
    pub fn prune_clients(&self, keep: &std::collections::HashSet<String>, dry_run: bool) -> usize {
        let mut m = self.clients.lock();
        let n = m.keys().filter(|c| !keep.contains(*c)).count();
        if !dry_run {
            m.retain(|c, _| keep.contains(c));
        }
        n
    }

    fn client_for(&self, cluster: &str, url: &str, route: &Route<'_>) -> Result<Arc<CachedClient>, String> {
        let hk = host_key(url);
        let signature = format!("{hk}|{:?}|{:?}", route.tls, route.tunnel.map(|(_, p)| p));
        if let Some(c) = self.clients.lock().get(cluster) {
            if c.signature == signature {
                return Ok(c.clone());
            }
        }
        // The history store decides by its own TLS setting only, and never follows a redirect:
        // a redirect would resend its credential and body to wherever the answer points.
        let store = cluster == crate::history_store::STORE_ID;
        let verifier = if store { PinningVerifier::own_mode(self.pins.clone(), route.tls, hk) } else { PinningVerifier::new(self.pins.clone(), route.tls, hk) };
        let allowed = crate::compliance::allowed_cached();
        let mut b = reqwest::Client::builder()
            .use_preconfigured_tls(verifier.client_config())
            .connect_timeout(Duration::from_secs(10))
            .pool_idle_timeout(Duration::from_secs(60))
            .redirect(guarded_redirects(if store { 0 } else { 3 }, allowed))
            .no_proxy()
            .user_agent(format!("ElasticPro-Desktop/{}", crate::VERSION));
        match route.tunnel {
            // socks5h: the jump host resolves the name, on its side; only literal addresses
            // (the URL and each redirect) are judged here.
            Some((_, port)) => b = b.proxy(reqwest::Proxy::all(format!("socks5h://127.0.0.1:{port}")).map_err(|e| e.to_string())?),
            // Direct: the address the socket connects to is judged (compliance.rs).
            None => b = b.dns_resolver(Arc::new(GuardedResolver { allowed })),
        }
        let client = b.build().map_err(|e| e.to_string())?;
        let cc = Arc::new(CachedClient { client, verifier, signature });
        self.clients.lock().insert(cluster.to_string(), cc.clone());
        Ok(cc)
    }

    /// Send one request and read its answer, within `limit`.
    pub async fn request(
        &self,
        req: &EsRequest,
        base_url: &str,
        auth: Option<&str>,
        writes: Writes,
        route: Route<'_>,
        limit: &BodyLimit<'_>,
    ) -> Value {
        let method = req.method.to_ascii_uppercase();
        let path = if req.path.starts_with('/') { req.path.clone() } else { format!("/{}", req.path) };
        let base = base_url.trim_end_matches('/');
        let full = format!("{base}{path}");

        if let Some(refused) = refuse_early(req, base_url, writes) {
            return refused;
        }
        // COMPLIANCE_MODE=strict: no credential crosses the network in plain text (compliance.rs).
        if crate::compliance::strict() && crate::compliance::plain_credential(base, auth.is_some_and(|a| !a.is_empty())) {
            return json!({ "ok": false, "status": 0, "kind": "compliance_refused", "url": full, "tookMs": 0,
                           "message": "COMPLIANCE_MODE=strict refuses sending a credential over http:// — use https:// for this cluster" });
        }
        // A link-local address (cloud metadata) is never a cluster, and ALLOWED_CLUSTER_CIDRS
        // holds even when the config was edited by hand: an address written in the URL is
        // judged here, a name where the client resolves it (direct) — see client_for.
        if let Err(why) = crate::compliance::check_request_address(base, crate::compliance::allowed_cached()) {
            return json!({ "ok": false, "status": 0, "kind": "address_refused", "url": full, "tookMs": 0,
                           "message": format!("this address is refused: {why}") });
        }
        if let Some((t, _)) = route.tunnel {
            // fail fast with the tunnel's own words if it is known to be down and backing off
            if let TunnelState::Down { error, kind } = t.state() {
                if t.backing_off() {
                    return tunnel_failure(&full, t, &error, &kind);
                }
            }
        }
        let cc = match self.client_for(&req.cluster_id, base, &route) {
            Ok(c) => c,
            Err(e) => return json!({ "ok": false, "status": 0, "kind": "client_error", "message": e, "url": full, "tookMs": 0 }),
        };
        let m = match reqwest::Method::from_bytes(method.as_bytes()) {
            Ok(m) => m,
            Err(_) => return json!({ "ok": false, "status": 0, "kind": "bad_method", "message": format!("bad method {method}"), "url": full }),
        };
        let timeout = Duration::from_millis(req.timeout_ms.unwrap_or(15000));
        let mut rb = cc
            .client
            .request(m.clone(), &full)
            .timeout(timeout)
            .header("Accept", "application/json");
        if let Some(id) = req.opaque_id.as_deref() {
            rb = rb.header("X-Opaque-Id", id);
        }
        if let Some(a) = auth.filter(|a| !a.is_empty()) {
            rb = rb.header("Authorization", a);
        }
        if let Some(body) = req.body.as_ref().filter(|_| m != reqwest::Method::GET && m != reqwest::Method::HEAD) {
            rb = rb.header("Content-Type", content_type(&path, body)).body(body.clone());
        }
        let started = Instant::now();
        match rb.send().await {
            Ok(mut res) => {
                let status = res.status();
                // A cluster that sheds load says how long to wait (429/503 `Retry-After`, in
                // seconds): the report collector's controller honours it.
                let retry_after_s = res.headers().get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok()).and_then(|s| s.trim().parse::<u64>().ok());
                let body = read_body(&mut res, limit, started + timeout + Duration::from_secs(1), m == reqwest::Method::HEAD).await;
                drop(res);
                let took = started.elapsed().as_millis() as u64;
                let body = match body {
                    Ok(b) => b,
                    Err(BodyStop::Transport(e)) => {
                        let mut out = classify(&e, &full, &cc, route.tunnel.map(|(t, _)| t));
                        out["tookMs"] = json!(took);
                        return out;
                    }
                    Err(BodyStop::BudgetWait) => {
                        return json!({ "ok": false, "status": 0, "kind": "timeout", "url": full, "tookMs": took,
                            "message": "Request timed out while waiting for memory to read the answer into",
                            "help": "Many large answers were being read at once. Try again; if it keeps happening, narrow the request." });
                    }
                    Err(BodyStop::OverBudget) => {
                        return json!({ "ok": false, "status": 0, "httpStatus": status.as_u16(), "kind": "response_too_large", "url": full, "tookMs": took,
                            "limitBytes": limit.budget.map(|b| b.total_bytes()),
                            "message": format!("the answer is larger than the {} ElasticPro may hold in answers at once; nothing of it is shown",
                                               mb(limit.budget.map(|b| b.total_bytes()).unwrap_or(0))),
                            "help": "Narrow the request (filter_path, a smaller size, fewer indices). The budget is a share of the core's memory limit (CORE_MEM_LIMIT)." });
                    }
                    Err(BodyStop::TooLarge { declared }) => {
                        let mut out = json!({ "ok": false, "status": 0, "httpStatus": status.as_u16(), "kind": "response_too_large", "url": full, "tookMs": took,
                            "limitBytes": limit.cap_bytes,
                            "message": format!("the answer is larger than {}{}; it was not read, and nothing of it is shown", mb(limit.cap_bytes),
                                               declared.map(|d| format!(" (the cluster announced {})", mb(d))).unwrap_or_default()),
                            "help": format!("Narrow the request (filter_path, a smaller size, fewer indices){}.",
                                            if limit.setting.is_empty() { String::new() } else { format!(", or raise {} in config.txt", limit.setting) }) });
                        if let Some(d) = declared {
                            out["declaredBytes"] = json!(d);
                        }
                        return out;
                    }
                };
                let ok = status.is_success();
                let mut out = json!({
                    "ok": ok, "status": status.as_u16(), "statusText": status.canonical_reason().unwrap_or(""),
                    "tookMs": took, "url": full, "kind": if ok { "ok" } else { "http_error" },
                    "message": if ok { String::new() } else { format!("HTTP {} {}", status.as_u16(), status.canonical_reason().unwrap_or("")) },
                    "bytes": body.len(),
                });
                if let Some(s) = retry_after_s.filter(|_| !ok) {
                    out["retryAfterS"] = json!(s);
                }
                // Parsed straight from the bytes: no second copy of the body as text unless
                // it is not JSON.
                match serde_json::from_slice::<Value>(&body) {
                    Ok(j) => out["json"] = j,
                    Err(_) => {
                        out["json"] = Value::Null;
                        out["text"] = Value::String(String::from_utf8_lossy(&body).into_owned());
                    }
                }
                out
            }
            Err(e) => {
                let took = started.elapsed().as_millis() as u64;
                let mut out = classify(&e, &full, &cc, route.tunnel.map(|(t, _)| t));
                out["tookMs"] = json!(took);
                out
            }
        }
    }
}

/// The ndjson endpoints are decided by the endpoint, not by what the body looks like:
/// every `_msearch` / `_bulk` body begins with a `{` header line, so sniffing the first
/// character labels them `application/json` and Elasticsearch refuses them.
fn content_type(path: &str, body: &str) -> &'static str {
    let bare = path.split('?').next().unwrap_or("");
    let ndjson_endpoint = bare
        .rsplit('/')
        .find(|seg| !seg.is_empty())
        .map(|last| matches!(last, "_bulk" | "_msearch"))
        .unwrap_or(false)
        || bare.ends_with("_msearch/template")
        || bare.ends_with("_bulk/stream");
    if ndjson_endpoint {
        return "application/x-ndjson";
    }
    if body.trim_start().starts_with('{') || body.trim_start().starts_with('[') {
        "application/json"
    } else {
        "application/x-ndjson"
    }
}

fn tunnel_failure(url: &str, t: &Arc<Tunnel>, error: &str, kind: &str) -> Value {
    let mut v = json!({
        "ok": false, "status": 0, "url": url, "kind": "tunnel_error", "tunnelKind": kind,
        "message": format!("Jump host {}: {}", t.spec.id, error),
        "tunnel": t.status_json(None),
        "help": tunnel_help(kind),
    });
    if kind == "hostkey_unknown" || kind == "hostkey_mismatch" {
        if let Some((fp, kt)) = t.offered_hostkey() {
            v["hostKey"] = json!({ "jumpId": t.spec.id, "fingerprint": fp, "keyType": kt,
                                   "pinned": t.status_json(None)["hostKeyPinned"] });
        }
    }
    v
}

fn tunnel_help(kind: &str) -> &'static str {
    match kind {
        "hostkey_unknown" => "First contact with this jump host. Compare the fingerprint with `ssh-keygen -lf /etc/ssh/ssh_host_ed25519_key.pub` on the jump host, then Trust it.",
        "hostkey_mismatch" => "The jump host presents a different key than the one pinned. Either it was reinstalled (untrust the old key in Config → Trust) or something sits between you and it.",
        "passphrase_needed" => "The private key is encrypted. Enter its passphrase — it is kept in memory for this session only.",
        "passphrase_wrong" => "That passphrase did not decrypt the key. Try again.",
        "auth_failed" => "The jump host did not accept the key. Check the user name, that the public key is in that user's authorized_keys, and that the key file is the matching private half.",
        "key_unreadable" => "The key file could not be read or parsed. OpenSSH (id_ed25519 / id_rsa) format is expected; PuTTY .ppk must be exported to OpenSSH format first.",
        "no_auth" => "Give the jump host a keyFile (or a session password) in clusters.yaml.",
        "connect" => "TCP to the jump host's SSH port failed. Firewall, wrong host/port, or the jump host is down.",
        "forward" => "The SSH session is up but the jump host refused to open a connection to the cluster: PermitOpen / permitopen restrictions, or the cluster is unreachable from there.",
        _ => "",
    }
}

fn classify(e: &reqwest::Error, url: &str, cc: &CachedClient, tunnel: Option<&Arc<Tunnel>>) -> Value {
    let dbg = format!("{e:?}");
    let chain = {
        let mut s = e.to_string();
        let mut src: Option<&dyn std::error::Error> = std::error::Error::source(e);
        while let Some(x) = src {
            s.push_str(" | ");
            s.push_str(&x.to_string());
            src = x.source();
        }
        s
    };
    let hk = cc.verifier_key();
    let cert = cc.verifier_pins().last_seen(&hk);
    let lower = chain.to_lowercase();

    let (kind, message, help): (&str, String, &str) = if chain.contains(MARK_ADDRESS_REFUSED) {
        ("address_refused", short(&chain),
         "A link-local address (cloud metadata) is never a cluster; ALLOWED_CLUSTER_CIDRS (config.txt) lists the ranges a cluster may be in.")
    } else if e.is_timeout() {
        ("timeout", "Request timed out".into(), "No answer in time. The cluster may be slow, or a firewall drops packets silently.")
    } else if dbg.contains(MARK_UNTRUSTED) || lower.contains(MARK_UNTRUSTED.to_lowercase().as_str()) {
        ("tls_untrusted",
         "The certificate is not trusted by the OS store and has not been pinned yet.".into(),
         "Press Trust to pin this certificate (SHA-256 shown). The app will then accept exactly this certificate for this address, and refuse a different one.")
    } else if dbg.contains(MARK_PIN_MISMATCH) || lower.contains(MARK_PIN_MISMATCH.to_lowercase().as_str()) {
        ("tls_pin_mismatch",
         "The certificate CHANGED since it was pinned. Credential not sent.".into(),
         "If the certificate was rotated on purpose, untrust the old pin (Config → Trust) and trust the new one. If not, stop and check the path to this cluster.")
    } else if lower.contains("proxy") || lower.contains("socks") {
        let (m, k) = match tunnel {
            Some(t) => match t.state() {
                TunnelState::Down { error, kind } => (error, kind),
                TunnelState::Connecting => ("still connecting".to_string(), "connecting".into()),
                _ => ("could not open a connection to the cluster through the jump host".to_string(), "forward".into()),
            },
            None => ("SOCKS proxy failure".into(), "socks".into()),
        };
        if let Some(t) = tunnel {
            return tunnel_failure(url, t, &m, &k);
        }
        ("tunnel_error", m, "")
    } else if lower.contains("certificate") || lower.contains("handshake") || lower.contains("tls") || lower.contains("ssl") {
        ("tls_error", format!("TLS handshake failed: {}", short(&chain)),
         "The server and the app could not agree on TLS (version/cipher), or the certificate is malformed. Check xpack.security.http.ssl.supported_protocols.")
    } else if lower.contains("connection refused") {
        ("connection_refused", "Connection refused — nothing is listening on that port.".into(), "Not a certificate problem. Check the port and that Elasticsearch is running.")
    } else if lower.contains("dns") || lower.contains("failed to lookup") || lower.contains("name or service not known") || lower.contains("no such host") {
        ("dns", "DNS cannot resolve that hostname.".into(), "For a cluster behind a jump host the name is resolved ON the jump host; use the name or IP the jump host knows.")
    } else if lower.contains("unreachable") || lower.contains("no route") {
        ("unreachable", "No route to that address from this machine.".into(), "Wrong network, or this cluster should be routed via a jump host (`via:` in clusters.yaml).")
    } else if lower.contains("reset") || lower.contains("broken pipe") || lower.contains("eof") || lower.contains("connection closed") {
        ("connection_reset", "The connection was closed before an HTTP response.".into(), "Often plain HTTP sent to a TLS port or the reverse — check the scheme.")
    } else if e.is_connect() {
        ("network", format!("Could not connect: {}", short(&chain)), "")
    } else {
        ("unknown", short(&chain), "")
    };

    let mut v = json!({ "ok": false, "status": 0, "url": url, "kind": kind, "message": message, "help": help, "detail": short(&chain) });
    if kind == "tls_untrusted" || kind == "tls_pin_mismatch" || kind == "tls_error" {
        if let Some(c) = cert {
            v["cert"] = serde_json::to_value(&c).unwrap_or(Value::Null);
        }
        if let Some(pin) = cc.verifier_pins().cert_pin(&hk) {
            v["pinned"] = json!(pin.sha256);
        }
    }
    v
}

fn short(s: &str) -> String {
    let s = s.replace('\n', " ");
    if s.len() > 300 { format!("{}…", &s[..300]) } else { s }
}

impl CachedClient {
    fn verifier_key(&self) -> String {
        self.verifier.key().to_string()
    }
    fn verifier_pins(&self) -> &Arc<PinStore> {
        self.verifier.pins()
    }
}

#[cfg(test)]
mod search_timeout_tests {
    use super::*;

    #[test]
    fn a_search_stops_on_the_cluster_a_little_before_we_stop_waiting() {
        assert_eq!(search_timeout_ms(30_000), 25_000);
        assert_eq!(search_timeout_ms(110_000), 91_665);
        let r = EsRequest { body: Some(r#"{"size":0,"aggs":{}}"#.into()), timeout_ms: Some(30_000), ..Default::default() }.with_search_timeout();
        let b: Value = serde_json::from_str(r.body.as_deref().unwrap()).unwrap();
        assert_eq!(b["timeout"], "25000ms");
        assert_eq!((b["size"].clone(), b.get("terminate_after")), (json!(0), None), "the body kept, and never cut short by count");
        // Above the gate's ceiling the cluster is given the ceiling's share, so it stops under it.
        let r = EsRequest { body: Some("{}".into()), timeout_ms: Some(120_000), ..Default::default() }.with_search_timeout();
        let ceiling = crate::gate::Limits::default().max_timeout_ms;
        assert_eq!(r.body, Some(format!(r#"{{"timeout":"{}ms"}}"#, search_timeout_ms(ceiling))));
        // No limit, or no JSON object: left as it is.
        let none = EsRequest { body: Some("{}".into()), ..Default::default() }.with_search_timeout();
        assert_eq!(none.body.as_deref(), Some("{}"));
        let text = EsRequest { body: Some("not json".into()), timeout_ms: Some(30_000), ..Default::default() }.with_search_timeout();
        assert_eq!(text.body.as_deref(), Some("not json"));
    }
}

#[cfg(test)]
mod address_guard_tests {
    use super::*;
    use std::io::{Read as _, Write as _};

    fn leak(list: &[&str]) -> &'static [String] {
        Box::leak(list.iter().map(|s| s.to_string()).collect::<Vec<_>>().into_boxed_slice())
    }

    /// One-shot HTTP server on 127.0.0.1 answering every request with `answer`; counts requests.
    fn serve(answer: &'static str) -> (u16, Arc<std::sync::atomic::AtomicUsize>) {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = l.local_addr().unwrap().port();
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let h = hits.clone();
        std::thread::spawn(move || {
            for s in l.incoming().take(4) {
                let Ok(mut s) = s else { continue };
                let mut buf = [0u8; 2048];
                let _ = s.read(&mut buf);
                h.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let _ = s.write_all(answer.as_bytes());
            }
        });
        (port, hits)
    }

    #[test]
    fn only_addresses_that_pass_are_kept_and_none_is_an_error_that_says_why() {
        let a = |s: &str| -> std::net::SocketAddr { s.parse().unwrap() };
        let kept = guard_addrs("x", vec![a("169.254.169.254:0"), a("10.0.0.1:0"), a("[::ffff:169.254.1.1]:0")], &[]).unwrap();
        assert_eq!(kept, vec![a("10.0.0.1:0")]);
        let e = guard_addrs("meta", vec![a("169.254.169.254:0")], &[]).unwrap_err();
        assert!(e.starts_with(MARK_ADDRESS_REFUSED) && e.contains("meta") && e.contains("link-local"), "{e}");
        let list = leak(&["10.0.0.0/8"]);
        assert!(guard_addrs("lo", vec![a("127.0.0.1:0")], list).unwrap_err().contains("outside ALLOWED_CLUSTER_CIDRS"));
        assert!(guard_addrs("in", vec![a("10.9.9.9:0")], list).is_ok());
    }

    #[tokio::test]
    async fn a_name_that_resolves_outside_the_list_is_refused_where_the_client_connects() {
        let (port, hits) = serve("HTTP/1.1 200 OK\r\nconnection: close\r\ncontent-length: 2\r\n\r\n{}");
        // localhost resolves to loopback: outside 10.0.0.0/8, so no socket is opened to it.
        let c = reqwest::Client::builder().no_proxy()
            .dns_resolver(Arc::new(GuardedResolver { allowed: leak(&["10.0.0.0/8"]) })).build().unwrap();
        let e = c.get(format!("http://localhost:{port}/")).send().await.unwrap_err();
        let chain = format!("{e:?}");
        assert!(chain.contains(MARK_ADDRESS_REFUSED), "{chain}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 0, "nothing reached the server");
        // Inside the list: reached.
        let c = reqwest::Client::builder().no_proxy()
            .dns_resolver(Arc::new(GuardedResolver { allowed: leak(&["127.0.0.0/8", "::1/128"]) })).build().unwrap();
        assert_eq!(c.get(format!("http://localhost:{port}/")).send().await.unwrap().status(), 200);
    }

    #[tokio::test]
    async fn the_transport_answers_address_refused_for_a_redirect_and_a_disguised_address() {
        let (port, hits) = serve("HTTP/1.1 302 Found\r\nconnection: close\r\nlocation: http://169.254.169.254/latest/meta-data/\r\ncontent-length: 0\r\n\r\n");
        let t = Transport::new(PinStore::open(None));
        let req = EsRequest { cluster_id: "c1".into(), method: "GET".into(), path: "/".into(), ..Default::default() };
        let direct = || Route { tunnel: None, tls: TlsMode::Auto };
        let out = t.request(&req, &format!("http://127.0.0.1:{port}"), None, Writes::Blocked, direct(), &BodyLimit::unlimited()).await;
        assert_eq!(out["kind"], "address_refused", "{out}");
        assert_eq!(hits.load(std::sync::atomic::Ordering::SeqCst), 1, "the first answer only; the redirect was not followed");
        // Refused before any socket: link-local written in hex.
        let out = t.request(&req, "http://0xa9fea9fe:9200", None, Writes::Blocked, direct(), &BodyLimit::unlimited()).await;
        assert_eq!((out["kind"].as_str(), out["tookMs"].as_u64()), (Some("address_refused"), Some(0)), "{out}");
        // A URL that cannot be read is refused, not sent.
        let out = t.request(&req, "http://exa mple:9200", None, Writes::Blocked, direct(), &BodyLimit::unlimited()).await;
        assert_eq!(out["kind"], "address_refused", "{out}");
    }

    #[tokio::test]
    async fn a_redirect_to_a_refused_address_is_not_followed() {
        let (port, _) = serve("HTTP/1.1 302 Found\r\nconnection: close\r\nlocation: http://0xa9fea9fe/latest/meta-data/\r\ncontent-length: 0\r\n\r\n");
        let c = reqwest::Client::builder().no_proxy().redirect(guarded_redirects(3, leak(&[]))).build().unwrap();
        let e = c.get(format!("http://127.0.0.1:{port}/")).send().await.unwrap_err();
        let chain = format!("{e:?}");
        assert!(e.is_redirect() && chain.contains(MARK_ADDRESS_REFUSED) && chain.contains("169.254.169.254"), "{chain}");
        // A redirect to a passing address is followed (here: back to the same server, which
        // redirects again, until the hop limit).
        let (port2, hits2) = serve("HTTP/1.1 302 Found\r\nconnection: close\r\nlocation: /again\r\ncontent-length: 0\r\n\r\n");
        let e = c.get(format!("http://127.0.0.1:{port2}/")).send().await.unwrap_err();
        assert!(format!("{e:?}").contains("too many redirects"), "{e:?}");
        assert_eq!(hits2.load(std::sync::atomic::Ordering::SeqCst), 4, "the first request and three redirects");
    }
}
