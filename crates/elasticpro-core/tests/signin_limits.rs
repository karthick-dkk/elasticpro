//! Sign-in limits through the real message API (0.3.113): the per-address sign-in budget,
//! sessions that end, tokens that end, and the fenced password a non-administrator may set.

mod support;

use elasticpro_core::auth::{Edition, FirstSeed, SessionLimits, DEFAULT_PASSWORD, LOGIN_PER_MIN, TOKEN_DEFAULT_DAYS};
use elasticpro_core::fleet::events::Reauth;
use elasticpro_core::Core;
use serde_json::{json, Value};
use std::net::IpAddr;
use std::sync::Arc;
use support::TempDir;

const PASSWORD: &str = "correct-horse-battery";

fn core(dir: &TempDir) -> Arc<Core> {
    Core::new_with_rounds(Some(dir.0.clone()), Edition::Hosted, 1)
}

async fn admin_session(c: &Arc<Core>) -> String {
    let r = c.handle(json!({ "type": "LOGIN", "name": "Admin", "password": DEFAULT_PASSWORD })).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let s = r["session"].as_str().unwrap().to_string();
    let ch = c.handle(json!({ "type": "USER_SET_PASSWORD", "session": s, "name": "Admin", "current": DEFAULT_PASSWORD, "password": PASSWORD })).await;
    assert_eq!(ch["ok"], json!(true), "{ch}");
    s
}

async fn login_from(c: &Arc<Core>, name: &str, password: &str, ip: &str) -> Value {
    let src: IpAddr = ip.parse().unwrap();
    c.handle_as_from_at(json!({ "type": "LOGIN", "name": name, "password": password }), None, Reauth::None, Some(src)).await
}

fn now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

#[tokio::test]
async fn each_address_gets_a_sign_in_budget_and_past_it_no_password_is_checked() {
    let dir = TempDir::new("signin-budget");
    let c = core(&dir);
    admin_session(&c).await;
    for i in 0..LOGIN_PER_MIN {
        let r = login_from(&c, "nobody-at-all", "wrong-password-here", "203.0.113.7").await;
        assert_eq!(r["kind"], json!("bad_credentials"), "attempt {i}: {r}");
    }
    // Over budget: refused before the hash, the right password included.
    let r = login_from(&c, "Admin", PASSWORD, "203.0.113.7").await;
    assert_eq!((r["ok"].clone(), r["kind"].clone()), (json!(false), json!("rate_limited")), "{r}");
    // Another address has its own budget.
    let r = login_from(&c, "Admin", PASSWORD, "203.0.113.8").await;
    assert_eq!(r["ok"], json!(true), "{r}");
    // In-process callers (no address) are not counted.
    let r = c.handle(json!({ "type": "LOGIN", "name": "Admin", "password": PASSWORD })).await;
    assert_eq!(r["ok"], json!(true), "{r}");
}

#[tokio::test]
async fn an_ended_session_is_refused_and_the_cookie_lives_as_long_as_the_session() {
    let dir = TempDir::new("signin-ended");
    let c = core(&dir);
    let admin = admin_session(&c).await;
    assert_eq!(c.session_limits(), SessionLimits::default());
    assert_eq!(c.session_cookie_max_age(), 24 * 3600);
    let list = c.handle(json!({ "type": "USER_LIST", "session": admin })).await;
    assert_eq!(list["sessionLimits"]["idleHours"], json!(8), "{list}");
    assert_eq!(list["sessionLimits"]["maxHours"], json!(24), "{list}");
    assert_eq!(c.session_via(&admin).as_deref(), Some("password"));
    // A lifetime of zero: the session has ended by its next request.
    c.set_session_limits(SessionLimits { idle_secs: None, max_secs: 0 });
    let r = c.handle(json!({ "type": "USER_LIST", "session": admin })).await;
    assert_eq!(r["ok"], json!(false), "an ended session must not be honoured: {r}");
    assert!(c.caller_for_session(&admin).is_none());
    c.set_session_limits(SessionLimits::default());
    assert!(c.caller_for_session(&admin).is_none(), "and it was swept, not just hidden");
}

#[tokio::test]
async fn a_token_made_without_a_date_ends_in_ninety_days_and_none_is_made_forever() {
    let dir = TempDir::new("signin-tokens");
    let c = core(&dir);
    let admin = admin_session(&c).await;
    let r = c.handle(json!({ "type": "TOKEN_CREATE", "session": admin, "name": "plain", "role": "user" })).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let at = r["tokens"][0]["expiresAt"].as_u64().expect("an end date");
    let want = now() + u64::from(TOKEN_DEFAULT_DAYS) * 86_400;
    assert!(at.abs_diff(want) < 120, "{at} vs {want}");
    for bad in [json!(0), json!(366), json!("never"), json!(null)] {
        let r = c.handle(json!({ "type": "TOKEN_CREATE", "session": admin, "name": "x", "role": "user", "expiresDays": bad })).await;
        if bad.is_null() {
            assert_eq!(r["ok"], json!(true), "null is the default: {r}");
        } else {
            assert_eq!(r["kind"], json!("bad_request"), "{bad}: {r}");
        }
    }
    let r = c.handle(json!({ "type": "TOKEN_CREATE", "session": admin, "name": "year", "role": "user", "expiresDays": 365 })).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let list = c.handle(json!({ "type": "USER_LIST", "session": admin })).await;
    assert_eq!((list["tokenMaxDays"].clone(), list["tokenDefaultDays"].clone(), list["expiryWarnDays"].clone()),
               (json!(365), json!(90), json!(14)), "{list}");
}

#[tokio::test]
async fn a_new_password_must_meet_the_rules_and_a_user_may_set_only_their_own_fenced_one() {
    let dir = TempDir::new("signin-pw");
    let c = core(&dir);
    let admin = admin_session(&c).await;
    for weak in ["short-one", "elasticelastic", "Password123456", "qwertyuiopasdf"] {
        let r = c.handle(json!({ "type": "USER_ADD", "session": admin, "name": "bob", "password": weak, "role": "user" })).await;
        assert_eq!(r["ok"], json!(false), "{weak}: {r}");
    }
    let r = c.handle(json!({ "type": "USER_ADD", "session": admin, "name": "bob", "password": PASSWORD, "role": "user" })).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let bob = c.handle(json!({ "type": "LOGIN", "name": "bob", "password": PASSWORD })).await;
    let bob_s = bob["session"].as_str().unwrap().to_string();
    let bob_before = bob_s.clone();
    // Not fenced: a user may not use the administrator's password message, even on themselves.
    let r = c.handle(json!({ "type": "USER_SET_PASSWORD", "session": bob_s, "name": "bob", "password": "another-long-passphrase" })).await;
    assert_eq!(r["ok"], json!(false), "{r}");
    // Fenced (here written into the accounts file, as an aged password or the old default
    // would leave it): their own, yes; someone else's, never.
    drop(c);
    let path = dir.0.join("users.json");
    let mut file: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    let list = file.as_array_mut().or_else(|| file.get_mut("accounts").and_then(Value::as_array_mut)).expect("an account list");
    for a in list.iter_mut().filter(|a| a["name"] == json!("bob")) {
        a["must_change"] = json!(true);
    }
    std::fs::write(&path, serde_json::to_string(&file).unwrap()).unwrap();
    let c = core(&dir);
    // The session from before the account was fenced is fenced too: the account's flag now,
    // not the one the session was made with.
    let old = c.caller_for_session(&bob_before).expect("the earlier session survives the restart");
    assert!(old.must_change, "a session begun before the fence must be fenced");
    let bob = c.handle(json!({ "type": "LOGIN", "name": "bob", "password": PASSWORD })).await;
    assert_eq!((bob["ok"].clone(), bob["caller"]["mustChange"].clone()), (json!(true), json!(true)), "{bob}");
    let bob_s = bob["session"].as_str().unwrap().to_string();
    let other = c.handle(json!({ "type": "LOGIN", "name": "bob", "password": PASSWORD })).await["session"].as_str().unwrap().to_string();
    let r = c.handle(json!({ "type": "USER_SET_PASSWORD", "session": bob_s, "name": "Admin", "password": "another-long-passphrase", "current": PASSWORD })).await;
    assert_eq!(r["ok"], json!(false), "never someone else's: {r}");
    let r = c.handle(json!({ "type": "USER_SET_PASSWORD", "session": bob_s, "name": "bob", "password": "elasticelastic", "current": PASSWORD })).await;
    assert_eq!(r["ok"], json!(false), "the rules hold for one's own too: {r}");
    // The current password, every time: a session fenced after it began (here the one from
    // before) is no proof of who holds it.
    for current in [None, Some(""), Some("not-the-password")] {
        for s in [&bob_before, &bob_s] {
            let mut m = json!({ "type": "USER_SET_PASSWORD", "session": s, "name": "bob", "password": "another-long-passphrase" });
            if let Some(cur) = current {
                m["current"] = json!(cur);
            }
            let r = c.handle(m).await;
            assert_eq!(r["kind"], json!("bad_credentials"), "{current:?}: {r}");
        }
    }
    let r = c.handle(json!({ "type": "USER_SET_PASSWORD", "session": bob_s, "name": "bob", "password": "another-long-passphrase", "current": PASSWORD })).await;
    assert_eq!(r["ok"], json!(true), "their own fenced one, with the current password: {r}");
    // The session that made the change stays, unfenced; every other session of theirs ends —
    // it is not un-fenced by a change it did not make.
    let me = c.caller_for_session(&bob_s).expect("the changing session stays");
    assert!(!me.must_change);
    assert!(c.caller_for_session(&other).is_none(), "another fenced session ends");
    assert!(c.caller_for_session(&bob_before).is_none(), "and so does the one from before");
    let r = c.handle(json!({ "type": "USER_SET_PASSWORD", "session": bob_s, "name": "bob", "password": "and-yet-another-passphrase", "current": "another-long-passphrase" })).await;
    assert_eq!(r["ok"], json!(false), "once only: the fence is gone now: {r}");
}

#[tokio::test]
async fn an_admin_proves_their_own_current_password_but_resets_another_account_without_one() {
    let dir = TempDir::new("signin-admin-own");
    // A fenced administrator: the public default under the insecure opt-in.
    let c = Core::new_with_first_seed(Some(dir.0.clone()), Edition::Hosted, 1, FirstSeed::DefaultMustChange);
    let r = c.handle(json!({ "type": "LOGIN", "name": "Admin", "password": DEFAULT_PASSWORD })).await;
    assert_eq!(r["caller"]["mustChange"], json!(true), "{r}");
    let s = r["session"].as_str().unwrap().to_string();
    for current in [None, Some(""), Some("not-the-password")] {
        let mut m = json!({ "type": "USER_SET_PASSWORD", "session": s, "name": "Admin", "password": PASSWORD });
        if let Some(cur) = current {
            m["current"] = json!(cur);
        }
        let r = c.handle(m).await;
        assert_eq!(r["kind"], json!("bad_credentials"), "{current:?}: {r}");
    }
    let r = c.handle(json!({ "type": "USER_SET_PASSWORD", "session": s, "name": "Admin", "current": DEFAULT_PASSWORD, "password": PASSWORD })).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    // Somebody else's: an administrator's reset, no current password asked for.
    let r = c.handle(json!({ "type": "USER_ADD", "session": s, "name": "bob", "password": "bobs-first-passphrase", "role": "user" })).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let r = c.handle(json!({ "type": "USER_SET_PASSWORD", "session": s, "name": "bob", "password": "bobs-reset-passphrase" })).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let r = c.handle(json!({ "type": "LOGIN", "name": "bob", "password": "bobs-reset-passphrase" })).await;
    assert_eq!(r["ok"], json!(true), "{r}");
}
