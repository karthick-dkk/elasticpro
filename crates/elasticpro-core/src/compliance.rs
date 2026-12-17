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

/// Whether a cluster may live at `url`. `routed`: it is reached through a jump host, so a
/// name is resolved on the far side and only an address written in the URL can be checked
/// here. A name reached directly is resolved only when an allow list is set (every address it
/// resolves to must be inside it; a name that does not resolve cannot be checked and is refused).
pub fn check_cluster_address(url: &str, routed: bool, allowed: &[String]) -> Result<(), String> {
    let Some((host, port)) = host_port(url) else { return Ok(()) };
    let inside = |ip: IpAddr| allowed.is_empty() || crate::zbx_link::source_allowed(allowed, ip);
    let judge = |ip: IpAddr| -> Result<(), String> {
        if link_local(ip) {
            return Err(format!("{ip} is a link-local address (169.254.0.0/16, fe80::/10), which is never a cluster — cloud metadata services live there"));
        }
        if !inside(ip) {
            return Err(format!("{ip} is outside ALLOWED_CLUSTER_CIDRS ({})", allowed.join(", ")));
        }
        Ok(())
    };
    if let Ok(ip) = host.parse::<IpAddr>() {
        return judge(ip);
    }
    if allowed.is_empty() || routed {
        return Ok(());
    }
    use std::net::ToSocketAddrs as _;
    let addrs: Vec<IpAddr> = match (host.as_str(), port).to_socket_addrs() {
        Ok(a) => a.map(|s| s.ip()).collect(),
        Err(e) => return Err(format!("{host} could not be resolved to check it against ALLOWED_CLUSTER_CIDRS: {e}")),
    };
    if addrs.is_empty() {
        return Err(format!("{host} resolved to no address to check against ALLOWED_CLUSTER_CIDRS"));
    }
    addrs.into_iter().try_for_each(judge)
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

/// One setting in force that turns a check off.
#[derive(Clone, Debug, PartialEq)]
pub struct Notice {
    pub id: &'static str,
    pub text: String,
}

impl Notice {
    pub fn to_json(&self) -> Value {
        json!({ "id": self.id, "text": self.text })
    }
}

impl crate::bridge::Core {
    /// The settings in force that turn a check off. With strict mode on, the same list is what
    /// is being overridden (each is refused where it takes effect).
    pub fn compliance_notices(&self) -> Vec<Notice> {
        let mut out = vec![];
        if self.pins.accept_all() {
            out.push(Notice { id: "defaults_tls_insecure", text: "defaults.tls is insecure: no cluster certificate and no SSH host key is checked".into() });
        }
        let (insecure, plain): (Vec<String>, Vec<String>) = {
            let clusters = self.primed_clusters_brief();
            let insecure = clusters.iter().filter(|c| c.2.as_deref().is_some_and(|t| crate::tls::TlsMode::parse(Some(t)) == crate::tls::TlsMode::Insecure))
                .map(|c| c.0.clone()).collect();
            let plain = clusters.iter().filter(|c| c.1.trim().to_ascii_lowercase().starts_with("http://") && c.3).map(|c| c.0.clone()).collect();
            (insecure, plain)
        };
        if !insecure.is_empty() {
            out.push(Notice { id: "cluster_tls_insecure", text: format!("{} cluster(s) set to tls: insecure: {}", insecure.len(), insecure.join(", ")) });
        }
        if !plain.is_empty() {
            out.push(Notice { id: "http_with_credentials", text: format!("{} cluster(s) send a credential over http://: {}", plain.len(), plain.join(", ")) });
        }
        if std::env::var("ELASTICPRO_ZABBIX_API_INSECURE").is_ok_and(|v| v == "1") {
            out.push(Notice { id: "zabbix_api_insecure", text: "ELASTICPRO_ZABBIX_API_INSECURE=1: the Zabbix API certificate is not checked".into() });
        } else if !self.zbx_link.resolved().verify_tls {
            out.push(Notice { id: "zabbix_api_insecure", text: "Config › Zabbix: Verify TLS is off, the Zabbix API certificate is not checked".into() });
        }
        let mail = self.mail_security_in_force();
        if mail == Some(crate::report::mail::Security::None) {
            out.push(Notice { id: "smtp_unencrypted", text: "the mail server is set to security: none, report mail is sent unencrypted".into() });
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
