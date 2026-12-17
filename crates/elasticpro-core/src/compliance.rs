//! `COMPLIANCE_MODE`, the standing security notice, and the cluster address rules
//! (docs/HANDBOOK.md, "Compliance mode").
//!
//! A few settings exist for labs and turn a check off: `tls: insecure` on a cluster or in
//! `defaults` (which also stops SSH host-key checks), `ELASTICPRO_ZABBIX_API_INSECURE` and the
//! Zabbix link's *Verify TLS* off, a mail server with `security: none`, and a cluster reached
//! over `http://` with a credential. With `COMPLIANCE_MODE=strict` each of them is **refused**
//! where it takes effect — a certificate is checked whatever the setting says, a credential is
//! not sent over `http://`, mail is not sent unencrypted — and refused where it is saved. With
//! the mode off (the default, so an existing install keeps working) each one that is in force is
//! named once per start in the activity log (`compliance_notice`) and carried in the health and
//! config payloads as a standing notice, so it is never silent.
//!
//! Cluster addresses (S34): a link-local address (`169.254.0.0/16`, `fe80::/10` — where cloud
//! metadata services live) is never a cluster. `ALLOWED_CLUSTER_CIDRS` narrows further: every
//! address a cluster URL names, or resolves to when it is reached directly, must be inside one.
//! The URL is read by the same parser the HTTP client uses, and a request is checked again on
//! the address it connects to (the client's resolver) and on every redirect.

use std::net::IpAddr;
use std::sync::OnceLock;

use serde_json::{json, Value};

/// The environment variable `COMPLIANCE_MODE` (config.txt) becomes.
pub const ENV: &str = "ELASTICPRO_COMPLIANCE_MODE";
/// The environment variable `ALLOWED_CLUSTER_CIDRS` becomes.
pub const CIDRS_ENV: &str = "ELASTICPRO_ALLOWED_CLUSTER_CIDRS";
/// The certificate nginx serves, mounted read-only into the core (the key never is).
pub const TLS_CERT_ENV: &str = "ELASTICPRO_TLS_CERT_FILE";
pub const DEFAULT_TLS_CERT: &str = "/run/elasticpro-tls/fullchain.pem";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Off,
    Strict,
}

impl Mode {
    pub fn parse(v: Option<&str>) -> Mode {
        match v.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("strict") => Mode::Strict,
            _ => Mode::Off,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self { Mode::Off => "off", Mode::Strict => "strict" }
    }
}

/// The mode, read once (config.txt has put it into the environment before anything asks).
pub fn mode() -> Mode {
    static M: OnceLock<Mode> = OnceLock::new();
    *M.get_or_init(|| {
        let m = Mode::parse(std::env::var(ENV).ok().as_deref());
        if m == Mode::Strict {
            tracing::info!(target: "audit", "COMPLIANCE_MODE=strict: insecure TLS, plain-http credentials and unencrypted mail are refused");
        }
        m
    })
}

pub fn strict() -> bool {
    mode() == Mode::Strict
}

/// The refusal a strict mode gives, with the setting that would allow it named.
pub fn refusal(what: &str) -> Value {
    json!({ "ok": false, "kind": "compliance_refused",
            "message": format!("COMPLIANCE_MODE=strict refuses this: {what}") })
}

/* ------------------------------------- addresses ------------------------------------- */

/// Link-local: never a cluster (cloud metadata endpoints live at 169.254.169.254 and fe80::).
pub fn link_local(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_link_local(),
        IpAddr::V6(v) => match v.to_ipv4_mapped() {
            Some(v4) => v4.is_link_local(),
            None => (v.segments()[0] & 0xffc0) == 0xfe80,
        },
    }
}

/// `ALLOWED_CLUSTER_CIDRS`, as written: entries separated by commas or spaces. Empty: no limit.
pub fn allowed_from(text: Option<&str>) -> Vec<String> {
    text.unwrap_or("").split([',', ' ', '\n']).map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
}

pub fn allowed_from_env() -> Vec<String> {
    allowed_from(std::env::var(CIDRS_ENV).ok().as_deref())
}

/// `ALLOWED_CLUSTER_CIDRS`, read once: what every outgoing cluster request is checked against.
pub fn allowed_cached() -> &'static [String] {
    static A: OnceLock<Vec<String>> = OnceLock::new();
    A.get_or_init(allowed_from_env)
}

/// The host and port a cluster URL names (`https://user@[::1]:9200/x` → `::1`, 9200).
pub fn host_port(url: &str) -> Option<(String, u16)> {
    let (scheme, rest) = url.trim().split_once("://")?;
    let authority = rest.split(['/', '?', '#']).next()?;
    let hostport = authority.rsplit_once('@').map(|(_, h)| h).unwrap_or(authority);
    let default = if scheme.eq_ignore_ascii_case("https") { 443 } else { 80 };
    if let Some(v6) = hostport.strip_prefix('[') {
        let (h, after) = v6.split_once(']')?;
        let port = after.strip_prefix(':').and_then(|p| p.parse().ok()).unwrap_or(default);
        return Some((h.to_string(), port));
    }
    match hostport.rsplit_once(':') {
        Some((h, p)) if !h.contains(':') => Some((h.to_string(), p.parse().unwrap_or(default))),
        _ => Some((hostport.to_string(), default)),
    }
}

/// Whether a request to `base` would carry a credential in plain text: `http://` with an
/// `Authorization` header (`header`) or a `user:password@` in the URL.
pub fn plain_credential(base: &str, header: bool) -> bool {
    let b = base.trim();
    let Some((scheme, rest)) = b.split_once("://") else { return false };
    let in_url = rest.split(['/', '?', '#']).next().is_some_and(|a| a.contains('@'));
    scheme.eq_ignore_ascii_case("http") && (header || in_url)
}

/// An address as one family: an IPv4-mapped IPv6 address (`::ffff:169.254.169.254`) is the
/// IPv4 address it carries, for the link-local rule and for the allow list alike.
pub fn canonical(ip: IpAddr) -> IpAddr {
    match ip {
        IpAddr::V6(v) => v.to_ipv4_mapped().map(IpAddr::V4).unwrap_or(IpAddr::V6(v)),
        v4 => v4,
    }
}

/// Whether a cluster may be at `ip`: never link-local, and inside `allowed` when it is set.
pub fn judge_ip(ip: IpAddr, allowed: &[String]) -> Result<(), String> {
    let ip = canonical(ip);
    if link_local(ip) {
        return Err(format!("{ip} is a link-local address (169.254.0.0/16, fe80::/10), which is never a cluster — cloud metadata services live there"));
    }
    if !allowed.is_empty() && !crate::zbx_link::source_allowed(allowed, ip) {
        return Err(format!("{ip} is outside ALLOWED_CLUSTER_CIDRS ({})", allowed.join(", ")));
    }
    Ok(())
}

/// What a cluster URL names as its host, read the way the HTTP client reads it (the WHATWG
/// URL parser: `0xa9fea9fe`, `2852039166` and `0251.0376.0251.0376` are all 169.254.169.254).
pub enum UrlHost {
    Ip(IpAddr),
    Name(String, u16),
}

/// The host of `url` as the request will reach it. A URL that does not parse, or names no
/// host, is refused: what cannot be read cannot be checked.
pub fn url_host(url: &str) -> Result<UrlHost, String> {
    let u = reqwest::Url::parse(url.trim()).map_err(|e| format!("the address cannot be read as a URL ({e})"))?;
    let host = u.host_str().filter(|h| !h.is_empty()).ok_or_else(|| "the address names no host".to_string())?;
    // The parser has already turned every IPv4 spelling into dotted form and put IPv6 in [].
    let bare = host.strip_prefix('[').and_then(|h| h.strip_suffix(']')).unwrap_or(host);
    match bare.parse::<IpAddr>() {
        Ok(ip) => Ok(UrlHost::Ip(ip)),
        Err(_) => Ok(UrlHost::Name(bare.trim_end_matches('.').to_string(), u.port_or_known_default().unwrap_or(9200))),
    }
}

/// The addresses `host` resolves to here (blocking).
pub fn resolve_here(host: &str, port: u16) -> std::io::Result<Vec<IpAddr>> {
    use std::net::ToSocketAddrs as _;
    Ok((host, port).to_socket_addrs()?.map(|s| s.ip()).collect())
}

/// Whether a cluster may live at `url`, checked when it is saved. `routed`: it is reached
/// through a jump host, so a name is resolved on the far side and only an address written in
/// the URL can be checked here. A name reached directly is always resolved: every address must
/// pass [`judge_ip`]. A name that does not resolve is refused only under an allow list (with
/// none there is nothing to measure it against but link-local, and nothing is reached).
/// Requests are checked again where they connect (`http.rs`, its resolver and redirect policy).
pub fn check_cluster_address(url: &str, routed: bool, allowed: &[String]) -> Result<(), String> {
    check_cluster_address_with(url, routed, allowed, resolve_here)
}

pub fn check_cluster_address_with(url: &str, routed: bool, allowed: &[String],
                                  resolve: impl Fn(&str, u16) -> std::io::Result<Vec<IpAddr>>) -> Result<(), String> {
    match url_host(url)? {
        UrlHost::Ip(ip) => judge_ip(ip, allowed),
        UrlHost::Name(_, _) if routed => Ok(()),
        UrlHost::Name(host, port) => {
            let addrs = match resolve(&host, port) {
                Ok(a) => a,
                Err(_) if allowed.is_empty() => return Ok(()),
                Err(e) => return Err(format!("{host} could not be resolved to check it against ALLOWED_CLUSTER_CIDRS: {e}")),
            };
            if addrs.is_empty() && !allowed.is_empty() {
                return Err(format!("{host} resolved to no address to check against ALLOWED_CLUSTER_CIDRS"));
            }
            addrs.into_iter().try_for_each(|ip| judge_ip(ip, allowed).map_err(|why| format!("{host} resolves to {why}")))
        }
    }
}

/// Before a request: only what needs no lookup — the URL must parse and an address written in
/// it must pass. A name is judged where the client resolves it ([`judge_ip`] in `http.rs`).
pub fn check_request_address(url: &str, allowed: &[String]) -> Result<(), String> {
    match url_host(url)? {
        UrlHost::Ip(ip) => judge_ip(ip, allowed),
        UrlHost::Name(_, _) => Ok(()),
    }
}

/* --------------------------------- the TLS certificate --------------------------------- */

/// Whole days until the certificate in `path` (PEM, the first one) expires; negative once it
/// has. `None` when there is no file or it does not parse — unknown, never zero.
pub fn cert_days_left(path: &std::path::Path, now_secs: i64) -> Option<i64> {
    let text = std::fs::read(path).ok()?;
    let (_, pem) = x509_parser::pem::parse_x509_pem(&text).ok()?;
    let cert = pem.parse_x509().ok()?;
    let not_after = cert.validity().not_after.timestamp();
    Some((not_after - now_secs).div_euclid(86_400))
}

pub fn tls_cert_path() -> std::path::PathBuf {
    std::env::var(TLS_CERT_ENV).ok().filter(|v| !v.trim().is_empty()).map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from(DEFAULT_TLS_CERT))
}

/* ---------------------------------------- notices ---------------------------------------- */

/// One setting in force that turns a check off. `text` may name clusters (it is for the
/// health payload and the activity log, which an administrator reads); [`Notice::export`] never
/// does — it is what leaves the host (Zabbix).
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub id: &'static str,
    /// How many places the setting is in force (clusters for the per-cluster ones, else 1).
    pub count: usize,
    pub text: String,
}

impl Notice {
    pub fn to_json(&self) -> Value {
        json!({ "id": self.id, "count": self.count, "text": self.text })
    }

    /// The form that leaves the host: the id and the count, no cluster name or address
    /// (`cluster_tls_insecure=3`).
    pub fn export(&self) -> String {
        format!("{}={}", self.id, self.count)
    }
}

impl crate::bridge::Core {
    /// The settings in force that turn a check off. With strict mode on, the same list is what
    /// is being overridden (each is refused where it takes effect).
    pub fn compliance_notices(&self) -> Vec<Notice> {
        let mut out = vec![];
        if self.pins.accept_all() {
            out.push(Notice { id: "defaults_tls_insecure", count: 1, text: "defaults.tls is insecure: no cluster certificate and no SSH host key is checked".into() });
        }
        let (insecure, plain): (Vec<String>, Vec<String>) = {
            let clusters = self.primed_clusters_brief();
            let insecure = clusters.iter().filter(|c| c.2.as_deref().is_some_and(|t| crate::tls::TlsMode::parse(Some(t)) == crate::tls::TlsMode::Insecure))
                .map(|c| c.0.clone()).collect();
            let plain = clusters.iter().filter(|c| c.1.trim().to_ascii_lowercase().starts_with("http://") && c.3).map(|c| c.0.clone()).collect();
            (insecure, plain)
        };
        if !insecure.is_empty() {
            out.push(Notice { id: "cluster_tls_insecure", count: insecure.len(), text: format!("{} cluster(s) set to tls: insecure: {}", insecure.len(), insecure.join(", ")) });
        }
        if !plain.is_empty() {
            out.push(Notice { id: "http_with_credentials", count: plain.len(), text: format!("{} cluster(s) send a credential over http://: {}", plain.len(), plain.join(", ")) });
        }
        if std::env::var("ELASTICPRO_ZABBIX_API_INSECURE").is_ok_and(|v| v == "1") {
            out.push(Notice { id: "zabbix_api_insecure", count: 1, text: "ELASTICPRO_ZABBIX_API_INSECURE=1: the Zabbix API certificate is not checked".into() });
        } else if !self.zbx_link.resolved().verify_tls {
            out.push(Notice { id: "zabbix_api_insecure", count: 1, text: "Config › Zabbix: Verify TLS is off, the Zabbix API certificate is not checked".into() });
        }
        let mail = self.mail_security_in_force();
        if mail == Some(crate::report::mail::Security::None) {
            out.push(Notice { id: "smtp_unencrypted", count: 1, text: "the mail server is set to security: none, report mail is sent unencrypted".into() });
        }
        out
    }

    /// The security block of the health payload (`SYSTEM_HEALTH`): the mode, the standing
    /// notice, the activity log's security counts and the served certificate's days left.
    pub fn security_state(&self) -> Value {
        let notices: Vec<Value> = self.compliance_notices().iter().map(Notice::to_json).collect();
        let now = (crate::fleet::now_ms() / 1000) as i64;
        json!({
            "complianceMode": mode().as_str(),
            "notice": !notices.is_empty(),
            "notices": notices,
            "figures": self.activity_security_figures(),
            "tlsCertDaysLeft": cert_days_left(&tls_cert_path(), now),
            "tlsCertFile": tls_cert_path(),
        })
    }

    /// Once per start: each setting in force that turns a check off, as one activity event
    /// (`compliance_notice`, or `compliance_enforced` in strict mode).
    pub fn record_compliance_at_start(&self) {
        let notices = self.compliance_notices();
        if notices.is_empty() {
            return;
        }
        let action = if strict() { "compliance_enforced" } else { "compliance_notice" };
        let text = notices.iter().map(|n| n.text.as_str()).collect::<Vec<_>>().join("; ");
        tracing::warn!(target: "audit", mode = mode().as_str(), notices = %text, "security settings that turn a check off");
        let mut ev = crate::activity::ActivityEvent::system(action, self.edition(), None, None, None, text);
        ev.detail = Some(json!({ "mode": mode().as_str(), "notices": notices.iter().map(Notice::to_json).collect::<Vec<_>>() }));
        self.record_system_event(ev);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_mode_is_off_unless_strict_is_written() {
        assert_eq!(Mode::parse(None), Mode::Off);
        assert_eq!(Mode::parse(Some("")), Mode::Off);
        assert_eq!(Mode::parse(Some(" Strict ")), Mode::Strict);
        assert_eq!(Mode::parse(Some("on")), Mode::Off, "only the word strict turns it on");
        assert_eq!(refusal("x")["kind"], "compliance_refused");
    }

    #[test]
    fn link_local_addresses_are_never_clusters_and_others_pass() {
        for bad in ["https://169.254.169.254", "http://169.254.0.1:9200/", "https://[fe80::1]:9200", "https://u@169.254.1.1:9200", "https://[::ffff:169.254.169.254]"] {
            assert!(check_cluster_address(bad, false, &[]).unwrap_err().contains("link-local"), "{bad}");
        }
        for ok in ["https://127.0.0.1:9200", "https://10.0.0.5:9200", "https://[::1]:9200", "https://es.example.internal:9200"] {
            assert!(check_cluster_address(ok, false, &[]).is_ok(), "{ok}");
        }
        assert!(check_cluster_address("https://169.254.169.254", true, &[]).is_err(), "a jump route does not excuse a literal address");
    }

    #[test]
    fn an_allow_list_narrows_literal_addresses_and_names_reached_directly() {
        let allowed = allowed_from(Some("10.0.0.0/8, 192.168.1.0/24"));
        assert_eq!(allowed.len(), 2);
        assert!(check_cluster_address("https://10.2.3.4:9200", false, &allowed).is_ok());
        assert!(check_cluster_address("https://192.168.2.1:9200", false, &allowed).unwrap_err().contains("outside ALLOWED_CLUSTER_CIDRS"));
        assert!(check_cluster_address("https://localhost:9200", false, &allowed).is_err(), "localhost resolves to loopback, outside the list");
        assert!(check_cluster_address("https://far-side-only:9200", true, &allowed).is_ok(), "resolved on the jump host's side, not here");
        assert!(check_cluster_address("https://127.0.0.1:9200", false, &allowed_from(Some("127.0.0.0/8"))).is_ok());
        assert!(check_cluster_address("https://169.254.169.254", false, &allowed_from(Some("0.0.0.0/0"))).is_err(), "link-local even when allowed");
    }

    #[test]
    fn every_spelling_of_an_address_is_read_as_the_client_reads_it() {
        // Hex, decimal, octal, a trailing dot, an IPv4-mapped IPv6: all 169.254.169.254.
        for bad in ["https://0xa9fea9fe/", "http://2852039166:9200", "https://0251.0376.0251.0376", "https://169.254.169.254.",
                    "https://[::ffff:a9fe:a9fe]:9200", "https://[::ffff:169.254.169.254]", "https://u:p@0xA9.0xFE.0xA9.0xFE"] {
            let e = check_cluster_address(bad, false, &[]).unwrap_err();
            assert!(e.contains("169.254.169.254") && e.contains("link-local"), "{bad}: {e}");
            assert!(check_request_address(bad, &[]).is_err(), "{bad}");
            assert!(check_cluster_address(bad, true, &[]).is_err(), "a jump route does not excuse {bad}");
        }
        // A mapped address is judged as the IPv4 address against the list too.
        let allowed = allowed_from(Some("10.0.0.0/8"));
        assert!(check_cluster_address("https://[::ffff:10.1.2.3]:9200", false, &allowed).is_ok());
        assert!(check_cluster_address("https://[::ffff:192.168.1.1]:9200", false, &allowed).is_err());
        // What cannot be read cannot be checked.
        for unreadable in ["no scheme", "https://", "https://[::1", "http://exa mple:9200", ""] {
            assert!(check_cluster_address(unreadable, false, &[]).is_err(), "{unreadable:?}");
            assert!(check_request_address(unreadable, &[]).is_err(), "{unreadable:?}");
        }
    }

    #[test]
    fn a_name_reached_directly_is_resolved_and_judged_even_without_an_allow_list() {
        let metadata = |_: &str, _: u16| -> std::io::Result<Vec<IpAddr>> { Ok(vec!["169.254.169.254".parse().unwrap()]) };
        let e = check_cluster_address_with("https://metadata.internal:9200", false, &[], metadata).unwrap_err();
        assert!(e.contains("metadata.internal") && e.contains("link-local"), "{e}");
        // Mapped, from a resolver.
        let mapped = |_: &str, _: u16| -> std::io::Result<Vec<IpAddr>> { Ok(vec!["::ffff:169.254.1.1".parse().unwrap()]) };
        assert!(check_cluster_address_with("https://x:9200", false, &[], mapped).is_err());
        // One bad address among good ones is enough to refuse the save.
        let mixed = |_: &str, _: u16| -> std::io::Result<Vec<IpAddr>> { Ok(vec!["10.0.0.1".parse().unwrap(), "169.254.169.254".parse().unwrap()]) };
        assert!(check_cluster_address_with("https://x:9200", false, &[], mixed).is_err());
        // Through a jump host the name is the far side's: not resolved here.
        assert!(check_cluster_address_with("https://metadata.internal:9200", true, &[], metadata).is_ok());
        // Not resolvable: refused only under a list.
        let none = |_: &str, _: u16| -> std::io::Result<Vec<IpAddr>> { Err(std::io::Error::other("no such host")) };
        assert!(check_cluster_address_with("https://gone:9200", false, &[], none).is_ok());
        assert!(check_cluster_address_with("https://gone:9200", false, &allowed_from(Some("10.0.0.0/8")), none).is_err());
        // A request does no lookup before it connects: the client's resolver judges names.
        assert!(check_request_address("https://metadata.internal:9200", &[]).is_ok());
    }

    #[test]
    fn a_credential_over_plain_http_is_recognised_in_a_header_or_the_url() {
        assert!(plain_credential("http://es:9200", true));
        assert!(plain_credential("HTTP://u:p@es:9200/x", false));
        assert!(!plain_credential("http://es:9200", false), "no credential, nothing to protect");
        assert!(!plain_credential("https://u:p@es:9200", true));
        assert!(!plain_credential("http://es:9200/a@b", false), "an @ in the path is not userinfo");
    }

    #[test]
    fn a_saved_cluster_meets_the_address_and_strict_rules() {
        use crate::cluster_save::compliance_check;
        let c = |url: &str, tls: Option<&str>| {
            let mut v = json!({ "name": "a", "url": url });
            if let Some(t) = tls { v["tls"] = json!(t); }
            v
        };
        // Off: only the address rules.
        assert!(compliance_check(&c("http://es:9200", Some("insecure")), true, true, false, &[]).is_ok());
        let e = compliance_check(&c("http://169.254.169.254", None), true, false, false, &[]).unwrap_err();
        assert_eq!(e.kind, "address_refused");
        // Unchanged address: not checked again (an edit of other fields still saves).
        assert!(compliance_check(&c("http://169.254.169.254", None), false, false, false, &[]).is_ok());
        let allowed = vec!["10.0.0.0/8".to_string()];
        assert_eq!(compliance_check(&c("https://192.168.1.5:9200", None), true, false, false, &allowed).unwrap_err().kind, "address_refused");
        assert!(compliance_check(&c("https://10.1.2.3:9200", None), true, false, false, &allowed).is_ok());
        // Strict: insecure TLS and a credential over http:// are refused.
        assert_eq!(compliance_check(&c("https://es:9200", Some("insecure")), false, false, true, &[]).unwrap_err().kind, "compliance_refused");
        assert_eq!(compliance_check(&c("http://es:9200", None), false, true, true, &[]).unwrap_err().kind, "compliance_refused");
        assert_eq!(compliance_check(&c("http://u:p@es:9200", None), false, false, true, &[]).unwrap_err().kind, "compliance_refused");
        assert!(compliance_check(&c("http://es:9200", None), false, false, true, &[]).is_ok(), "no credential over http is allowed");
        assert!(compliance_check(&c("https://es:9200", Some("auto")), false, true, true, &[]).is_ok());
    }

    #[test]
    fn host_and_port_come_out_of_any_url_shape() {
        assert_eq!(host_port("https://a:9200/x"), Some(("a".into(), 9200)));
        assert_eq!(host_port("http://a"), Some(("a".into(), 80)));
        assert_eq!(host_port("https://u:p@[::1]:9201"), Some(("::1".into(), 9201)));
        assert_eq!(host_port("https://[fe80::1]"), Some(("fe80::1".into(), 443)));
        assert_eq!(host_port("no scheme"), None);
    }

    #[test]
    fn certificate_days_left_are_read_or_unknown() {
        let d = std::env::temp_dir().join(format!("ep-cert-{}-{}", std::process::id(), rand::random::<u32>()));
        std::fs::create_dir_all(&d).unwrap();
        let mut params = rcgen::CertificateParams::new(vec!["ep.example".into()]).unwrap();
        params.not_after = rcgen::date_time_ymd(2030, 1, 1);
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        let p = d.join("fullchain.pem");
        std::fs::write(&p, cert.pem()).unwrap();
        // 2029-12-22T00:00:00Z is 10 days before.
        assert_eq!(cert_days_left(&p, 1_892_592_000), Some(10));
        assert_eq!(cert_days_left(&p, 1_893_456_000 + 86_400 * 3), Some(-3), "expired is negative");
        assert_eq!(cert_days_left(&d.join("none.pem"), 0), None, "no file is unknown, not zero");
        std::fs::write(d.join("junk.pem"), "not a cert").unwrap();
        assert_eq!(cert_days_left(&d.join("junk.pem"), 0), None);
        std::fs::remove_dir_all(&d).ok();
    }
}
