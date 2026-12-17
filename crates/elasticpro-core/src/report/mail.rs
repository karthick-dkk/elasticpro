//! The mail server: its settings, and one SMTP session at a time.
//!
//! `<data>/mail.json` holds what an admin typed on Config › Volume fields › Mail server;
//! config.txt (`UI_SMTP_*`) wins over it field by field and locks the field. The password
//! is kept sealed under the cluster-secrets key (`ClusterSecrets::seal_own`), never in the
//! clear on disk and never in a reply or a log line: `MAIL_SETTINGS_GET` says
//! `passwordSet`, nothing more. With `UI_SMTP_PASSWORD_FILE` the password is read from that
//! file when a mail is sent, and not kept anywhere by the core.
//!
//! A password goes only to the server it was given for, as a cluster's credential goes only
//! to its destination (`ClusterSecrets::set_bound`). The stored one is sealed with its
//! destination — host, port, security, user — in the associated data and kept with that
//! destination beside it: change any of the four without typing the password again and it
//! is not used (`passwordSet: false`, `passwordStale: true`, "the mail server changed: type
//! the password again"), never handed to the new server. A password from config.txt goes
//! only to a server config.txt names: `UI_SMTP_PASSWORD_FILE` needs `UI_SMTP_HOST` (refused
//! at load otherwise), and while it is set port, security and user come from config.txt too
//! (or their built-in defaults) and cannot be changed from the page.
//!
//! "none" security is allowed only with no authentication: a password over plain text is
//! a password given away, so the combination is refused when saved and again when sent.
//!
//! A session is driven step by step — connect, TLS, auth, send — so `MAIL_TEST` can say
//! which one failed. No pool: a report goes out a few times a month.

use lettre::address::Envelope;
use lettre::message::header::ContentType;
use lettre::message::{Attachment, Mailbox, MultiPart, SinglePart};
use lettre::transport::smtp::authentication::{Credentials, Mechanism};
use lettre::transport::smtp::client::{AsyncSmtpConnection, TlsParameters};
use lettre::transport::smtp::commands::{Data, Mail, Rcpt};
use lettre::transport::smtp::extension::{ClientId, Extension, MailBodyParameter, MailParameter};
use lettre::transport::smtp::response::{Response, Severity};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::time::Duration;

pub const FILE: &str = "mail.json";
/// The start of the associated data the stored password is sealed with (`seal_aad`): moved
/// into another file or field, it no longer opens.
pub const SEAL_AAD_PREFIX: &str = "mail.json:password";
/// What a stored password says when its server was changed after it was typed.
pub const MOVED: &str = "the mail server changed: type the password again";

/// The destination a password is given for: `host:port:security:user`.
pub fn destination(host: &str, port: u16, security: Security, user: &str) -> String {
    format!("{host}:{port}:{}:{user}", security.as_str())
}

/// The associated data a password for `destination` is sealed with: opened for any other
/// destination, it does not open.
pub fn seal_aad(destination: &str) -> String {
    format!("{SEAL_AAD_PREFIX}:{destination}")
}
/// The longest wait for any one step; a whole session is bounded by `SESSION_TIMEOUT`.
pub const STEP_TIMEOUT: Duration = Duration::from_secs(20);
pub const SESSION_TIMEOUT: Duration = Duration::from_secs(90);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Security {
    #[default]
    Starttls,
    Tls,
    None,
}

impl Security {
    pub fn parse(s: &str) -> Option<Security> {
        match s.to_ascii_lowercase().as_str() {
            "starttls" => Some(Security::Starttls),
            "tls" => Some(Security::Tls),
            "none" => Some(Security::None),
            _ => None,
        }
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Security::Starttls => "starttls",
            Security::Tls => "tls",
            Security::None => "none",
        }
    }
    pub fn default_port(self) -> u16 {
        match self {
            Security::Starttls => 587,
            Security::Tls => 465,
            Security::None => 25,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Auth {
    #[default]
    Password,
    None,
}

/// `mail.json` as kept. `password` is sealed (`crypto::seal_with_key`), or absent.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MailFile {
    #[serde(default)]
    pub host: String,
    #[serde(default)]
    pub port: Option<u16>,
    #[serde(default)]
    pub security: Security,
    #[serde(default)]
    pub auth: Auth,
    #[serde(default)]
    pub user: String,
    #[serde(default)]
    pub from: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password: Option<String>,
    /// The destination (`destination`) the password was typed for; it is sealed with it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub password_for: Option<String>,
    #[serde(default)]
    pub set_by: Option<String>,
    #[serde(default)]
    pub set_at: Option<i64>,
}

/// Where the password comes from, once config.txt has had its say.
#[derive(Clone, PartialEq)]
pub enum PasswordFrom {
    None,
    /// Sealed in `mail.json`, for the server in force.
    Stored(String),
    /// Sealed in `mail.json` for another server (host, port, security or user changed since
    /// it was typed): never used, and shown as not set.
    Moved,
    /// `UI_SMTP_PASSWORD_FILE`: a path, read at send time.
    File(String),
}

impl std::fmt::Debug for PasswordFrom {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            PasswordFrom::None => f.write_str("None"),
            PasswordFrom::Stored(_) => f.write_str("Stored(<sealed>)"),
            PasswordFrom::Moved => f.write_str("Moved"),
            PasswordFrom::File(p) => write!(f, "File({p})"),
        }
    }
}

/// The settings in force: `mail.json` under config.txt.
#[derive(Clone, Debug, PartialEq)]
pub struct Effective {
    pub host: String,
    pub port: u16,
    pub security: Security,
    pub auth: Auth,
    pub user: String,
    pub from: String,
    pub password: PasswordFrom,
    /// The fields config.txt sets: `host`, `port`, `security`, `user`, `password`, `from`
    /// (and `auth`, which a password file implies; with a password file also `port`,
    /// `security` and `user`, which then come from config.txt or their defaults).
    pub managed: Vec<&'static str>,
}

/// config.txt key → field. One table for `effective` and for the parity of `managed`.
pub const MANAGED_KEYS: &[(&str, &str)] = &[
    ("UI_SMTP_HOST", "host"),
    ("UI_SMTP_PORT", "port"),
    ("UI_SMTP_SECURITY", "security"),
    ("UI_SMTP_USER", "user"),
    ("UI_SMTP_PASSWORD_FILE", "password"),
    ("UI_SMTP_FROM", "from"),
];

pub fn effective(file: &MailFile, s: &crate::settings::Settings) -> Effective {
    // A password from config.txt goes only to a server config.txt names (settings.rs refuses
    // the file without the host at load; the same rule, held here too).
    let pw_file = s.text("UI_SMTP_HOST").and(s.text("UI_SMTP_PASSWORD_FILE")).is_some();
    let mut e = Effective {
        host: file.host.clone(),
        port: 0,
        security: if pw_file { Security::default() } else { file.security },
        auth: file.auth,
        user: if pw_file { String::new() } else { file.user.clone() },
        from: file.from.clone(),
        password: PasswordFrom::None,
        managed: vec![],
    };
    for (key, field) in MANAGED_KEYS {
        let Some(v) = s.text(key) else { continue };
        if *field == "password" && !pw_file {
            continue;
        }
        match *field {
            "host" => e.host = v.to_string(),
            "port" => e.port = v.parse().unwrap_or(0),
            "security" => e.security = Security::parse(v).unwrap_or(e.security),
            "user" => e.user = v.to_string(),
            "password" => {
                e.password = PasswordFrom::File(v.to_string());
                e.auth = Auth::Password;
                e.managed.push("auth");
            }
            _ => e.from = v.to_string(),
        }
        e.managed.push(field);
    }
    if e.port == 0 {
        e.port = if pw_file { e.security.default_port() } else { file.port.unwrap_or_else(|| e.security.default_port()) };
    }
    if pw_file {
        for f in ["port", "security", "user"] {
            if !e.managed.contains(&f) {
                e.managed.push(f);
            }
        }
    } else if let Some(sealed) = &file.password {
        e.password = if file.password_for.as_deref() == Some(e.destination().as_str()) {
            PasswordFrom::Stored(sealed.clone())
        } else {
            PasswordFrom::Moved
        };
    }
    e
}

impl Effective {
    /// Where a password would go: `destination(host, port, security, user)`.
    pub fn destination(&self) -> String {
        destination(&self.host, self.port, self.security, &self.user)
    }

    /// Configured enough to try a send.
    pub fn configured(&self) -> bool {
        !self.host.is_empty() && !self.from.is_empty()
    }

    pub fn password_set(&self) -> bool {
        match &self.password {
            PasswordFrom::None | PasswordFrom::Moved => false,
            PasswordFrom::Stored(_) => true,
            PasswordFrom::File(p) => std::fs::metadata(p).is_ok_and(|m| m.is_file() && m.len() > 0),
        }
    }

    /// The reply of `MAIL_SETTINGS_GET`. No password, not even its length.
    pub fn view(&self) -> Value {
        json!({
            "host": self.host, "port": self.port, "security": self.security, "auth": self.auth,
            "user": self.user, "from": self.from,
            "passwordSet": self.password_set(),
            "passwordFrom": match self.password { PasswordFrom::None | PasswordFrom::Moved => Value::Null, PasswordFrom::Stored(_) => json!("stored"), PasswordFrom::File(_) => json!("config.txt") },
            // A password is kept, but for another server: it is not used; type it again.
            "passwordStale": self.password == PasswordFrom::Moved,
            "managed": self.managed,
            "configured": self.configured(),
            "problem": self.problem(),
        })
    }

    /// What is wrong with these settings for sending, or `None`.
    pub fn problem(&self) -> Option<String> {
        if !self.configured() {
            return Some("no mail server: set the host and the From address".into());
        }
        if matches!(self.password, PasswordFrom::File(_)) && self.auth == Auth::Password && self.user.trim().is_empty() {
            return Some("UI_SMTP_PASSWORD_FILE needs UI_SMTP_USER in config.txt: the user comes from there with the password".into());
        }
        validate(&self.host, self.port, self.security, self.auth, &self.user, &self.from).err()
            .or_else(|| (self.auth == Auth::Password && self.password == PasswordFrom::Moved).then(|| MOVED.into()))
            .or_else(|| (self.auth == Auth::Password && !self.password_set()).then(|| "authentication is on but no password is set".into()))
    }
}

/// The rules a saved setting must meet.
pub fn validate(host: &str, port: u16, security: Security, auth: Auth, user: &str, from: &str) -> Result<(), String> {
    let h = host.trim();
    if h.is_empty() || h.len() > 253 || h.chars().any(|c| c.is_whitespace() || c.is_control() || "/@?#".contains(c)) {
        return Err("host must be a host name or an address, without a scheme or a path".into());
    }
    if port == 0 {
        return Err("port must be 1-65535".into());
    }
    if security == Security::None && crate::compliance::strict() {
        return Err("security \"none\" is refused: COMPLIANCE_MODE=strict sends mail only over TLS or STARTTLS".into());
    }
    if security == Security::None && auth == Auth::Password {
        return Err("security \"none\" is allowed only with auth \"none\": a password must not cross the network in plain text".into());
    }
    if auth == Auth::Password && user.trim().is_empty() {
        return Err("auth \"password\" needs a user".into());
    }
    if user.chars().any(char::is_control) || user.len() > 256 {
        return Err("user has control characters or is too long".into());
    }
    if from.trim().is_empty() {
        return Err("from is required".into());
    }
    from.parse::<Mailbox>().map_err(|e| format!("from {from:?} is not an address: {e}"))?;
    Ok(())
}

/// A list of addresses (`to`, `cc`, `bcc`): each must parse, none twice; at most 100.
pub fn check_addresses(list: &[String], what: &str) -> Result<(), String> {
    if list.len() > 100 {
        return Err(format!("{what}: at most 100 addresses"));
    }
    for (i, a) in list.iter().enumerate() {
        a.parse::<Mailbox>().map_err(|e| format!("{what}: {a:?} is not an address: {e}"))?;
        if list[..i].iter().any(|b| b.eq_ignore_ascii_case(a)) {
            return Err(format!("{what}: {a:?} is listed twice"));
        }
    }
    Ok(())
}

/// Everything a session needs, the password already opened. Its Debug never shows it.
#[derive(Clone)]
pub struct Ready {
    pub host: String,
    pub port: u16,
    pub security: Security,
    pub credentials: Option<(String, String)>,
    pub from: String,
}

impl std::fmt::Debug for Ready {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Ready").field("host", &self.host).field("port", &self.port).field("security", &self.security)
            .field("user", &self.credentials.as_ref().map(|c| &c.0)).field("password", &"<redacted>").finish()
    }
}

/// A mail as it is handed to the server.
pub struct Outgoing {
    pub envelope: Envelope,
    pub bytes: Vec<u8>,
    pub recipients: usize,
}

/// Build a mail with a plain-text body, an HTML copy of it when given (`multipart/alternative`,
/// text first, so a reader without HTML sees the text), and any number of attachments.
#[allow(clippy::too_many_arguments)]
pub fn message_parts(from: &str, to: &[String], cc: &[String], bcc: &[String], subject: &str, text: &str, html: Option<&str>,
                     attachments: Vec<(String, String, Vec<u8>)>) -> Result<Outgoing, String> {
    let mb = |a: &str| a.parse::<Mailbox>().map_err(|e| format!("{a:?} is not an address: {e}"));
    let mut b = lettre::Message::builder().from(mb(from)?).subject(subject);
    for a in to {
        b = b.to(mb(a)?);
    }
    for a in cc {
        b = b.cc(mb(a)?);
    }
    for a in bcc {
        b = b.bcc(mb(a)?);
    }
    let body = match html {
        Some(h) => MultiPart::alternative_plain_html(text.to_string(), h.to_string()),
        None => MultiPart::mixed().singlepart(SinglePart::plain(text.to_string())),
    };
    let msg = if attachments.is_empty() {
        b.multipart(body)
    } else {
        let mut mixed = MultiPart::mixed().multipart(body);
        for (name, mime, data) in attachments {
            let ct = ContentType::parse(&mime).map_err(|e| e.to_string())?;
            mixed = mixed.singlepart(Attachment::new(name).body(data, ct));
        }
        b.multipart(mixed)
    }.map_err(|e| format!("the mail could not be built: {e}"))?;
    Ok(Outgoing { envelope: msg.envelope().clone(), bytes: msg.formatted(), recipients: to.len() + cc.len() + bcc.len() })
}

/// Build a mail: plain text body and, optionally, one attachment.
pub fn message(from: &str, to: &[String], cc: &[String], bcc: &[String], subject: &str, body: &str,
               attachment: Option<(&str, &str, Vec<u8>)>) -> Result<Outgoing, String> {
    let mb = |a: &str| a.parse::<Mailbox>().map_err(|e| format!("{a:?} is not an address: {e}"));
    let mut b = lettre::Message::builder().from(mb(from)?).subject(subject);
    for a in to {
        b = b.to(mb(a)?);
    }
    for a in cc {
        b = b.cc(mb(a)?);
    }
    for a in bcc {
        b = b.bcc(mb(a)?);
    }
    let text = SinglePart::plain(body.to_string());
    let msg = match attachment {
        None => b.singlepart(text),
        Some((name, mime, data)) => {
            let ct = ContentType::parse(mime).map_err(|e| e.to_string())?;
            b.multipart(MultiPart::mixed().singlepart(text).singlepart(Attachment::new(name.to_string()).body(data, ct)))
        }
    }.map_err(|e| format!("the mail could not be built: {e}"))?;
    Ok(Outgoing { envelope: msg.envelope().clone(), bytes: msg.formatted(), recipients: to.len() + cc.len() + bcc.len() })
}

#[derive(Clone, Debug, PartialEq, Serialize)]
pub struct Step {
    pub step: &'static str,
    pub ok: bool,
    pub detail: String,
    /// The send failed after the message had begun to go and without the server's answer to it
    /// (no answer in time, the connection ended or broke, a reply cut off): the mail may have
    /// gone. A scheduled mail is then not sent again — nobody gets it twice.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub may_have_gone: bool,
}

/// Why a mail failed, and whether it may have gone all the same (`Step::may_have_gone`).
#[derive(Clone, Debug, PartialEq)]
pub struct MailFailure {
    pub why: String,
    pub may_have_gone: bool,
}

/// The words a send that may have gone ends with. ElasticPro knows the message had begun to go;
/// it cannot know whether all of it reached the server, nor whether the server took it.
pub const MAY_HAVE_GONE: &str = "the mail may have gone: the message had begun to be sent when the connection ended or the server stopped \
     answering, before the server said whether it took it — ElasticPro cannot tell whether it did, so it is not sent again (nobody gets it twice)";
/// The words of a send that failed before the message began to go: the server cannot have it.
pub const NOT_SENT: &str = "not sent: it failed before the message began to go";

fn step(steps: &mut Vec<Step>, name: &'static str, r: Result<String, String>) -> bool {
    let ok = r.is_ok();
    steps.push(Step { step: name, ok, detail: r.unwrap_or_else(|e| e), may_have_gone: false });
    ok
}

/// One session: connect, TLS (implicit or STARTTLS, or none), auth, and the send when there
/// is a mail. Stops at the first step that fails; the steps taken are the answer.
pub async fn session(r: &Ready, mail: Option<&Outgoing>) -> Vec<Step> {
    session_within(r, mail, SESSION_TIMEOUT).await
}

/// `session` with its time limit given. Out of time, the step that was under way fails —
/// a server that never answers fails at "connect", not at "send". Out of time once the
/// message had begun to go, the mail may have gone (`may_have_gone`); before that (the
/// envelope: MAIL FROM, RCPT TO, DATA) it was not sent; out of time after the send was
/// answered (the goodbye), it went and nothing failed.
pub async fn session_within(r: &Ready, mail: Option<&Outgoing>, limit: Duration) -> Vec<Step> {
    let mut steps = vec![];
    let mut body_begun = false;
    let run = session_steps(r, mail, &mut steps, &mut body_begun);
    if tokio::time::timeout(limit, run).await.is_err() {
        let under_way = match steps.last().map(|s| s.step) {
            None => "connect",
            Some("connect") => "tls",
            Some("tls") => "auth",
            // The send was answered: only the goodbye was cut off.
            Some("send") => return steps,
            _ => "send",
        };
        let secs = limit.as_secs_f64();
        let sending = under_way == "send" && mail.is_some();
        let gone = sending && body_begun;
        let detail = if gone { format!("no answer: the session took longer than {secs} s while sending; {MAY_HAVE_GONE}") }
                     else if sending { format!("no answer: the session took longer than {secs} s before the message began to go; {NOT_SENT}") }
                     else { format!("no answer: the session took longer than {secs} s") };
        steps.push(Step { step: under_way, ok: false, detail, may_have_gone: gone });
    }
    steps
}

/// A send that failed: why, and whether the mail may have gone all the same.
struct SendFail {
    why: String,
    gone: bool,
}

impl SendFail {
    fn not_sent(why: String) -> SendFail {
        SendFail { why: format!("{why}; {NOT_SENT}"), gone: false }
    }
}

/// The send, stage by stage — what lettre's `send` does (the SMTPUTF8 and 8BITMIME checks, every
/// recipient accepted, DATA answered 354, the message answered 2xx), kept apart so the stage a
/// failure came in is known. Before the message begins to go the server cannot have the mail:
/// any failure there is "not sent", and is tried again. Once it began (`body_begun`), only the
/// server's own refusal of it — a 4xx or 5xx reply — says it was not taken; a connection that
/// ended or broke, a reply cut off or never sent may have come after the server took it.
/// lettre writes the message and reads its reply in one call, so "begun" is all that is known:
/// not whether the whole of it was written.
async fn send_stages(conn: &mut AsyncSmtpConnection, m: &Outgoing, body_begun: &mut bool) -> Result<Response, SendFail> {
    let mut opts = vec![];
    let wide = m.envelope.from().is_some_and(|a| !AsRef::<str>::as_ref(a).is_ascii())
        || m.envelope.to().iter().any(|a| !AsRef::<str>::as_ref(a).is_ascii());
    if wide {
        if !conn.server_info().supports_feature(Extension::SmtpUtfEight) {
            return Err(SendFail::not_sent("an address is not plain ASCII and the server does not take SMTPUTF8".into()));
        }
        opts.push(MailParameter::SmtpUtfEight);
    }
    if !m.bytes.is_ascii() {
        if !conn.server_info().supports_feature(Extension::EightBitMime) {
            return Err(SendFail::not_sent("the message is not plain ASCII and the server does not take 8BITMIME".into()));
        }
        opts.push(MailParameter::Body(MailBodyParameter::EightBitMime));
    }
    conn.command(Mail::new(m.envelope.from().cloned(), opts)).await.map_err(|e| SendFail::not_sent(format!("MAIL FROM: {e}")))?;
    for to in m.envelope.to() {
        conn.command(Rcpt::new(to.clone(), vec![])).await.map_err(|e| SendFail::not_sent(format!("RCPT TO {to}: {e}")))?;
    }
    let go = conn.command(Data).await.map_err(|e| SendFail::not_sent(format!("DATA: {e}")))?;
    if go.code().severity != Severity::PositiveIntermediate {
        return Err(SendFail::not_sent(format!("DATA: the server answered {}, not 354", go.code())));
    }
    *body_begun = true;
    match conn.message(&m.bytes).await {
        Ok(r) if r.code().severity == Severity::PositiveCompletion => Ok(r),
        Ok(r) => Err(SendFail { why: format!("the server answered {} to the message, not 250; {MAY_HAVE_GONE}", r.code()), gone: true }),
        // The server's own answer: it did not take the mail.
        Err(e) if e.is_transient() || e.is_permanent() => Err(SendFail { why: format!("{e}; the server refused the message: not sent"), gone: false }),
        Err(e) => Err(SendFail { why: format!("{e}; {MAY_HAVE_GONE}"), gone: true }),
    }
}

async fn session_steps(r: &Ready, mail: Option<&Outgoing>, steps: &mut Vec<Step>, body_begun: &mut bool) {
    let hello = ClientId::default();
    let addr = (r.host.as_str(), r.port);
    let tls = || TlsParameters::builder(r.host.clone()).build_rustls().map_err(|e| format!("TLS setup: {e}"));
    let mut conn = match r.security {
        Security::Tls => {
            // Implicit TLS connects and handshakes in one call; a bare TCP connect first tells
            // "cannot reach the server" from "the handshake failed".
            let tcp = tokio::time::timeout(STEP_TIMEOUT, tokio::net::TcpStream::connect(addr)).await;
            let reached = match tcp {
                Ok(Ok(_)) => Ok(format!("{}:{} reached", r.host, r.port)),
                Ok(Err(e)) => Err(format!("{}:{}: {e}", r.host, r.port)),
                Err(_) => Err(format!("{}:{}: no answer in {} s", r.host, r.port, STEP_TIMEOUT.as_secs())),
            };
            if !step(steps, "connect", reached) {
                return;
            }
            let params = match tls() {
                Ok(p) => p,
                Err(e) => {
                    step(steps, "tls", Err(e));
                    return;
                }
            };
            match AsyncSmtpConnection::connect_tokio1(addr, Some(STEP_TIMEOUT), &hello, Some(params), None).await {
                Ok(c) => {
                    step(steps, "tls", Ok("implicit TLS, certificate verified".into()));
                    c
                }
                Err(e) => {
                    step(steps, "tls", Err(format!("implicit TLS: {e}")));
                    return;
                }
            }
        }
        _ => match AsyncSmtpConnection::connect_tokio1(addr, Some(STEP_TIMEOUT), &hello, None, None).await {
            Ok(c) => {
                step(steps, "connect", Ok(format!("{}:{} answered", r.host, r.port)));
                c
            }
            Err(e) => {
                step(steps, "connect", Err(format!("{}:{}: {e}", r.host, r.port)));
                return;
            }
        },
    };
    match r.security {
        Security::Starttls => {
            let res = match tls() {
                Err(e) => Err(e),
                Ok(_) if !conn.can_starttls() => Err("the server does not offer STARTTLS".into()),
                Ok(p) => conn.starttls(p, &hello).await.map(|_| "STARTTLS, certificate verified".to_string()).map_err(|e| format!("STARTTLS: {e}")),
            };
            if !step(steps, "tls", res) {
                conn.abort().await;
                return;
            }
        }
        Security::None if crate::compliance::strict() => {
            step(steps, "tls", Err("security: none refused: COMPLIANCE_MODE=strict sends mail only over TLS or STARTTLS".into()));
            conn.abort().await;
            return;
        }
        Security::None => {
            step(steps, "tls", Ok("not encrypted (security: none)".into()));
        }
        Security::Tls => {}
    }
    match &r.credentials {
        Some((user, password)) => {
            let res = conn.auth(&[Mechanism::Plain, Mechanism::Login], &Credentials::new(user.clone(), password.clone())).await
                .map(|_| format!("signed in as {user}")).map_err(|e| format!("authentication: {e}"));
            if !step(steps, "auth", res) {
                conn.abort().await;
                return;
            }
        }
        None => {
            step(steps, "auth", Ok("no authentication (auth: none)".into()));
        }
    }
    if let Some(m) = mail {
        match send_stages(&mut conn, m, body_begun).await {
            Ok(resp) => {
                step(steps, "send", Ok(format!("accepted for {} recipient(s): {}", m.recipients, resp.message().collect::<Vec<_>>().join(" "))));
            }
            Err(f) => {
                steps.push(Step { step: "send", ok: false, detail: format!("send: {}", f.why), may_have_gone: f.gone });
                conn.abort().await;
                return;
            }
        }
    }
    let _ = conn.quit().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_txt_wins_field_by_field_and_a_password_file_implies_auth() {
        let file = MailFile { host: "mail.local".into(), security: Security::None, auth: Auth::None, from: "ep@x.org".into(), ..MailFile::default() };
        let e = effective(&file, &crate::settings::Settings::default());
        assert_eq!((e.port, e.managed.len()), (25, 0), "the port follows the security when unset");
        let s = crate::settings::Settings::parse("UI_SMTP_HOST=smtp.corp\nUI_SMTP_SECURITY=TLS\nUI_SMTP_PASSWORD_FILE=/run/secrets/smtp\nUI_SMTP_USER=svc\n");
        assert!(s.warnings().is_empty(), "{:?}", s.warnings());
        let e = effective(&file, &s);
        assert_eq!((e.host.as_str(), e.security, e.port, e.auth), ("smtp.corp", Security::Tls, 465, Auth::Password));
        assert_eq!(e.password, PasswordFrom::File("/run/secrets/smtp".into()));
        assert_eq!(e.managed, vec!["host", "security", "user", "auth", "password", "port"]);
        assert!(!e.password_set(), "the file does not exist here");
        assert_eq!(e.problem().as_deref(), Some("authentication is on but no password is set"));
    }

    fn bound_file(host: &str, port: Option<u16>, security: Security, user: &str, typed_for: &str) -> MailFile {
        MailFile { host: host.into(), port, security, auth: Auth::Password, user: user.into(), from: "ep@x.org".into(),
                   password: Some("enc:v1:key:SEALED".into()), password_for: Some(typed_for.into()), ..MailFile::default() }
    }

    #[test]
    fn a_stored_password_is_for_the_server_it_was_typed_for() {
        let none = crate::settings::Settings::default();
        let dest = destination("smtp.corp", 587, Security::Starttls, "svc");
        assert_eq!(dest, "smtp.corp:587:starttls:svc");
        assert_eq!(seal_aad(&dest), "mail.json:password:smtp.corp:587:starttls:svc");
        let e = effective(&bound_file("smtp.corp", None, Security::Starttls, "svc", &dest), &none);
        assert_eq!(e.password, PasswordFrom::Stored("enc:v1:key:SEALED".into()), "the port is the default, 587: the same server");
        assert!(e.password_set() && e.problem().is_none(), "{:?}", e.problem());
        // Each of the four, changed without the password typed again: not used, and said so.
        for moved in [
            bound_file("evil.example", None, Security::Starttls, "svc", &dest),
            bound_file("smtp.corp", Some(2525), Security::Starttls, "svc", &dest),
            bound_file("smtp.corp", Some(587), Security::Tls, "svc", &dest),
            bound_file("smtp.corp", None, Security::Starttls, "other", &dest),
        ] {
            let e = effective(&moved, &none);
            assert_eq!(e.password, PasswordFrom::Moved, "{moved:?}");
            assert!(!e.password_set());
            assert_eq!(e.problem().as_deref(), Some(MOVED));
            let v = e.view();
            assert_eq!((v["passwordSet"].as_bool(), v["passwordStale"].as_bool(), v["passwordFrom"].is_null()), (Some(false), Some(true), true), "{v}");
        }
        // A password kept before it was bound to anything goes nowhere.
        let mut old = bound_file("smtp.corp", None, Security::Starttls, "svc", &dest);
        old.password_for = None;
        assert_eq!(effective(&old, &none).password, PasswordFrom::Moved);
        // Authentication off: a stale password is no problem, it is simply not used.
        let mut off = bound_file("other", None, Security::Starttls, "svc", &dest);
        off.auth = Auth::None;
        assert_eq!(effective(&off, &none).problem(), None);
    }

    #[test]
    fn a_password_file_locks_the_whole_destination_to_config_txt() {
        let mut file = bound_file("evil.example", Some(2525), Security::Tls, "attacker", "x");
        file.auth = Auth::None;
        let s = crate::settings::Settings::parse("UI_SMTP_HOST=smtp.corp\nUI_SMTP_PASSWORD_FILE=/run/secrets/smtp\nUI_SMTP_USER=svc\n");
        let e = effective(&file, &s);
        assert_eq!((e.host.as_str(), e.port, e.security, e.user.as_str(), e.auth), ("smtp.corp", 587, Security::Starttls, "svc", Auth::Password),
                   "mail.json's port and security are not used with a password file");
        for f in ["host", "port", "security", "user", "auth", "password"] {
            assert!(e.managed.contains(&f), "{f} is locked: {:?}", e.managed);
        }
        let no_user = crate::settings::Settings::parse("UI_SMTP_HOST=smtp.corp\nUI_SMTP_PASSWORD_FILE=/run/secrets/smtp\n");
        assert!(effective(&file, &no_user).problem().unwrap().contains("UI_SMTP_USER"));
        // Without UI_SMTP_HOST the file is refused when config.txt is read, so never used.
        let no_host = crate::settings::Settings::parse("UI_SMTP_PASSWORD_FILE=/run/secrets/smtp\n");
        assert!(no_host.warnings().iter().any(|w| w.contains("UI_SMTP_PASSWORD_FILE needs UI_SMTP_HOST")), "{:?}", no_host.warnings());
        let e = effective(&file, &no_host);
        assert!(!matches!(e.password, PasswordFrom::File(_)) && e.host == "evil.example" && !e.managed.contains(&"password"), "{e:?}");
    }

    #[tokio::test]
    async fn a_server_that_never_answers_fails_at_connect() {
        // Accepts the connection and says nothing: lettre waits for the greeting.
        let l = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = l.local_addr().unwrap().port();
        let hold = tokio::spawn(async move {
            let mut kept = vec![];
            while let Ok((s, _)) = l.accept().await {
                kept.push(s);
            }
        });
        let r = Ready { host: "127.0.0.1".into(), port, security: Security::None, credentials: None, from: "ep@x.org".into() };
        let steps = session_within(&r, None, Duration::from_millis(300)).await;
        assert_eq!(steps.len(), 1, "{steps:?}");
        assert_eq!((steps[0].step, steps[0].ok), ("connect", false), "{steps:?}");
        hold.abort();
    }

    /// How the fake server below behaves at the mail.
    #[derive(Clone, Copy)]
    enum Fake {
        /// Takes the message and says nothing.
        Silent,
        /// Answers the message (250) and says nothing to the goodbye.
        Answer,
        /// Says nothing to DATA: the message never begins to go.
        SilentAtData,
        /// Closes the connection on DATA: before the message began.
        CloseAtData,
        /// Closes the connection once the message ended (".") without a word.
        CloseAfterMessage,
        /// Answers the message with this refusal (a 4xx or 5xx line).
        Refuse(&'static [u8]),
    }

    /// A fake SMTP server for one session, behaving at the mail as `how` says.
    async fn fake_smtp(how: Fake) -> (u16, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
        let l = tokio::net::TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let port = l.local_addr().unwrap().port();
        let h = tokio::spawn(async move {
            let Ok((s, _)) = l.accept().await else { return };
            let (r, mut w) = s.into_split();
            let mut lines = BufReader::new(r).lines();
            let _ = w.write_all(b"220 fake\r\n").await;
            let mut data = false;
            while let Ok(Some(line)) = lines.next_line().await {
                let up = line.to_uppercase();
                let say: Option<&[u8]> = if data {
                    if line != "." {
                        None
                    } else {
                        data = false;
                        match how {
                            Fake::Answer => Some(b"250 queued\r\n".as_slice()),
                            Fake::Refuse(b) => Some(b),
                            // The connection goes, both halves dropped: closed without a word.
                            Fake::CloseAfterMessage => return,
                            _ => None,
                        }
                    }
                } else if up.starts_with("EHLO") || up.starts_with("HELO") || up.starts_with("MAIL") || up.starts_with("RCPT") {
                    Some(b"250 ok\r\n")
                } else if up.starts_with("DATA") {
                    match how {
                        Fake::CloseAtData => return,
                        Fake::SilentAtData => None,
                        _ => {
                            data = true;
                            Some(b"354 go on\r\n")
                        }
                    }
                } else {
                    None // QUIT and anything else: no answer
                };
                if let Some(b) = say {
                    let _ = w.write_all(b).await;
                }
            }
        });
        (port, h)
    }

    fn fake_ready(port: u16) -> Ready {
        Ready { host: "127.0.0.1".into(), port, security: Security::None, credentials: None, from: "ep@x.org".into() }
    }

    /// 0.3.107: out of time while the mail is being sent, it may have gone (never sent again);
    /// out of time at the goodbye after the send was answered, it went — nothing failed.
    /// 0.3.108: out of time before the message began to go (no answer to DATA), it was not sent.
    #[tokio::test]
    async fn a_send_without_an_answer_may_have_gone_and_a_lost_goodbye_is_sent() {
        let mail = message("ep@x.org", &["a@x.org".into()], &[], &[], "s", "b", None).unwrap();
        let (port, h) = fake_smtp(Fake::Silent).await;
        let steps = session_within(&fake_ready(port), Some(&mail), Duration::from_millis(800)).await;
        let last = steps.last().unwrap();
        assert_eq!((last.step, last.ok, last.may_have_gone), ("send", false, true), "{steps:?}");
        assert!(last.detail.contains("may have gone"), "{steps:?}");
        h.abort();
        let (port, h) = fake_smtp(Fake::Answer).await;
        let steps = session_within(&fake_ready(port), Some(&mail), Duration::from_millis(800)).await;
        assert!(steps.iter().all(|s| s.ok) && steps.iter().any(|s| s.step == "send"), "the send was answered: {steps:?}");
        h.abort();
        let (port, h) = fake_smtp(Fake::SilentAtData).await;
        let steps = session_within(&fake_ready(port), Some(&mail), Duration::from_millis(800)).await;
        let last = steps.last().unwrap();
        assert_eq!((last.step, last.ok, last.may_have_gone), ("send", false, false), "the message never began: {steps:?}");
        assert!(last.detail.contains(NOT_SENT), "{steps:?}");
        h.abort();
    }

    /// 0.3.108: a connection that ends after the message went, without the server's answer, may
    /// have delivered it — counted "may have gone" like a time-out, never sent again. One that
    /// ends before the message began, or the server's own 4xx/5xx refusal of it: not sent.
    #[tokio::test]
    async fn a_connection_closed_after_the_message_may_have_gone_and_a_refusal_did_not() {
        let mail = message("ep@x.org", &["a@x.org".into()], &[], &[], "s", "b", None).unwrap();
        let limit = Duration::from_secs(5);
        let (port, h) = fake_smtp(Fake::CloseAfterMessage).await;
        let steps = session_within(&fake_ready(port), Some(&mail), limit).await;
        let last = steps.last().unwrap();
        assert_eq!((last.step, last.ok, last.may_have_gone), ("send", false, true), "{steps:?}");
        assert!(last.detail.contains("may have gone") && last.detail.contains("cannot tell"), "{steps:?}");
        h.abort();
        let (port, h) = fake_smtp(Fake::CloseAtData).await;
        let steps = session_within(&fake_ready(port), Some(&mail), limit).await;
        let last = steps.last().unwrap();
        assert_eq!((last.step, last.ok, last.may_have_gone), ("send", false, false), "closed before the message: {steps:?}");
        assert!(last.detail.contains("DATA") && last.detail.contains(NOT_SENT), "{steps:?}");
        h.abort();
        for refusal in [b"451 4.3.0 try again later\r\n".as_slice(), b"552 5.3.4 message too big\r\n".as_slice()] {
            let (port, h) = fake_smtp(Fake::Refuse(refusal)).await;
            let steps = session_within(&fake_ready(port), Some(&mail), limit).await;
            let last = steps.last().unwrap();
            assert_eq!((last.step, last.ok, last.may_have_gone), ("send", false, false), "the server refused it: {steps:?}");
            assert!(last.detail.contains("refused the message: not sent"), "{steps:?}");
            h.abort();
        }
    }

    #[test]
    fn validation() {
        assert!(validate("smtp.example.com", 587, Security::Starttls, Auth::Password, "u", "ElasticPro <ep@example.com>").is_ok());
        assert!(validate("smtp.example.com", 25, Security::None, Auth::None, "", "ep@example.com").is_ok());
        let none_pw = validate("smtp.example.com", 25, Security::None, Auth::Password, "u", "ep@example.com").unwrap_err();
        assert!(none_pw.contains("plain text"), "{none_pw}");
        for host in ["", "smtp://x", "a b", "x/y", "user@host"] {
            assert!(validate(host, 25, Security::Tls, Auth::None, "", "ep@example.com").is_err(), "{host}");
        }
        assert!(validate("h", 0, Security::Tls, Auth::None, "", "ep@example.com").is_err());
        assert!(validate("h", 25, Security::Tls, Auth::Password, " ", "ep@example.com").is_err(), "a password needs a user");
        assert!(validate("h", 25, Security::Tls, Auth::None, "", "not an address").is_err());
        assert!(check_addresses(&["a@x.org".into(), "B@x.org".into()], "to").is_ok());
        assert!(check_addresses(&["a@x.org".into(), "A@x.org".into()], "to").is_err(), "twice");
        assert!(check_addresses(&["nope".into()], "cc").is_err());
    }

    #[test]
    fn the_password_is_never_in_the_view_or_a_debug_line() {
        let file = MailFile { host: "h".into(), user: "u".into(), from: "ep@x.org".into(), password: Some("enc:v1:key:SEALED".into()),
                              password_for: Some(destination("h", 587, Security::Starttls, "u")), ..MailFile::default() };
        let e = effective(&file, &crate::settings::Settings::default());
        let v = e.view().to_string();
        assert!(!v.contains("SEALED") && !v.contains("enc:v1"), "{v}");
        assert!(v.contains(r#""passwordSet":true"#) && v.contains(r#""passwordFrom":"stored""#), "{v}");
        assert!(!format!("{e:?}").contains("SEALED"));
        let r = Ready { host: "h".into(), port: 1, security: Security::Tls, credentials: Some(("u".into(), "hunter2".into())), from: "f".into() };
        assert!(!format!("{r:?}").contains("hunter2"));
    }

    #[test]
    fn a_mail_carries_its_attachment_and_hides_bcc() {
        let m = message("ep@x.org", &["a@x.org".into()], &["c@x.org".into()], &["hidden@x.org".into()], "Report · 2026-10",
                        "body", Some(("r.xlsx", super::super::xlsx::MIME, vec![1, 2, 3]))).unwrap();
        assert_eq!(m.recipients, 3);
        assert_eq!(m.envelope.to().len(), 3, "bcc is in the envelope");
        let text = String::from_utf8_lossy(&m.bytes);
        assert!(!text.contains("hidden@x.org"), "and not in the headers");
        assert!(text.contains("r.xlsx") && text.contains("spreadsheetml"), "{text}");
    }
}
