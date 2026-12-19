//! Clusters that come from Zabbix hosts.
//!
//! A Zabbix host carrying the cluster template (`Elasticsearch Cluster by HTTP EP` by
//! default) is an Elasticsearch cluster. An installation whose template is named something
//! else — an older import, or a site that renamed it — names it in
//! `ELASTICPRO_ZABBIX_CLUSTER_TEMPLATE` instead of this being a code change. Its macros say
//! where it is and how to sign in:
//!
//! | macro                        | meaning                                               |
//! |------------------------------|-------------------------------------------------------|
//! | `{$ELASTICSEARCH.SCHEME}`    | http / https                                          |
//! | `{$ELASTICSEARCH.HOST}`      | host or IP                                            |
//! | `{$ELASTICSEARCH.PORT}`      | port                                                  |
//! | `{$ELASTICSEARCH.USERNAME}`  | user                                                  |
//! | `{$ELASTICSEARCH.PASSWORD}`  | a *Vault* macro (`mount/path:key`) — read from Vault  |
//! | `{$ELASTICSEARCH.JUMPHOST}`  | an ElasticPro jump host id; empty = direct        |
//! | `{$WJ.HOST}`, `{$WJ.PORT}`   | the Windows jump host Zabbix itself goes through      |
//! | `{$GRP.CLIENT}`              | the client this cluster belongs to                    |
//!
//! A host macro wins over the template's, and the template's over a global one — Zabbix's
//! own order. A password stored as a *Secret* macro is reported as unreadable, because it
//! is: Zabbix does not return those through its API, to anyone.
//!
//! Who may see the cluster is Zabbix's answer too. A Zabbix user group that can read any
//! of the host's host groups, and is denied none of them, sees it — the same rule Zabbix
//! applies to the host itself, so a person sees the same clusters in both places.

use crate::tls::{PinStore, PinningVerifier, TlsMode, MARK_PIN_MISMATCH, MARK_UNTRUSTED};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

/// Only the default. `ELASTICPRO_ZABBIX_CLUSTER_TEMPLATE` wins over it, so an installation
/// whose template carries another name keeps working without a rebuild.
pub const DEFAULT_TEMPLATE: &str = "Elasticsearch Cluster by HTTP EP";
/// Cluster Management links this instead of the HTTP template for a cluster behind a Windows
/// jump host (zabbix/clients-module/lib/JumpTemplate.php in the modules project, NAME).
pub const JUMP_TEMPLATE: &str = "ElasticPro Elasticsearch via SSH jump host";
/// The family every cluster template belongs to: Zabbix's own HTTP template, ours, and the
/// names earlier releases and other imports gave it. They share the `{$ELASTICSEARCH.*}`
/// macros, so a host on any of them describes a cluster the same way; matching only the
/// current name made a site on an earlier one read "0 cluster hosts" with no reason given.
pub const TEMPLATE_FAMILY: &str = "Elasticsearch Cluster by HTTP";

/// Which of ElasticPro's jump hosts (id, address, port) is the one Zabbix goes through.
/// Addresses compare without case; the port must match.
pub fn match_jump<'a>(addr: &(String, u16), jumps: impl IntoIterator<Item = (&'a str, &'a str, u16)>) -> Option<String> {
    jumps.into_iter().find(|(_, h, p)| h.eq_ignore_ascii_case(&addr.0) && *p == addr.1).map(|(id, _, _)| id.to_string())
}

#[derive(Debug, Clone, PartialEq)]
pub enum PasswordRef {
    /// A Vault macro's value: where the password is, not the password.
    Vault(String),
    /// A plain-text macro. Works, and anyone who can read the host's macros can read it.
    Plain(String),
    /// A Secret macro. Zabbix will not return it; ElasticPro cannot use it.
    SecretMacro,
    Missing,
}

/// A Zabbix user as `user.get` lists them, for the role tables.
#[derive(Debug, Clone, PartialEq)]
pub struct ZbxUser {
    pub username: String,
    /// The role's type (1 User, 2 Admin, 3 Super admin); 0 when the answer carried none.
    pub user_type: i64,
    pub role: Option<String>,
    pub groups: Vec<crate::zbx_sso::GroupRef>,
}

/// Zabbix returns numbers as strings ("3"); some mocks as numbers. Either way, or 0.
fn int_field(v: &Value) -> i64 {
    v.as_str().and_then(|t| t.parse::<i64>().ok()).or_else(|| v.as_i64()).unwrap_or(0)
}

#[derive(Debug, Clone, PartialEq)]
pub struct ZbxCluster {
    pub hostid: String,
    /// The host's technical name — stable, so the cluster id built from it is too.
    pub host: String,
    pub name: String,
    pub url: String,
    pub username: String,
    pub password: PasswordRef,
    pub jump: Option<String>,
    /// The jump host Zabbix reaches the cluster through (Cluster Management's "Windows jump
    /// host"), as address and SSH port — matched to one of ElasticPro's own jump hosts.
    pub jump_addr: Option<(String, u16)>,
    pub client: Option<String>,
    /// Zabbix user groups that may see it.
    pub readers: Vec<String>,
    /// Whether `{$ELASTICSEARCH.PASSWORD}` is set on the host itself — this cluster's own
    /// password (an override) — rather than inherited from a template or the global default.
    /// Decides which password the core's held secrets answer with (`cluster_secrets`).
    pub password_on_host: bool,
    /// The cluster type the host tag `elasticpro:type` names (ci | di | onprem), when it
    /// names one ElasticPro knows. Seeds `cluster_meta` for a cluster with no entry there.
    pub kind: Option<String>,
    /// `{$ELASTICSEARCH.SCHEME}`, `HOST` and `PORT` as Zabbix holds them, before they are made into
    /// `url`: what the review of a held host shows an administrator.
    pub address_macros: String,
}

impl ZbxCluster {
    /// The id this cluster has in ElasticPro. Prefixed, so it can never collide with
    /// one derived from a config file's cluster name.
    pub fn id(&self) -> String {
        format!("zbx-{}", slug(&self.host))
    }
}

pub fn slug(s: &str) -> String {
    let mut out = String::new();
    for ch in s.to_lowercase().chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch);
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// Macro name → (type, value), with Zabbix's precedence: host over template over global.
/// Context macros (`{$X:ctx}`) are left out; nothing here reads one.
pub fn resolve_macros(host: &[Value], template: &[Value], global: &[Value]) -> HashMap<String, (i64, String)> {
    let mut out = HashMap::new();
    for layer in [global, template, host] {
        for m in layer {
            let Some(name) = m["macro"].as_str() else { continue };
            if name.contains(':') {
                continue;
            }
            let ty = m["type"].as_str().and_then(|t| t.parse().ok()).or_else(|| m["type"].as_i64()).unwrap_or(0);
            out.insert(name.to_string(), (ty, m["value"].as_str().unwrap_or("").to_string()));
        }
    }
    out
}

/// The cluster a host describes, or why it does not describe one.
pub fn cluster_from(host: &Value, macros: &HashMap<String, (i64, String)>, readers: Vec<String>) -> Result<ZbxCluster, String> {
    let get = |k: &str| macros.get(k).map(|(_, v)| v.trim().to_string()).filter(|v| !v.is_empty());
    let hostname = host["host"].as_str().unwrap_or("").to_string();
    let es_host = get("{$ELASTICSEARCH.HOST}")
        .filter(|h| !h.starts_with('<'))                  // the template's "<SET ELASTICSEARCH HOST>"
        .ok_or_else(|| format!("{hostname}: {{$ELASTICSEARCH.HOST}} is not set"))?;
    let scheme = get("{$ELASTICSEARCH.SCHEME}").unwrap_or_else(|| "https".into()).to_ascii_lowercase();
    if scheme != "http" && scheme != "https" {
        return Err(format!("{hostname}: {{$ELASTICSEARCH.SCHEME}} must be http or https, not {scheme:?}"));
    }
    let port = get("{$ELASTICSEARCH.PORT}").unwrap_or_else(|| "9200".into());
    if port.parse::<u16>().is_err() {
        return Err(format!("{hostname}: {{$ELASTICSEARCH.PORT}} is not a port: {port:?}"));
    }
    // A host macro holding a whole URL is taken as one rather than doubled up.
    let url = if es_host.contains("://") { es_host.trim_end_matches('/').to_string() } else { format!("{scheme}://{es_host}:{port}") };
    // Only a plain address is a cluster: one with a credential, a backslash, a query or a fragment
    // could be read as one host here and reached as another by the HTTP client.
    if crate::zbx_conflicts::url_identity(&url).is_none() {
        return Err(format!("{hostname}: {{$ELASTICSEARCH.HOST}}, SCHEME and PORT do not make a plain http(s) address \
                            (no user:password@, backslash, query or fragment): {:?}", crate::zbx_conflicts::without_credential(&url)));
    }
    let raw = |k: &str| macros.get(k).map(|(_, v)| v.clone()).unwrap_or_else(|| "(not set)".into());
    let address_macros = format!("HOST={} SCHEME={} PORT={}", raw("{$ELASTICSEARCH.HOST}"), raw("{$ELASTICSEARCH.SCHEME}"), raw("{$ELASTICSEARCH.PORT}"));
    let password = match macros.get("{$ELASTICSEARCH.PASSWORD}") {
        None => PasswordRef::Missing,
        Some((2, v)) if !v.trim().is_empty() => PasswordRef::Vault(v.trim().to_string()),
        Some((1, _)) => PasswordRef::SecretMacro,
        Some((0, v)) if !v.is_empty() => PasswordRef::Plain(v.clone()),
        Some(_) => PasswordRef::Missing,
    };
    Ok(ZbxCluster {
        hostid: host["hostid"].as_str().unwrap_or("").to_string(),
        host: hostname.clone(),
        name: host["name"].as_str().filter(|s| !s.is_empty()).unwrap_or(&hostname).to_string(),
        url,
        username: get("{$ELASTICSEARCH.USERNAME}").unwrap_or_default(),
        password,
        jump: get("{$ELASTICSEARCH.JUMPHOST}"),
        jump_addr: get("{$WJ.HOST}").map(|h| (h, get("{$WJ.PORT}").and_then(|p| p.parse().ok()).unwrap_or(22))),
        client: get("{$GRP.CLIENT}"),
        readers,
        password_on_host: host["macros"].as_array().into_iter().flatten().any(|m| m["macro"].as_str() == Some("{$ELASTICSEARCH.PASSWORD}")),
        kind: host["tags"].as_array().into_iter().flatten()
            .find(|t| t["tag"].as_str() == Some(crate::cluster_meta::TYPE_TAG))
            .and_then(|t| t["value"].as_str().and_then(crate::cluster_meta::normalize_type))
            .map(String::from),
        address_macros,
    })
}

/// User groups that may read a host in these host groups: read or read-write on at least
/// one, deny on none. Disabled user groups see nothing.
pub fn readers(host_groupids: &[String], usergroups: &[Value]) -> Vec<String> {
    let mut out: Vec<String> = usergroups.iter().filter(|ug| ug["users_status"].as_str() != Some("1")).filter_map(|ug| {
        let rights: HashMap<String, i64> = ug["hostgroup_rights"].as_array().into_iter().flatten().filter_map(|r| {
            let id = r["id"].as_str()?.to_string();
            let p = r["permission"].as_str().and_then(|p| p.parse().ok()).or_else(|| r["permission"].as_i64())?;
            Some((id, p))
        }).collect();
        let denied = host_groupids.iter().any(|g| rights.get(g) == Some(&0));
        let allowed = host_groupids.iter().any(|g| matches!(rights.get(g), Some(2) | Some(3)));
        (allowed && !denied).then(|| ug["name"].as_str().unwrap_or("").to_string())
    }).filter(|n| !n.is_empty()).collect();
    out.sort();
    out
}

/// A Zabbix host's technical name from a cluster name. Zabbix allows letters, digits,
/// spaces, dots, dashes and underscores; anything else becomes a dash.
pub fn technical_name(s: &str) -> String {
    let t: String = s.trim().chars().map(|c| if c.is_ascii_alphanumeric() || " .-_".contains(c) { c } else { '-' }).collect();
    if t.is_empty() { "cluster".into() } else { t }
}

/// `http://es.example:9200/` → ("http", "es.example", "9200"), with the scheme's default
/// port when none is written.
pub fn split_url(url: &str) -> Option<(String, String, String)> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let scheme = scheme.to_ascii_lowercase();
    let authority = rest.split('/').next()?.rsplit('@').next()?;
    let (host, port) = match authority.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() && !h.is_empty() => (h.to_string(), p.to_string()),
        _ => (authority.to_string(), if scheme == "https" { "443".into() } else { "80".into() }),
    };
    (!host.is_empty() && (scheme == "http" || scheme == "https")).then_some((scheme, host, port))
}

/// What a created cluster host carries.
#[derive(Debug, Clone)]
pub struct NewHost {
    pub host: String,
    pub name: String,
    pub scheme: String,
    pub es_host: String,
    pub port: String,
    pub username: Option<String>,
    /// A Vault reference, never a password.
    pub password_ref: Option<String>,
    pub client: String,
    pub group_ids: Vec<String>,
    pub template_ids: Vec<String>,
}

pub struct Zabbix {
    url: Option<String>,
    token: String,
    template: String,
    http: reqwest::Client,
    /// The pin store the TLS verifier records into, so a failed handshake can show the
    /// certificate it saw; and the `host:port` it records under.
    pins: Option<Arc<PinStore>>,
    key: String,
}

/// Why the Zabbix API could not be used, in the kinds Config → Zabbix acts on.
#[derive(Debug, Clone)]
pub struct ApiError {
    /// `dns`, `timeout`, `connection_refused`, `tls_untrusted`, `tls_pin_mismatch`,
    /// `tls_error`, `network`, `http_error`, `not_zabbix`, `auth`, `zabbix_error`,
    /// `not_configured`, `refused` (a delete, never sent: `never_deletes`).
    pub kind: &'static str,
    pub message: String,
    /// The certificate presented, for the trust decision (`tls_*`).
    pub cert: Option<Box<crate::tls::CertInfo>>,
    pub pinned: Option<String>,
}

impl ApiError {
    fn new(kind: &'static str, message: impl Into<String>) -> ApiError {
        ApiError { kind, message: message.into(), cert: None, pinned: None }
    }

    pub fn to_json(&self) -> Value {
        let mut v = json!({ "ok": false, "kind": self.kind, "message": self.message });
        if let Some(c) = &self.cert {
            v["cert"] = serde_json::to_value(c).unwrap_or(Value::Null);
        }
        if let Some(p) = &self.pinned {
            v["pinned"] = json!(p);
        }
        v
    }
}

/// ElasticPro never deletes anything in Zabbix (0.3.110, the owner's rule). The core calls no
/// such method and the paired sync role's allow-list is read-only; this refuses one anyway, before
/// any request is sent: every `*.delete`, and `massremove` on hosts, users and user groups.
fn never_deletes(method: &str) -> Option<ApiError> {
    let m = method.trim().to_ascii_lowercase();
    let refused = m.ends_with(".delete") || matches!(m.as_str(), "host.massremove" | "user.massremove" | "usergroup.massremove");
    refused.then(|| ApiError::new("refused", format!("ElasticPro never deletes in Zabbix ({method})")))
}

impl Zabbix {
    /// `ELASTICPRO_ZABBIX_API_URL`, `ELASTICPRO_ZABBIX_API_TOKEN_FILE`, and
    /// `ELASTICPRO_ZABBIX_CLUSTER_TEMPLATE` for a template Zabbix knows under another name
    /// (unset = [`DEFAULT_TEMPLATE`]).
    pub fn from_env() -> Zabbix {
        let token = std::env::var("ELASTICPRO_ZABBIX_API_TOKEN_FILE").ok()
            .and_then(|p| std::fs::read_to_string(p).ok()).map(|s| s.trim().to_string()).unwrap_or_default();
        Zabbix::new(
            std::env::var("ELASTICPRO_ZABBIX_API_URL").ok().filter(|s| !s.trim().is_empty()),
            token,
            std::env::var("ELASTICPRO_ZABBIX_CLUSTER_TEMPLATE").ok().filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| DEFAULT_TEMPLATE.to_string()),
        )
    }

    /// The same API, with the write token (`ELASTICPRO_ZABBIX_API_WRITE_TOKEN_FILE`) used only
    /// to create hosts. Unconfigured when that file is not set.
    pub fn writer_from_env() -> Zabbix {
        let token = std::env::var("ELASTICPRO_ZABBIX_API_WRITE_TOKEN_FILE").ok()
            .and_then(|p| std::fs::read_to_string(p).ok()).map(|s| s.trim().to_string()).unwrap_or_default();
        Zabbix::new(std::env::var("ELASTICPRO_ZABBIX_API_URL").ok().filter(|s| !s.trim().is_empty()), token, String::new())
    }

    pub fn new(url: Option<String>, token: String, template: String) -> Zabbix {
        // Zabbix frontends on self-signed certificates are the common case on a private
        // network; the token is sent to the address an admin configured, nowhere else.
        let insecure = std::env::var("ELASTICPRO_ZABBIX_API_INSECURE").is_ok_and(|v| v == "1");
        Zabbix::build(url, token, template, !insecure, None)
    }

    /// The client the core uses: `verify_tls` off accepts any certificate (a lab); on, the
    /// OS store and — with `pins` — the same trust-on-first-use pins the clusters use, so a
    /// self-signed Zabbix is trusted by the operator pressing *Trust* on the certificate
    /// Config → Zabbix shows them, exactly as for a cluster. No second trust store.
    ///
    /// `COMPLIANCE_MODE=strict` checks the certificate whatever `verify_tls` and
    /// `ELASTICPRO_ZABBIX_API_INSECURE` say (compliance.rs).
    pub fn build(url: Option<String>, token: String, template: String, verify_tls: bool, pins: Option<Arc<PinStore>>) -> Zabbix {
        let verify_tls = verify_tls || (url.is_some() && crate::compliance::strict());
        let mut b = reqwest::Client::builder().timeout(Duration::from_secs(15)).connect_timeout(Duration::from_secs(8))
            .no_proxy()
            .user_agent(format!("ElasticPro/{}", crate::VERSION));
        let key = url.as_deref().map(crate::http::host_key).unwrap_or_default();
        match &pins {
            Some(p) => {
                let mode = if verify_tls { TlsMode::Auto } else { TlsMode::Insecure };
                b = b.use_preconfigured_tls(PinningVerifier::new(p.clone(), mode, key.clone()).client_config());
            }
            None => b = b.danger_accept_invalid_certs(!verify_tls),
        }
        let http = b.build().expect("reqwest client");
        Zabbix { url, token, template, http, pins, key }
    }

    pub fn configured(&self) -> bool {
        self.url.is_some() && !self.token.is_empty()
    }

    pub fn template(&self) -> &str {
        &self.template
    }

    pub fn url(&self) -> Option<&str> {
        self.url.as_deref()
    }

    async fn call(&self, method: &str, params: Value) -> Result<Value, String> {
        if let Some(e) = never_deletes(method) {
            return Err(e.message);
        }
        self.call_as(method, params, true).await.map_err(|e| match e.kind {
            "zabbix_error" | "refused" | "auth" => e.message,
            "not_zabbix" => format!("Zabbix API answered something that is not JSON: {}", e.message),
            _ => format!("Zabbix API unreachable: {}", e.message),
        })
    }

    /// One JSON-RPC call. `auth` false sends no token — `apiinfo.version` refuses one.
    async fn call_as(&self, method: &str, params: Value, auth: bool) -> Result<Value, ApiError> {
        if let Some(e) = never_deletes(method) {
            return Err(e);
        }
        let url = self.url.as_deref().ok_or_else(|| ApiError::new("not_configured", "the Zabbix API address is not set"))?;
        // At most ZABBIX_CONCURRENCY calls open at once, from every Zabbix client this
        // process holds (the reader, the writer, one rebuilt by a link change).
        let _slot = zabbix_slots().acquire().await;
        let mut rb = self.http.post(url).json(&json!({ "jsonrpc": "2.0", "method": method, "params": params, "id": 1 }));
        if auth {
            rb = rb.bearer_auth(&self.token);
        }
        let res = rb.send().await.map_err(|e| self.classify(&e))?;
        let status = res.status();
        let text = res.text().await.map_err(|e| self.classify(&e))?;
        let body: Value = match serde_json::from_str(&text) {
            Ok(v) => v,
            Err(_) if !status.is_success() => {
                return Err(ApiError::new("http_error", format!("HTTP {} from {url}", status.as_u16())));
            }
            Err(e) => return Err(ApiError::new("not_zabbix", format!("{url} did not answer JSON-RPC ({e}) — is this the api_jsonrpc.php address?"))),
        };
        if let Some(err) = body.get("error") {
            let msg = err["data"].as_str().or(err["message"].as_str()).unwrap_or("error").to_string();
            let low = msg.to_ascii_lowercase();
            let kind = if low.contains("not authori") || low.contains("session terminated") || low.contains("re-login")
                || low.contains("token") || low.contains("permission") { "auth" } else { "zabbix_error" };
            return Err(ApiError::new(kind, format!("Zabbix {method}: {msg}")));
        }
        if body.get("result").is_none() {
            return Err(ApiError::new("not_zabbix", format!("{url} answered JSON without a JSON-RPC result")));
        }
        Ok(body["result"].clone())
    }

    fn classify(&self, e: &reqwest::Error) -> ApiError {
        let mut chain = e.to_string();
        let mut src: Option<&dyn std::error::Error> = std::error::Error::source(e);
        while let Some(x) = src {
            chain.push_str(" | ");
            chain.push_str(&x.to_string());
            src = x.source();
        }
        let dbg = format!("{e:?}");
        let low = chain.to_ascii_lowercase();
        let cert = self.pins.as_ref().and_then(|p| p.last_seen(&self.key));
        let pinned = self.pins.as_ref().and_then(|p| p.cert_pin(&self.key)).map(|p| p.sha256);
        let (kind, message) = if e.is_timeout() {
            ("timeout", "no answer in time — a firewall dropping packets, or the wrong address".to_string())
        } else if dbg.contains(MARK_UNTRUSTED) || chain.contains(MARK_UNTRUSTED) {
            ("tls_untrusted", "the Zabbix certificate is not trusted by the OS store and has not been pinned".to_string())
        } else if dbg.contains(MARK_PIN_MISMATCH) || chain.contains(MARK_PIN_MISMATCH) {
            ("tls_pin_mismatch", "the Zabbix certificate CHANGED since it was pinned; the token was not sent".to_string())
        } else if low.contains("dns") || low.contains("failed to lookup") || low.contains("name or service not known") || low.contains("no such host") {
            ("dns", format!("the name does not resolve from the ElasticPro server: {chain}"))
        } else if low.contains("connection refused") {
            ("connection_refused", "connection refused — nothing listens on that port".to_string())
        } else if low.contains("certificate") || low.contains("handshake") || low.contains("tls") || low.contains("ssl") {
            ("tls_error", format!("TLS failed: {chain}"))
        } else {
            ("network", chain)
        };
        let mut out = ApiError::new(kind, message);
        if kind.starts_with("tls_") {
            out.cert = cert.map(Box::new);
            out.pinned = pinned;
        }
        out
    }

    /// `ZABBIX_LINK_TEST`: can this address and token be used? Asks `apiinfo.version`
    /// (unauthenticated), then an authenticated read of the cluster template — which proves
    /// the token works and whether the template the sync looks for exists.
    pub async fn probe(&self) -> Value {
        if self.url.is_none() {
            return ApiError::new("not_configured", "set the Zabbix URL (or the API URL) first").to_json();
        }
        let version = match self.call_as("apiinfo.version", json!([]), false).await {
            Ok(v) => v.as_str().unwrap_or("").to_string(),
            Err(e) => return e.to_json(),
        };
        if self.token.is_empty() {
            return json!({ "ok": false, "kind": "no_token", "version": version,
                           "message": format!("Zabbix {version} answers; no API token is set yet — pair, or paste one") });
        }
        match self.call_as("template.get", json!({ "filter": { "host": [&self.template] }, "output": ["templateid"] }), true).await {
            Ok(t) => {
                let found = t.as_array().is_some_and(|a| !a.is_empty());
                json!({ "ok": true, "version": version, "authOk": true, "template": { "name": self.template, "found": found },
                        "message": if found { format!("Zabbix {version}: the token works and the template is there") }
                                   else { format!("Zabbix {version}: the token works, but no template named {:?} is visible to it", self.template) } })
            }
            Err(e) => {
                let mut v = e.to_json();
                v["version"] = json!(version);
                v
            }
        }
    }

    /// The latest value of each named item on one host: key → (value, unix clock). Only
    /// keys under `es.` and `elasticpro.` are asked for — the Elasticsearch template's and this
    /// app's own — whatever the caller named.
    pub async fn latest(&self, hostid: &str, keys: &[String]) -> Result<Value, String> {
        let keys: Vec<&String> = keys.iter().filter(|k| k.starts_with("es.") || k.starts_with("elasticpro.")).take(64).collect();
        if keys.is_empty() {
            return Ok(json!({}));
        }
        let items = self.call("item.get", json!({
            "hostids": [hostid], "output": ["key_", "lastvalue", "lastclock"], "filter": { "key_": keys },
        })).await?;
        let mut out = serde_json::Map::new();
        for i in items.as_array().into_iter().flatten() {
            let clock: u64 = i["lastclock"].as_str().and_then(|c| c.parse().ok()).unwrap_or(0);
            if clock == 0 {
                continue;                      // never received a value: unknown, not zero
            }
            if let Some(k) = i["key_"].as_str() {
                out.insert(k.to_string(), json!({ "value": i["lastvalue"], "clock": clock }));
            }
        }
        Ok(Value::Object(out))
    }

    /// `history.push` (Zabbix 7.0+): one value for one trapper item, by the host's technical
    /// name and the item key. Zabbix answers success for the call as a whole and an error per
    /// value; a value it did not take is an error here, with Zabbix's reason ("No
    /// permissions to referred object or it does not exist" is the usual one: no such host
    /// or item, or the token's user may not write to that host).
    pub async fn push_history(&self, host: &str, key: &str, value: &str, clock: u64) -> Result<(), ApiError> {
        let r = self.call_as("history.push", json!([{ "host": host, "key": key, "value": value, "clock": clock }]), true).await?;
        let item = r["data"].as_array().and_then(|a| a.first());
        match item {
            Some(i) if i.get("error").is_none() && i.get("itemid").is_some() => Ok(()),
            Some(i) => Err(ApiError::new("zabbix_error", format!("Zabbix history.push: {}",
                i["error"].as_str().unwrap_or("the value was not accepted")))),
            None => Err(ApiError::new("not_zabbix", "history.push answered without a result per value — is this Zabbix 7.0 or later?")),
        }
    }

    /// A host group's id, creating it when it does not exist.
    pub async fn ensure_group(&self, name: &str) -> Result<String, String> {
        let g = self.call("hostgroup.get", json!({ "filter": { "name": [name] }, "output": ["groupid"] })).await?;
        if let Some(id) = g.as_array().and_then(|a| a.first()).and_then(|x| x["groupid"].as_str()) {
            return Ok(id.to_string());
        }
        let r = self.call("hostgroup.create", json!({ "name": name })).await?;
        r["groupids"][0].as_str().map(String::from).ok_or_else(|| format!("hostgroup.create for {name:?} returned no id"))
    }

    pub async fn template_id(&self, name: &str) -> Result<Option<String>, String> {
        let t = self.call("template.get", json!({ "filter": { "host": [name] }, "output": ["templateid"] })).await?;
        Ok(t.as_array().and_then(|a| a.first()).and_then(|x| x["templateid"].as_str()).map(String::from))
    }

    pub async fn host_exists(&self, host: &str) -> Result<bool, String> {
        let h = self.call("host.get", json!({ "filter": { "host": [host] }, "output": ["hostid"] })).await?;
        Ok(h.as_array().is_some_and(|a| !a.is_empty()))
    }

    /// Create a cluster host. Its password is only ever a Vault reference.
    pub async fn create_host(&self, n: &NewHost) -> Result<String, String> {
        let mut macros = vec![
            json!({ "macro": "{$ELASTICSEARCH.SCHEME}", "value": n.scheme }),
            json!({ "macro": "{$ELASTICSEARCH.HOST}", "value": n.es_host }),
            json!({ "macro": "{$ELASTICSEARCH.PORT}", "value": n.port }),
            json!({ "macro": "{$GRP.CLIENT}", "value": n.client }),
        ];
        if let Some(u) = &n.username {
            macros.push(json!({ "macro": "{$ELASTICSEARCH.USERNAME}", "value": u }));
        }
        if let Some(r) = &n.password_ref {
            macros.push(json!({ "macro": "{$ELASTICSEARCH.PASSWORD}", "value": r, "type": 2 }));
        }
        let r = self.call("host.create", json!({
            "host": n.host, "name": n.name,
            "groups": n.group_ids.iter().map(|g| json!({ "groupid": g })).collect::<Vec<_>>(),
            "templates": n.template_ids.iter().map(|t| json!({ "templateid": t })).collect::<Vec<_>>(),
            "macros": macros,
            "tags": [{ "tag": "source", "value": "elasticpro" }, { "tag": "client", "value": n.client }],
            "description": "Created by ElasticPro from its config (zabbix.createHosts). Edit it here: Zabbix wins.",
        })).await?;
        r["hostids"][0].as_str().map(String::from).ok_or_else(|| "host.create returned no id".into())
    }

    /// Let a user group read a host group — only ever raising "no access" to read. An
    /// existing read-write, or a deny somebody set on purpose, is left exactly as it is.
    pub async fn grant_read(&self, usergroup: &str, groupid: &str) -> Result<bool, String> {
        let ug = self.call("usergroup.get", json!({ "filter": { "name": [usergroup] }, "output": ["usrgrpid"],
                                                    "selectHostGroupRights": "extend" })).await?;
        let Some(ug) = ug.as_array().and_then(|a| a.first()).cloned() else { return Ok(false) };
        let mut rights: Vec<Value> = ug["hostgroup_rights"].as_array().cloned().unwrap_or_default();
        if rights.iter().any(|r| r["id"].as_str() == Some(groupid)) {
            return Ok(false);
        }
        rights.push(json!({ "id": groupid, "permission": 2 }));
        self.call("usergroup.update", json!({ "usrgrpid": ug["usrgrpid"], "hostgroup_rights": rights })).await?;
        Ok(true)
    }

    /// Every enabled host carrying a cluster template — the configured one, any template of
    /// its family (`TEMPLATE_FAMILY`), or Cluster Management's template for clusters behind a
    /// Windows jump host — the hosts that do not make sense as a cluster, with why, and each
    /// template read with how many hosts it held.
    /// Zabbix's user roles — `roleid`, `name`, `type` — for the role map on the Accounts page.
    pub async fn roles(&self) -> Result<Vec<Value>, String> {
        let v = self.call("role.get", json!({ "output": ["roleid", "name", "type"] })).await?;
        Ok(v.as_array().cloned().unwrap_or_default().into_iter().map(|r| json!({
            "roleid": r["roleid"].as_str().unwrap_or(""),
            "name": r["name"].as_str().unwrap_or(""),
            "type": int_field(&r["type"]),
        })).collect())
    }

    /// Every Zabbix user group, by id and name — for the role map's "+ Add group" picker. Needs
    /// `usergroup.get` on the paired token (sync-role.json has had it since the first pairing).
    pub async fn user_groups(&self) -> Result<Vec<Value>, String> {
        let v = self.call("usergroup.get", json!({ "output": ["usrgrpid", "name", "users_status"], "sortfield": "name" })).await?;
        Ok(v.as_array().cloned().unwrap_or_default().into_iter().map(|g| json!({
            "usrgrpid": g["usrgrpid"].as_str().unwrap_or(""),
            "name": g["name"].as_str().unwrap_or(""),
            "disabled": int_field(&g["users_status"]) == 1,
        })).collect())
    }

    /// Whether the paired token's own user is of the Super admin type — the one type whose
    /// `user.get` lists every user, so an absence from its answer means the user is gone. Asked
    /// with `user.checkAuthentication {token}` (no bearer: the token is the parameter), which
    /// names the user and, on 7.0, its `type`; when it does not, the user's own `role.type`
    /// through `user.get` (everybody sees themselves). Any failure is an error, which the caller
    /// takes as "not known to be complete". The token is in no error and no log.
    pub async fn token_user_is_super_admin(&self) -> Result<bool, String> {
        if self.token.is_empty() {
            return Err("no API token".into());
        }
        let me = self.call_as("user.checkAuthentication", json!({ "token": self.token }), false).await.map_err(|e| e.message)?;
        let ty = int_field(&me["type"]);
        if ty > 0 {
            return Ok(ty == 3);
        }
        let userid = me["userid"].as_str().filter(|s| !s.is_empty()).ok_or("user.checkAuthentication named no user")?;
        let v = self.call("user.get", json!({ "userids": [userid], "output": ["userid"], "selectRole": ["type"] })).await?;
        let ty = int_field(&v[0]["role"]["type"]);
        if ty == 0 {
            return Err("the token's own user type could not be read".into());
        }
        Ok(ty == 3)
    }

    /// Every Zabbix user with their user groups and role — what the Zabbix users table and the
    /// role-map preview read, so a person's groups are as Zabbix has them now, not as they were
    /// at their last sign-in. Needs `user.get` on the paired token (modules 2.1.20; a site paired
    /// earlier pairs again or adds it by hand). The role's type is the user type.
    pub async fn users(&self) -> Result<Vec<ZbxUser>, String> {
        let v = self.call("user.get", json!({
            "output": ["userid", "username", "roleid"],
            "selectUsrgrps": ["usrgrpid", "name"],
            "selectRole": ["roleid", "name", "type"],
        })).await?;
        Ok(v.as_array().cloned().unwrap_or_default().into_iter().filter_map(|u| {
            let username = u["username"].as_str().or_else(|| u["alias"].as_str())?.to_string();
            let groups = u["usrgrps"].as_array().cloned().unwrap_or_default().iter()
                .filter_map(crate::zbx_sso::GroupRef::from_value).collect();
            Some(ZbxUser {
                username,
                user_type: int_field(&u["role"]["type"]),
                role: u["role"]["name"].as_str().map(str::to_string).filter(|s| !s.is_empty()),
                groups,
            })
        }).collect())
    }

    pub async fn clusters(&self) -> Result<(Vec<ZbxCluster>, Vec<String>, Vec<(String, usize)>), String> {
        let out = json!(["templateid", "host"]);
        let mac = json!(["macro", "value", "type"]);
        let named = self.call("template.get", json!({ "filter": { "host": [&self.template, JUMP_TEMPLATE] },
                                                      "output": out, "selectMacros": mac })).await?;
        let family = self.call("template.get", json!({ "search": { "host": TEMPLATE_FAMILY }, "startSearch": true,
                                                       "output": out, "selectMacros": mac })).await?;
        let empty = vec![];
        let mut tpls: Vec<Value> = vec![];
        for t in named.as_array().unwrap_or(&empty).iter().chain(family.as_array().unwrap_or(&empty)) {
            if !tpls.iter().any(|x| x["templateid"] == t["templateid"]) {
                tpls.push(t.clone());
            }
        }
        let tpls = &tpls;
        let is_cluster_tpl = |t: &Value| t["host"].as_str().is_some_and(|h| h == self.template || h.starts_with(TEMPLATE_FAMILY));
        if !tpls.iter().any(is_cluster_tpl) {
            // Name the way out. This is what a correctly paired, correctly tokened install
            // reports when nobody has created the cluster template yet, and on its own it
            // reads like a bug in the pairing rather than one missing object.
            return Err(format!(
                "no template named {:?} in Zabbix. The Clients module writes it — open \
                 Cluster Management in Zabbix and use \"Write master template\". If your \
                 clusters already sit on a template with a different name, point this at it \
                 instead: Config \u{2192} Zabbix in ElasticPro, or ELASTICPRO_ZABBIX_CLUSTER_TEMPLATE \
                 on the server",
                self.template));
        }
        let globals = self.call("usermacro.get", json!({ "globalmacro": true, "output": ["macro", "value", "type"] })).await?;
        let ugs = self.call("usergroup.get", json!({ "output": ["name", "users_status"], "selectHostGroupRights": "extend" })).await?;
        let (gm, ugs) = (globals.as_array().unwrap_or(&empty), ugs.as_array().unwrap_or(&empty));
        let mut ok = vec![];
        let mut skipped = vec![];
        let mut read = vec![];
        let mut seen = std::collections::HashSet::new();
        for tpl in tpls {
            let hosts = self.call("host.get", json!({
                "templateids": [tpl["templateid"]], "filter": { "status": 0 },
                "output": ["hostid", "host", "name"], "selectMacros": ["macro", "value", "type"],
                "selectHostGroups": ["groupid", "name"], "selectTags": ["tag", "value"],
            })).await?;
            let tm = tpl["macros"].as_array().unwrap_or(&empty);
            read.push((tpl["host"].as_str().unwrap_or("").to_string(), hosts.as_array().map_or(0, |a| a.len())));
            for h in hosts.as_array().unwrap_or(&empty) {
                if !seen.insert(h["hostid"].as_str().unwrap_or("").to_string()) {
                    continue;
                }
                let groups: Vec<String> = h["hostgroups"].as_array().into_iter().flatten()
                    .filter_map(|g| g["groupid"].as_str().map(String::from)).collect();
                let macros = resolve_macros(h["macros"].as_array().unwrap_or(&empty), tm, gm);
                match cluster_from(h, &macros, readers(&groups, ugs)) {
                    Ok(c) => ok.push(c),
                    Err(why) => skipped.push(why),
                }
            }
        }
        // A host that says where a cluster is but is on none of those templates: named, with
        // the templates it is on, rather than left out of the count without a word.
        let carriers = self.call("usermacro.get", json!({ "filter": { "macro": "{$ELASTICSEARCH.HOST}" }, "output": ["hostid"] })).await?;
        let stray: Vec<String> = carriers.as_array().unwrap_or(&empty).iter()
            .filter_map(|m| m["hostid"].as_str().map(String::from))
            .filter(|id| !seen.contains(id) && !tpls.iter().any(|t| t["templateid"].as_str() == Some(id.as_str())))
            .collect::<std::collections::BTreeSet<_>>().into_iter().collect();
        if !stray.is_empty() {
            let hosts = self.call("host.get", json!({ "hostids": stray, "filter": { "status": 0 }, "templated_hosts": false,
                                                      "output": ["hostid", "host", "name"], "selectParentTemplates": ["host"] })).await?;
            let names: Vec<&str> = read.iter().filter(|(n, _)| n != JUMP_TEMPLATE).map(|(n, _)| n.as_str()).collect();
            for h in hosts.as_array().unwrap_or(&empty) {
                let on: Vec<&str> = h["parentTemplates"].as_array().into_iter().flatten().filter_map(|t| t["host"].as_str()).collect();
                skipped.push(format!(
                    "{}: has {{$ELASTICSEARCH.HOST}} but is on {} — not a cluster template ({}). Link it to {:?}, or name its template in ELASTICPRO_ZABBIX_CLUSTER_TEMPLATE",
                    h["name"].as_str().unwrap_or("?"),
                    if on.is_empty() { "no template".to_string() } else { on.join(", ") },
                    names.join(", "), self.template));
            }
        }
        Ok((ok, skipped, read))
    }
}

/// The process-wide limit on open Zabbix API calls.
fn zabbix_slots() -> &'static tokio::sync::Semaphore {
    static S: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    S.get_or_init(|| tokio::sync::Semaphore::new(crate::gate::config().zabbix_concurrency))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 0.3.110: a delete is refused before any request: the Zabbix address listens, and nothing
    /// connects to it.
    #[tokio::test]
    async fn a_delete_is_refused_and_never_sent() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let z = Zabbix::build(Some(format!("http://{}/api_jsonrpc.php", listener.local_addr().unwrap())), "t".into(), String::new(), true, None);
        for method in ["host.delete", "user.delete", "usergroup.delete", "template.delete", "Host.Delete", "host.massremove", "user.massremove", "usergroup.massremove"] {
            let e = z.call(method, json!([])).await.unwrap_err();
            assert_eq!(e, format!("ElasticPro never deletes in Zabbix ({method})"));
            let e = z.call_as(method, json!([]), true).await.unwrap_err();
            assert_eq!((e.kind, e.message), ("refused", format!("ElasticPro never deletes in Zabbix ({method})")));
        }
        assert!(matches!(listener.accept(), Err(ref e) if e.kind() == std::io::ErrorKind::WouldBlock), "a request reached Zabbix");
        assert!(never_deletes("host.get").is_none() && never_deletes("host.create").is_none() && never_deletes("template.massremove").is_none());
    }

    fn m(name: &str, value: &str, ty: &str) -> Value {
        json!({ "macro": name, "value": value, "type": ty })
    }

    fn host() -> Value {
        json!({ "hostid": "10700", "host": "vm-1 cluster", "name": "vm-1 cluster" })
    }

    #[test]
    fn host_macros_win_over_template_and_global() {
        let r = resolve_macros(
            &[m("{$ELASTICSEARCH.HOST}", "10.0.0.5", "0")],
            &[m("{$ELASTICSEARCH.HOST}", "<SET ELASTICSEARCH HOST>", "0"), m("{$ELASTICSEARCH.PORT}", "9200", "0")],
            &[m("{$ELASTICSEARCH.PORT}", "9999", "0"), m("{$ELASTICSEARCH.SCHEME}", "http", "0")],
        );
        assert_eq!(r["{$ELASTICSEARCH.HOST}"].1, "10.0.0.5");
        assert_eq!(r["{$ELASTICSEARCH.PORT}"].1, "9200", "the template beats a global");
        assert_eq!(r["{$ELASTICSEARCH.SCHEME}"].1, "http", "a global fills what nothing else sets");
    }

    #[test]
    fn a_host_becomes_a_cluster() {
        let mac = resolve_macros(&[
            m("{$ELASTICSEARCH.HOST}", "203.0.113.12", "0"), m("{$ELASTICSEARCH.SCHEME}", "http", "0"),
            m("{$ELASTICSEARCH.PORT}", "9200", "0"), m("{$ELASTICSEARCH.USERNAME}", "elastic", "0"),
            m("{$ELASTICSEARCH.PASSWORD}", "secret/elasticpro/vm-1:password", "2"),
            m("{$ELASTICSEARCH.JUMPHOST}", "jumpwin", "0"), m("{$GRP.CLIENT}", "vm-1", "0"),
        ], &[], &[]);
        let c = cluster_from(&host(), &mac, vec!["ES vm-1".into()]).unwrap();
        assert_eq!(c.url, "http://203.0.113.12:9200");
        assert_eq!(c.password, PasswordRef::Vault("secret/elasticpro/vm-1:password".into()));
        assert_eq!(c.jump.as_deref(), Some("jumpwin"));
        assert_eq!(c.client.as_deref(), Some("vm-1"));
        assert_eq!(c.id(), "zbx-vm-1-cluster");
    }

    #[test]
    fn a_password_on_the_host_is_its_own_one_inherited_is_not() {
        let own = json!({ "hostid": "1", "host": "h", "macros": [m("{$ELASTICSEARCH.HOST}", "es", "0"), m("{$ELASTICSEARCH.PASSWORD}", "", "1")] });
        let mac = resolve_macros(own["macros"].as_array().unwrap(), &[], &[]);
        assert!(cluster_from(&own, &mac, vec![]).unwrap().password_on_host);
        let inherited = json!({ "hostid": "2", "host": "g", "macros": [m("{$ELASTICSEARCH.HOST}", "es", "0")] });
        let mac = resolve_macros(inherited["macros"].as_array().unwrap(), &[], &[m("{$ELASTICSEARCH.PASSWORD}", "", "1")]);
        let c = cluster_from(&inherited, &mac, vec![]).unwrap();
        assert_eq!(c.password, PasswordRef::SecretMacro, "the default is a Secret macro too");
        assert!(!c.password_on_host, "…but not this host's own");
    }

    #[test]
    fn a_secret_macro_is_reported_as_unreadable_not_empty() {
        let mac = resolve_macros(&[m("{$ELASTICSEARCH.HOST}", "es", "0"), m("{$ELASTICSEARCH.PASSWORD}", "", "1")], &[], &[]);
        assert_eq!(cluster_from(&host(), &mac, vec![]).unwrap().password, PasswordRef::SecretMacro);
    }

    #[test]
    fn a_host_that_is_not_filled_in_is_skipped_with_a_reason() {
        let unset = resolve_macros(&[], &[m("{$ELASTICSEARCH.HOST}", "<SET ELASTICSEARCH HOST>", "0")], &[]);
        assert!(cluster_from(&host(), &unset, vec![]).unwrap_err().contains("is not set"));
        let bad = resolve_macros(&[m("{$ELASTICSEARCH.HOST}", "es", "0"), m("{$ELASTICSEARCH.SCHEME}", "ftp", "0")], &[], &[]);
        assert!(cluster_from(&host(), &bad, vec![]).is_err());
        let port = resolve_macros(&[m("{$ELASTICSEARCH.HOST}", "es", "0"), m("{$ELASTICSEARCH.PORT}", "92x", "0")], &[], &[]);
        assert!(cluster_from(&host(), &port, vec![]).is_err());
    }

    #[test]
    fn readers_follow_zabbix_permissions() {
        let ugs = vec![
            json!({ "name": "ES vm-1", "users_status": "0", "hostgroup_rights": [{ "id": "30", "permission": "2" }] }),
            json!({ "name": "NOC", "users_status": "0", "hostgroup_rights": [{ "id": "30", "permission": "3" }, { "id": "31", "permission": "0" }] }),
            json!({ "name": "Other client", "users_status": "0", "hostgroup_rights": [{ "id": "40", "permission": "2" }] }),
            json!({ "name": "Disabled", "users_status": "1", "hostgroup_rights": [{ "id": "30", "permission": "3" }] }),
        ];
        assert_eq!(readers(&["30".into()], &ugs), vec!["ES vm-1", "NOC"]);
        // A deny on any of the host's groups wins, as it does in Zabbix.
        assert_eq!(readers(&["30".into(), "31".into()], &ugs), vec!["ES vm-1"]);
        assert!(readers(&["99".into()], &ugs).is_empty());
    }

    #[test]
    fn a_cluster_behind_the_windows_jump_host_names_it() {
        let m: HashMap<String, (i64, String)> = [("{$ELASTICSEARCH.HOST}", "10.1.0.5"), ("{$WJ.HOST}", "Jump-Win.acme.local"), ("{$WJ.PORT}", "2222")]
            .into_iter().map(|(k, v)| (k.to_string(), (0, v.to_string()))).collect();
        let c = cluster_from(&json!({ "hostid": "9", "host": "acme-ES-Cluster" }), &m, vec![]).unwrap();
        assert_eq!(c.jump_addr, Some(("Jump-Win.acme.local".to_string(), 2222)));
        assert_eq!(c.jump, None);
        // Port 22 when the page left it out.
        let mut m2 = m.clone();
        m2.remove("{$WJ.PORT}");
        assert_eq!(cluster_from(&json!({ "hostid": "9", "host": "a" }), &m2, vec![]).unwrap().jump_addr.unwrap().1, 22);
        // Matched to one of ElasticPro's jump hosts by address (any case) and port.
        let jumps = [("dc-jump", "jump-win.acme.local", 2222u16), ("other", "jump-win.acme.local", 22)];
        assert_eq!(match_jump(&c.jump_addr.clone().unwrap(), jumps.iter().copied()), Some("dc-jump".into()));
        assert_eq!(match_jump(&("elsewhere".into(), 22), jumps.iter().copied()), None);
    }

    #[test]
    fn the_type_tag_seeds_the_cluster_kind() {
        let mut m = HashMap::new();
        m.insert("{$ELASTICSEARCH.HOST}".to_string(), (0, "10.0.0.5".to_string()));
        let with = |tags: Value| cluster_from(&json!({ "hostid": "9", "host": "a", "tags": tags }), &m, vec![]).unwrap().kind;
        assert_eq!(with(json!([{ "tag": "elasticpro:type", "value": "CI" }])), Some("ci".into()));
        assert_eq!(with(json!([{ "tag": "other", "value": "x" }, { "tag": "elasticpro:type", "value": "On-Prem" }])), Some("onprem".into()));
        assert_eq!(with(json!([{ "tag": "elasticpro:type", "value": "cloud" }])), None, "an unknown type seeds nothing");
        assert_eq!(with(json!([])), None);
        assert_eq!(cluster_from(&json!({ "hostid": "9", "host": "a" }), &m, vec![]).unwrap().kind, None, "no tags asked for: none");
    }

    #[test]
    fn ids_are_stable_and_prefixed() {
        assert_eq!(slug("  ACME Prod / DR  "), "acme-prod-dr");
        let c = ZbxCluster { hostid: "1".into(), host: "Prod ES".into(), name: "x".into(), url: String::new(),
                             username: String::new(), password: PasswordRef::Missing, jump: None, jump_addr: None, client: None, readers: vec![],
                             password_on_host: false, kind: None, address_macros: String::new() };
        assert_eq!(c.id(), "zbx-prod-es");
    }
}
