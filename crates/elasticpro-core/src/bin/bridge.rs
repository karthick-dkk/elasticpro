//! HTTP bridge: serves the UI folder and exposes the core's message API at POST /bridge,
//! so the whole app runs in a normal browser without a WebView.
//!
//! Two modes, and the difference matters:
//!
//! * **Development** (default): binds loopback, no authentication. One person, one
//!   machine, nothing else can reach it.
//! * **Hosted** (`ELASTICPRO_BIND` set to a non-loopback address): accounts apply, and the
//!   core authenticates people itself — a first administrator is created on first run and
//!   everyone signs in against `users.json`. An API token identifies a machine.
//!
//! A reverse proxy may still authenticate at the edge and pass a name in `X-Auth-User`.
//! That header is trusted, so it is only as good as the proxy in front of it, and it is
//! now only one of three ways to be somebody rather than the only one — it grants
//! whatever role that name has an account for, and nothing at all if it has none.

use axum::extract::{Query, State};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::IntoResponse;
use axum::{http::HeaderMap, routing::{get, post}, Json, Router};
use elasticpro_core::auth::{Caller, Edition};
use elasticpro_core::fleet::events::{EventsOwner, FleetEvent, Reauth, REVALIDATE};
use elasticpro_core::Core;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::broadcast;
use tower_http::services::ServeDir;

/// The header a trusted proxy sets after authenticating the user.
pub const USER_HEADER: &str = "x-auth-user";

/// The session cookie. The browser holds the session only as this: `HttpOnly`, so no
/// script — ours or one injected into the page — can read it; `Secure`, so it travels
/// only over TLS; `SameSite=Strict`, so another site cannot make the browser send it
/// (which is also what keeps cookie-authenticated POSTs to /bridge safe from forgery).
/// The session itself lives on the server (`sessions.json`, token hashes only); nothing
/// about it is ever written to localStorage or sessionStorage.
///
/// A person's cookie lives exactly as long as the session may (`Core::session_cookie_max_age`,
/// the absolute lifetime, 24 hours by default): the server ends it then whatever the browser
/// holds, and the browser forgets it at the same moment.
const SESSION_COOKIE: &str = "ep_session";
/// A display link's (Play's) cookie: the TV's session lives as long as its link, which the
/// server checks at every request, so the browser keeps it as long as browsers honour.
const DISPLAY_COOKIE_MAX_AGE: u64 = 400 * 86400;

fn session_cookie(headers: &HeaderMap) -> Option<String> {
    headers.get_all(axum::http::header::COOKIE).iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|kv| kv.trim().split_once('='))
        .find(|(k, _)| *k == SESSION_COOKIE)
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| !v.is_empty() && v.len() <= 128 && v.bytes().all(|b| b.is_ascii_hexdigit()))
}

fn set_cookie(token: &str, max_age: u64) -> String {
    format!("{SESSION_COOKIE}={token}; Path=/; HttpOnly; Secure; SameSite=Strict; Max-Age={max_age}")
}

/// Message types that change something and are therefore audited by user.
const AUDITED: &[&str] = &["ES", "WRITE_UNLOCK", "TRUST_CERT", "UNTRUST_CERT", "TRUST_HOSTKEY",
                           "UNTRUST_HOSTKEY", "CONFIG_WRITE", "FILE_WRITE", "CLUSTER_SAVE", "ZABBIX_CLUSTER_SAVE", "ZABBIX_CONFLICT_DECIDE", "AUTOMATIONS_SAVE", "FORGET",
                           "ZABBIX_ROLEMAP_SET", "CREDENTIAL_SET", "CREDENTIAL_CLEAR", "CREDENTIAL_PROMOTE",
                           "ZABBIX_LINK_SET", "ZABBIX_PAIR_BEGIN", "ZABBIX_UNPAIR",
                           "HOUSEKEEPING_RUN"];

struct App {
    core: Arc<Core>,
    /// Single sign-on: ELASTICPRO_PROXY_AUTH is on (an authenticating proxy is in front). The
    /// X-Auth-User of a trusted proxy (ELASTICPRO_TRUSTED_PROXIES, or nginx by name) is
    /// believed, and nobody it did not vouch for signs in or uses a session. Off by default.
    proxy_auth: bool,
}

/// Whether an `X-Auth-User` header names the caller. Only when an operator said an
/// authenticating proxy sets it (ELASTICPRO_PROXY_AUTH), and only from a proxy this core
/// trusts — one in ELASTICPRO_TRUSTED_PROXIES, or the default proxy by name (compose's
/// `nginx`, as for X-Real-IP), so the `oidc` profile needs no subnet setting. It used to be
/// believed from anyone: nginx filled it from `$remote_user`, which nginx takes from any
/// `Authorization: Basic` header without checking a password once basic auth was gone — so
/// any name, Admin included, was a session for the asking.
fn proxy_auth_enabled() -> bool {
    std::env::var("ELASTICPRO_PROXY_AUTH").is_ok_and(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes"))
}

fn main() {
    // config.txt first, before the runtime and before anything else reads the environment:
    // it turns managed settings into the environment variables the rest of the core already
    // reads (RUST_LOG for the log below included). `set_var` is sound here because this is
    // the only thread — `#[tokio::main]` would have started a pool of them before the first
    // line of the body.
    elasticpro_core::settings::init();
    run()
}

#[tokio::main]
async fn run() {
    // The JSON log, and beside it the run log's capture (docs/JOBS.md "Run details"): the job
    // lines a run writes (target `jobline`) are kept with that run as well.
    {
        use tracing_subscriber::layer::SubscriberExt as _;
        use tracing_subscriber::util::SubscriberInitExt as _;
        use tracing_subscriber::Layer as _;
        let log_filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
        // Each layer its own filter: RUST_LOG is the log's; the capture keeps job lines whatever it says.
        let capture = tracing_subscriber::filter::filter_fn(elasticpro_core::jobs::capture::wanted);
        tracing_subscriber::registry()
            .with(tracing_subscriber::fmt::layer().json().with_filter(log_filter))
            .with(elasticpro_core::jobs::capture::Layer.with_filter(capture))
            .init();
    }
    // Loading could not log: tracing was not up yet.
    elasticpro_core::settings::report();
    let ui = std::env::args().nth(1).unwrap_or_else(|| "ui".into());
    let port: u16 = std::env::args().nth(2).and_then(|p| p.parse().ok()).unwrap_or(8765);
    let data = std::env::var("ELASTICPRO_DATA_DIR").ok().map(std::path::PathBuf::from);

    // Loopback unless told otherwise. A non-loopback bind switches on the user requirement.
    let bind: std::net::IpAddr = std::env::var("ELASTICPRO_BIND").ok()
        .and_then(|b| b.parse().ok())
        .unwrap_or(std::net::IpAddr::from([127, 0, 0, 1]));
    let hosted = !bind.is_loopback();
    if hosted {
        tracing::warn!(bind = %bind, "hosted mode: accounts required — a fresh install creates the first one with a password of its own");
        // X-Real-IP is believed only from the compose service `nginx` (looked up by name) and
        // from ELASTICPRO_TRUSTED_PROXIES; from anyone else the TCP peer is the source. A proxy
        // of your own in front of nginx is fine (nginx sets the header); one in front of the
        // core instead of nginx has to be named in ELASTICPRO_TRUSTED_PROXIES.
        tracing::info!(
            listed = %std::env::var("ELASTICPRO_TRUSTED_PROXIES").unwrap_or_default(),
            "X-Real-IP is believed from the proxy named {} and from ELASTICPRO_TRUSTED_PROXIES only",
            elasticpro_core::zbx_link::DEFAULT_PROXY
        );
    }

    // The dev bridge on loopback is a single person on their own machine, exactly like
    // the portable build; a non-loopback bind is the hosted deployment.
    let edition = if hosted { Edition::Hosted } else { Edition::Portable };
    let core = Core::new(data, edition);
    // The trusted proxy's address, now and on a timer: compose gives nginx a new one whenever it
    // recreates it, and an address it gave up must not stay trusted for long. Hosted only, and
    // not in the report worker, which serves nobody.
    if hosted && core.role() != elasticpro_core::worker::Role::Worker {
        let c = core.clone();
        tokio::spawn(async move {
            loop {
                c.zabbix_link().refresh_proxies(true).await;
                tokio::time::sleep(elasticpro_core::zbx_link::PROXY_REFRESH).await;
            }
        });
    }
    // An initial-password file that was set but cannot be used: never serve with the shipped
    // password the operator set the file to avoid. Before any port is opened.
    if let Some(why) = core.startup_refusal() {
        eprintln!("elasticpro-bridge: refusing to start: {why}");
        std::process::exit(78);
    }
    // What this process is (docs/WORKER.md): `core` serves people and the monitoring, `worker`
    // runs the batch work on an internal port, `all` (unset) is both, as before 0.3.54.
    let role = core.role();
    let starts = elasticpro_core::worker::starts(role);
    tracing::info!(target: "audit", role = role.as_str(), version = elasticpro_core::VERSION, "starting");
    // The one timer in the product. It is started here, inside the runtime and only for
    // the hosted binary, rather than in Core::new — a scheduler that starts itself
    // wherever a Core is built would run in the desktop app and in every test.
    if starts.delay_sink {
        core.start_delay_sink();
    }
    // The history store's writer (docs/HISTORY.md): a tick a minute that writes nothing until
    // config.txt permits it and an admin armed it.
    if starts.history_store {
        core.start_history_store();
    }
    // The daily backup of ElasticPro's own settings (docs/HANDBOOK.md "Backup and restore"):
    // hosted only, writes nothing but files under <data>/backups/.
    if starts.backup {
        core.start_backup_timer();
    }
    // Cleans what the core itself leaves behind. Started here for the same reason: a
    // scheduler that started itself in Core::new would run in every test.
    if starts.housekeeping {
        core.start_housekeeping();
    }
    // The last cluster setup an admin applied, so a restart does not leave everybody
    // else on "not primed" until an admin next opens the app. The worker reads it too (it
    // never writes it): the clusters it collects from are the core's.
    core.restore_prime().await;
    // Clusters that are Zabbix hosts: once now, so they are there on the first page load,
    // then on a timer.
    if core.edition() == Edition::Hosted {
        let first = core.zabbix_sync().await;
        if first["kind"] != "not_configured" {
            // Capped: on a large estate `skipped` alone named hundreds of hosts, every start,
            // in one log line.
            tracing::info!(result = %elasticpro_core::errors::for_log(&first, 5), "zabbix sync at start");
        }
    }
    // The worker keeps its cluster list the same way, read-only: it never makes Zabbix hosts.
    if starts.zabbix_sync || role == elasticpro_core::worker::Role::Worker {
        core.start_zabbix_sync();
    }
    // After the prime and the first Zabbix sync, so the poller starts knowing the clusters
    // it is to poll and does not prune a restored cache it has not been told about yet.
    if starts.fleet_poller {
        core.start_fleet_poller();
    }
    // The daily index-volume record (docs/VOLUME.md): once a day at collectAt, server local
    // time. After the poller, so its first tick knows the clusters and which are down.
    if starts.volume_daily {
        core.start_volume_daily();
    }
    // Volume reports (docs/VOLUME.md "Reports and mail"): jobs left queued by a restart, the
    // 7-day prune of report files, and the mailed report's schedule, once a minute.
    if starts.report_timer {
        core.start_report_timer();
    }
    // Stuck records closed, the read cache aged, our orphaned searches on the clusters
    // cancelled (ES_TASK_REAPER). See bridge.rs, "the reapers".
    if starts.request_reaper {
        core.start_request_reaper();
    }
    // The request figures to a Zabbix trapper item, once a minute — only when
    // ZABBIX_METRICS_HOST names a host. See zbx_push.rs.
    if starts.zabbix_push {
        core.start_zabbix_push();
    }
    // ElasticPro's own health (docs/HEALTH.md): one sample a minute of this process and the
    // data volume, kept for a day. Reads no cluster.
    if starts.health {
        core.start_health();
    }
    // The worker: its heartbeat (worker/status.json, worker/requests.jsonl), the settings it
    // reloads, and its internal port — and nothing people can reach.
    if starts.worker_loops {
        core.start_worker_loops();
    }
    // The governor (docs/JOBS.md "Governor"): the worker's jobs sized every 10 s (role worker or
    // all); in role core, people waiting at its gate published for the worker every 5 s, and the
    // core's gate limits from the job settings.
    core.start_governor();
    if starts.worker_http {
        let port: u16 = std::env::var("ELASTICPRO_WORKER_PORT").ok().and_then(|p| p.parse().ok()).unwrap_or(elasticpro_core::worker::PORT);
        let app = Router::new()
            .route("/run", post(worker_action))
            .route("/send-now", post(worker_action))
            .route("/stop", post(worker_action))
            .route("/queue", post(worker_action))
            .route("/job", post(worker_action))
            .route("/health", get(worker_health))
            .layer(axum::extract::DefaultBodyLimit::max(256 * 1024))
            .with_state(core);
        let addr = std::net::SocketAddr::from((bind, port));
        println!("elasticpro-bridge: report worker on http://{addr}/  (internal only: /run /send-now /stop /queue /job /health)");
        let l = tokio::net::TcpListener::bind(addr).await.expect("bind");
        axum::serve(l, app).await.expect("serve");
        return;
    }
    let app = Router::new()
        .route("/bridge", post(bridge))
        // Fleet cache changes, pushed. Opened with a ticket from EVENTS_TICKET; see events().
        .route("/events", get(events))
        // Server to server, from the Zabbix module: signed with HMAC, rate-limited here and
        // in nginx, and limited to `allowedSources` when those are set. nginx forwards
        // exactly these paths (with X-Real-IP); the module may also reach the core
        // directly on the ep_sso network. See zbx_sso.rs and zbx_link.rs.
        .route("/sso/zabbix", post(zabbix_sso).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)))
        // Read-only sibling: "what is this Zabbix user's role here?", for Cluster Management.
        .route("/sso/zabbix/role", get(zabbix_sso_role))
        // The Zabbix module hands over an Elasticsearch password an admin typed (signed; see
        // cluster_secrets.rs). Small bodies only.
        .route("/sso/zabbix/cluster-secret", post(zabbix_cluster_secret).layer(axum::extract::DefaultBodyLimit::max(16 * 1024)))
        .route("/zabbix/pair", post(zabbix_pair).layer(axum::extract::DefaultBodyLimit::max(64 * 1024)))
        .fallback_service(ServeDir::new(&ui))
        .layer(axum::middleware::from_fn_with_state(core.clone(), frame_ancestors))
        .with_state(Arc::new(App { core, proxy_auth: proxy_auth_enabled() }));
    let addr = std::net::SocketAddr::from((bind, port));
    println!("elasticpro-bridge: http://{addr}/  (ui from {ui}){}", if hosted { "  [hosted: accounts required]" } else { "" });
    let l = tokio::net::TcpListener::bind(addr).await.expect("bind");
    axum::serve(l, app.into_make_service_with_connect_info::<std::net::SocketAddr>()).await.expect("serve");
}

/// The report worker's actions (`POST /run`, `/send-now`, `/stop`, `/queue`): the core forwards
/// them with the shared token and its version; see `Core::worker_http`.
async fn worker_action(
    State(core): State<Arc<Core>>,
    uri: axum::http::Uri,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> (axum::http::StatusCode, Json<serde_json::Value>) {
    let h = |k: &str| headers.get(k).and_then(|v| v.to_str().ok());
    let (code, out) = core.worker_http(uri.path(), h(elasticpro_core::worker::TOKEN_HEADER), h(elasticpro_core::worker::VERSION_HEADER), &body).await;
    (status(code), Json(out))
}

/// `GET /health` of the report worker, for the compose healthcheck: up, version, queue.
async fn worker_health(State(core): State<Arc<Core>>) -> Json<serde_json::Value> {
    Json(core.worker_health())
}

/// The Content-Security-Policy every response carries, `frame-ancestors` last.
///
/// Scripts, styles, fonts, images and requests come from this server only. No inline script:
/// the one the page had (the Zabbix theme stamp) is `js/theme-boot.js`. No `'unsafe-inline'`
/// for styles either: the UI sets styles through the CSSOM (`el.style`, lib/dom.js), which CSP
/// does not govern, and has no `style` attribute in markup and no `<style>` element.
/// `data:` images are the icons drawn inline; `blob:` downloads are exports the page builds.
/// No plugin, no `<base>`, forms post only here.
pub const CSP_BASE: &str = "default-src 'self'; script-src 'self'; style-src 'self'; img-src 'self' data: blob:; \
                            font-src 'self'; connect-src 'self'; object-src 'none'; base-uri 'none'; form-action 'self'";

/// The whole policy, given who may frame the app.
pub fn csp(frame_ancestors: &str) -> String {
    format!("{CSP_BASE}; frame-ancestors {frame_ancestors}")
}

/// Who may show this app in a frame: the paired Zabbix frontend, or nobody. Set here
/// rather than in nginx because only the core knows what it is paired with; a value the
/// server's configuration sets (`ELASTICPRO_FRAME_ANCESTORS`) still wins. Sent as part of the
/// full policy (`csp`); every other security header stays nginx's.
async fn frame_ancestors(
    State(core): State<Arc<Core>>,
    req: axum::extract::Request,
    next: axum::middleware::Next,
) -> axum::response::Response {
    let mut res = next.run(req).await;
    let v = axum::http::HeaderValue::from_str(&csp(&core.frame_ancestors()))
        .unwrap_or_else(|_| axum::http::HeaderValue::from_str(&csp("'none'")).expect("a static policy is a valid header"));
    res.headers_mut().insert(axum::http::header::CONTENT_SECURITY_POLICY, v);
    res
}

/// Where a request came from, as the link's trust rules decide: X-Real-IP only from nginx
/// (by name) or a proxy in ELASTICPRO_TRUSTED_PROXIES, else the TCP peer.
async fn source_of(app: &App, headers: &HeaderMap, peer: std::net::SocketAddr) -> Option<std::net::IpAddr> {
    let real = headers.get("x-real-ip").and_then(|v| v.to_str().ok());
    app.core.zabbix_link().source_for(real, Some(peer.ip())).await
}

fn status(code: u16) -> axum::http::StatusCode {
    axum::http::StatusCode::from_u16(code).unwrap_or(axum::http::StatusCode::INTERNAL_SERVER_ERROR)
}

/// The signature is over the exact bytes received, so the body is taken raw rather than
/// through `Json`, which would re-serialise it.
async fn zabbix_sso(
    State(app): State<Arc<App>>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> (axum::http::StatusCode, Json<serde_json::Value>) {
    let sig = headers.get("x-zabbix-module-signature").and_then(|v| v.to_str().ok()).unwrap_or("");
    let source = source_of(&app, &headers, peer).await;
    let (code, out) = app.core.zabbix_sso_init_from(&body, sig, source);
    // A Zabbix sign-in is a sign-in like any other. The body is signed JSON naming a
    // Zabbix user and groups; only the account the core made of it goes in the record.
    let account = out.get("account").and_then(|v| v.as_str()).map(|a| serde_json::json!({ "name": a, "role": out.get("role") }));
    let mut reply = out.clone();
    if let Some(c) = account { reply["caller"] = c; }
    app.core.record_activity(&serde_json::json!({ "type": "SSO_ZABBIX" }), None, "sso", source, &reply);
    (status(code), Json(out))
}

/// `GET /sso/zabbix/role?claim=<JSON>` — the same header and signature scheme, over the
/// claim's exact (decoded) bytes; the answer is signed back in `X-ElasticPro-Signature`.
async fn zabbix_sso_role(
    State(app): State<Arc<App>>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Query(q): Query<HashMap<String, String>>,
) -> axum::response::Response {
    let sig = headers.get("x-zabbix-module-signature").and_then(|v| v.to_str().ok()).unwrap_or("");
    let claim = q.get("claim").map(String::as_str).unwrap_or("");
    let r = app.core.zabbix_sso_role_from(claim.as_bytes(), sig, source_of(&app, &headers, peer).await);
    let mut res = axum::response::Response::new(axum::body::Body::from(r.body));
    *res.status_mut() = status(r.status);
    let h = res.headers_mut();
    h.insert(axum::http::header::CONTENT_TYPE, axum::http::HeaderValue::from_static("application/json"));
    // Never cached: the answer is about one question, and the next one may differ.
    h.insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store"));
    if let Some(v) = r.signature.and_then(|s| axum::http::HeaderValue::from_str(&s).ok()) {
        h.insert("x-elasticpro-signature", v);
    }
    res
}

/// `POST /sso/zabbix/cluster-secret` — the same header and signature scheme over the exact body;
/// the answer is signed back in `X-ElasticPro-Signature`, like the role lookup's.
async fn zabbix_cluster_secret(
    State(app): State<Arc<App>>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> axum::response::Response {
    let sig = headers.get("x-zabbix-module-signature").and_then(|v| v.to_str().ok()).unwrap_or("");
    let r = app.core.zabbix_cluster_secret_from(&body, sig, source_of(&app, &headers, peer).await);
    let mut res = axum::response::Response::new(axum::body::Body::from(r.body));
    *res.status_mut() = status(r.status);
    let h = res.headers_mut();
    h.insert(axum::http::header::CONTENT_TYPE, axum::http::HeaderValue::from_static("application/json"));
    h.insert(axum::http::header::CACHE_CONTROL, axum::http::HeaderValue::from_static("no-store"));
    if let Some(v) = r.signature.and_then(|s| axum::http::HeaderValue::from_str(&s).ok()) {
        h.insert("x-elasticpro-signature", v);
    }
    res
}

/// `POST /zabbix/pair` — the same header, the same signature scheme, the pairing secret.
async fn zabbix_pair(
    State(app): State<Arc<App>>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> (axum::http::StatusCode, Json<serde_json::Value>) {
    let sig = headers.get("x-zabbix-module-signature").and_then(|v| v.to_str().ok()).unwrap_or("");
    let (code, out) = app.core.zabbix_pair(&body, sig, source_of(&app, &headers, peer).await);
    (status(code), Json(out))
}

async fn bridge(
    State(app): State<Arc<App>>,
    axum::extract::ConnectInfo(peer): axum::extract::ConnectInfo<std::net::SocketAddr>,
    headers: HeaderMap,
    Json(mut msg): Json<serde_json::Value>,
) -> axum::response::Response {
    use axum::response::IntoResponse as _;
    // A page signed in directly carries its session as the cookie, not in the message;
    // the core reads it from the message, so it is put there. A message that names a
    // session itself (the Zabbix frame, which holds its token in page memory) wins.
    if msg.get("session").and_then(|v| v.as_str()).is_none_or(str::is_empty) {
        if let (Some(tok), Some(obj)) = (session_cookie(&headers), msg.as_object_mut()) {
            obj.insert("session".into(), serde_json::Value::String(tok));
        }
    }
    // A name in X-Auth-User counts only with single sign-on on and only from a trusted proxy
    // (the operator's list, or nginx by name) — and so do the IdP groups beside it, read from
    // X-Auth-Groups (auth::PROXY_GROUPS_HEADER, docs/OIDC.md). The name is the person's
    // account name: the e-mail address the `oidc` profile puts there, matched without case.
    let from_proxy = app.proxy_auth && app.core.zabbix_link().peer_is_trusted_proxy_now(Some(peer.ip())).await;
    // Each header once: a second copy of either means a client's own got past the proxy, and
    // the proxy's identity is refused outright (auth::one_header_value). A groups header that
    // is absent or empty is "no groups" — the default role, or none — never the role before.
    let (user, groups): (Option<&str>, Option<String>) = if from_proxy {
        let all = |name: &str| -> Vec<&str> {
            headers.get_all(name).iter().map(|v| v.to_str().unwrap_or("")).collect()
        };
        let user_values = all(USER_HEADER);
        let group_values = app.core.proxy_groups_header().map(|h| all(&h)).unwrap_or_default();
        match (elasticpro_core::auth::one_header_value(&user_values), elasticpro_core::auth::one_header_value(&group_values)) {
            (Ok(u), Ok(g)) => (u.map(str::trim).filter(|u| !u.is_empty()), g.map(String::from)),
            (u, g) => {
                tracing::warn!(target: "audit", user_headers = user_values.len(), group_headers = group_values.len(),
                               reason = u.err().or(g.err()).unwrap_or(""), "proxy identity refused");
                (None, None)
            }
        }
    } else {
        (None, None)
    };

    // An API token stands on its own: it is a secret this core issued and can revoke, so
    // unlike the user header it does not need the proxy to have vouched for anything.
    // That is what lets Zabbix and scripts in without an account or a password.
    //
    // The scheme is read without regard to case, and a Bearer scheme that holds no valid token
    // is refused here — it never falls through to the session or the proxy's name.
    let auth_values: Vec<String> = headers.get_all(axum::http::header::AUTHORIZATION).iter()
        .map(|v| String::from_utf8_lossy(v.as_bytes()).into_owned()).collect();
    let bearer = elasticpro_core::auth::bearer_of(&auth_values);
    let by_token = match bearer {
        Ok(Some(secret)) => app.core.caller_for_token(secret).map(|c| (c, secret.to_string())),
        _ => None,
    };
    if by_token.is_none() && !matches!(bearer, Ok(None)) {
        // Guessing tokens is exactly what an activity log is for, so a refusal
        // here is recorded like any other (the token itself never is).
        let mut reply = serde_json::json!({
            "ok": false, "kind": "unauthenticated",
            "message": "that API token is not valid, has expired, or has been revoked",
        });
        elasticpro_core::errors::stamp(&mut reply);
        app.core.record_activity(&msg, None, "token", source_of(&app, &headers, peer).await, &reply);
        return Json(reply).into_response()
    }

    // Single sign-on on: what the proxy did not vouch for neither signs in nor uses a session
    // (auth::proxy_gate) — the core does not count on nginx to have stopped it.
    if by_token.is_none() {
        let t = msg.get("type").and_then(|v| v.as_str()).unwrap_or("");
        match elasticpro_core::auth::proxy_gate(app.proxy_auth, user.is_some(), t) {
            elasticpro_core::auth::ProxyGate::Pass => {}
            elasticpro_core::auth::ProxyGate::IgnoreSession => {
                if let Some(obj) = msg.as_object_mut() {
                    obj.remove("session");
                }
            }
            elasticpro_core::auth::ProxyGate::Refuse => {
                let mut reply = serde_json::json!({
                    "ok": false, "kind": "unauthenticated",
                    "message": "single sign-on is on: sign in through the identity provider (no verified X-Auth-User reached the server)",
                });
                elasticpro_core::errors::stamp(&mut reply);
                tracing::warn!(target: "audit", msg_type = %t, "sign-in refused: single sign-on is on and the proxy vouched for nobody");
                app.core.record_activity(&msg, None, "proxy", source_of(&app, &headers, peer).await, &reply);
                return Json(reply).into_response()
            }
        }
    }

    // No blanket rejection for a request carrying no header.
    //
    // There used to be one, from when the proxy was the only thing that could identify
    // anybody. The core authenticates people itself now, and that rejection fired before
    // the session was even looked at — so with nginx's basic auth removed the login
    // screen could never have called LOGIN, and the app could never have let anyone in.
    //
    // Nothing is lost by dropping it: every message that needs a role goes through
    // `gate()`, which refuses an unidentified caller with the same "unauthenticated".
    // What is left open is exactly the handful that must be — PING, WHOAMI, LOGIN — which
    // is what a sign-in screen is made of.

    // Three ways to be somebody here, most explicit first.
    //
    // An API token is a deliberate act: something presenting one is asking to be that
    // token, not whoever's proxy session it travelled on. A session token is next — it
    // means a person signed in through the app itself, which is a stronger statement than
    // the ambient identity a proxy attaches to every request. The proxy header is the
    // fallback, for a deployment that still authenticates at the edge.
    //
    // Which of the three it was is kept alongside, so an event stream opened on the
    // strength of this request can ask the same question again later.
    let (caller, reauth): (Option<Caller>, Reauth) = match by_token {
        Some((c, secret)) => (Some(c), Reauth::Token(secret)),
        None => {
            let session = msg.get("session").and_then(|v| v.as_str());
            match session.and_then(|s| app.core.caller_for_session(s)) {
                Some(c) => (Some(c), Reauth::Session(session.unwrap_or_default().to_string())),
                None => match user.and_then(|u| app.core.caller_for_proxy_request(u, groups.as_deref())) {
                    Some(c) => (Some(c), Reauth::Proxy(user.unwrap_or_default().to_string())),
                    None => (None, Reauth::None),
                },
            }
        }
    };

    let t = msg.get("type").and_then(|v| v.as_str()).unwrap_or("").to_string();
    let source = source_of(&app, &headers, peer).await;
    // A reply holding cached fleet bodies is written with them as the text they are held
    // as (fleet::reply); everything else is the plain Value it always was.
    let mut reply = app.core.handle_reply_as_from_at(msg.clone(), caller.clone(), reauth, source).await;
    let out = &reply.value;

    // The audit line: who did what to which cluster, and whether it went through. This
    // is the record that answers "who deleted that index".
    if AUDITED.contains(&t.as_str()) {
        let method = msg.get("method").and_then(|v| v.as_str()).unwrap_or("");
        let path = msg.get("path").and_then(|v| v.as_str()).unwrap_or("");
        // The one definition of a read, so a search sent as POST is not audited as a write.
        let is_read = t == "ES" && (method.is_empty() || elasticpro_core::guard::is_read(method, path));
        if !is_read {
            tracing::info!(
                target: "audit",
                // The resolved caller, so a write made with an API token is attributed to
                // the token rather than to whoever's proxy session it rode in on.
                user = caller.as_ref().map(|c| c.name.as_str()).or(user).unwrap_or("-"),
                role = caller.as_ref().map(|c| c.role.as_str()).unwrap_or("-"),
                msg_type = %t,
                cluster = msg.get("clusterId").and_then(|v| v.as_str()).unwrap_or("-"),
                method = method,
                path = path,
                ok = out.get("ok").and_then(|v| v.as_bool()).unwrap_or(false),
                kind = out.get("kind").and_then(|v| v.as_str()).unwrap_or(""),
                "write"
            );
        }
    }
    // Signing in directly: the session goes to the browser as the HttpOnly cookie and is
    // taken out of the reply, so the page's scripts never hold it. Signing out clears it.
    let out = &mut reply.value;
    let mut cookie: Option<String> = None;
    // A display link (Play) exchanged for a session is the same: the TV holds it only as the
    // same cookie, with the same attributes.
    if matches!(t.as_str(), "LOGIN" | "BOOTSTRAP_ADMIN" | "PLAY_EXCHANGE") && out.get("ok") == Some(&serde_json::json!(true)) {
        if let Some(tok) = out.as_object_mut().and_then(|o| o.remove("session")).and_then(|v| v.as_str().map(String::from)) {
            let max_age = if t == "PLAY_EXCHANGE" { DISPLAY_COOKIE_MAX_AGE } else { app.core.session_cookie_max_age() };
            cookie = Some(set_cookie(&tok, max_age));
            out["cookie"] = serde_json::json!(true);
        }
    } else if t == "LOGOUT" {
        cookie = Some(set_cookie("", 0));
    }
    // A new display link's URL, when ELASTICPRO_PUBLIC_URL does not say where this server is:
    // the address the administrator's browser used (Origin, else Host over https).
    if t == "PLAY_LINK_CREATE" {
        if let Some(url) = out.pointer("/link/url").and_then(|v| v.as_str()).filter(|u| u.starts_with('/')).map(String::from) {
            let origin = headers.get(axum::http::header::ORIGIN).and_then(|v| v.to_str().ok())
                .filter(|o| o.starts_with("http://") || o.starts_with("https://")).map(|o| o.trim_end_matches('/').to_string())
                .or_else(|| headers.get(axum::http::header::HOST).and_then(|v| v.to_str().ok())
                    .filter(|h| !h.is_empty() && h.chars().all(|c| c.is_ascii_alphanumeric() || ".-:[]".contains(c)))
                    .map(|h| format!("https://{h}")));
            if let Some(o) = origin {
                out["link"]["url"] = serde_json::json!(format!("{o}{url}"));
            }
        }
    }
    if reply.has_bodies() {
        // Only FLEET_STATE and CLUSTER_DATASET carry bodies, and neither sets a cookie.
        return ([(axum::http::header::CONTENT_TYPE, "application/json")], reply.to_json()).into_response();
    }
    let out = reply.value;
    match cookie {
        Some(c) => ([(axum::http::header::SET_COOKIE, c)], Json(out)).into_response(),
        None => Json(out).into_response(),
    }
}

/// What one open event stream carries between events.
struct Stream {
    core: Arc<Core>,
    owner: EventsOwner,
    /// Who the owner is now — refreshed at every re-check, so a role or scope change
    /// narrows the stream without reconnecting.
    caller: Option<Caller>,
    rx: broadcast::Receiver<FleetEvent>,
    next_check: tokio::time::Instant,
    /// The `hello` event has gone out.
    greeted: bool,
    done: bool,
}

/// `GET /events?ticket=…` — the fleet cache's changes as server-sent events.
///
/// `event: dataset` `{clusterId, dataset, seq, status, fetchedAt}` and `event: reach`
/// `{clusterId, seq, reach}`, only for clusters the caller may see (and for a guest, only
/// the datasets a guest may read). The page then asks FLEET_STATE {since} for the bodies:
/// the stream says what changed, never what it changed to, so it carries nothing the
/// message API would not. The first event is `hello` `{epoch, seq}`.
///
/// The ticket is single-use and lives sixty seconds. Every minute the stream re-checks
/// the session behind it and closes with `event: expired` when it has ended. A stream
/// that fell behind gets `event: resync` and should fetch FLEET_STATE in full.
async fn events(State(app): State<Arc<App>>, Query(q): Query<HashMap<String, String>>) -> axum::response::Response {
    let owner = q.get("ticket").and_then(|t| app.core.redeem_events_ticket(t));
    let Some(owner) = owner else {
        return (axum::http::StatusCode::UNAUTHORIZED, "the ticket is unknown, used or expired: ask EVENTS_TICKET for a new one")
            .into_response();
    };
    app.core.fleet_touch();
    let st = Stream {
        core: app.core.clone(),
        caller: owner.caller.clone(),
        owner,
        rx: app.core.fleet_subscribe(),
        next_check: tokio::time::Instant::now() + REVALIDATE,
        greeted: false,
        done: false,
    };
    let stream = futures_util::stream::unfold(st, |mut st| async move {
        if st.done {
            return None;
        }
        // First: which run of the core this is, and where its seq stands. A client whose
        // stored epoch differs asks FLEET_STATE in full rather than {since}.
        if !st.greeted {
            st.greeted = true;
            let hello = serde_json::json!({ "epoch": st.core.fleet_epoch(), "seq": st.core.fleet_seq() });
            return Some((Ok::<_, std::convert::Infallible>(Event::default().event("hello").data(hello.to_string())), st));
        }
        loop {
            tokio::select! {
                r = st.rx.recv() => match r {
                    Ok(ev) => {
                        if st.core.fleet_event_visible(st.caller.as_ref(), &ev) {
                            let e = Event::default().event(ev.name()).data(ev.payload.to_string());
                            return Some((Ok(e), st));
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(_)) => {
                        let r = serde_json::json!({ "epoch": st.core.fleet_epoch(), "seq": st.core.fleet_seq() });
                        return Some((Ok(Event::default().event("resync").data(r.to_string())), st));
                    }
                    Err(broadcast::error::RecvError::Closed) => return None,
                },
                _ = tokio::time::sleep_until(st.next_check) => {
                    match st.core.events_revalidate(&st.owner) {
                        Some(c) => {
                            st.caller = c;
                            st.next_check = tokio::time::Instant::now() + REVALIDATE;
                            // An open stream is somebody looking.
                            st.core.fleet_touch();
                        }
                        None => {
                            st.done = true;
                            return Some((Ok(Event::default().event("expired").data("{}")), st));
                        }
                    }
                }
            }
        }
    });
    // nginx buffers proxied responses by default, which holds events back until the
    // buffer fills; this header turns that off for this response alone.
    (
        [("x-accel-buffering", "no")],
        Sse::new(stream).keep_alive(KeepAlive::new().interval(std::time::Duration::from_secs(20))),
    )
        .into_response()
}
