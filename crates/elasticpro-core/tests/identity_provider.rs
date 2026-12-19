//! Single sign-on through an authenticating proxy (docs/OIDC.md), through a real core.
//!
//! One test in its own binary on purpose: the identity settings are read from the
//! environment when the core starts, and every other test in a shared binary would see them.

mod support;

use elasticpro_core::auth::{Edition, Role, DEFAULT_PASSWORD};
use elasticpro_core::fleet::events::{EventsOwner, Reauth};
use elasticpro_core::Core;
use serde_json::json;
use support::TempDir;

#[tokio::test]
async fn idp_people_get_accounts_with_mapped_roles_and_only_break_glass_admins_use_a_password() {
    std::env::set_var("ELASTICPRO_PROXY_AUTH_GROUPS_HEADER", "X-Auth-Groups");
    std::env::set_var("ELASTICPRO_PROXY_AUTH_ROLE_MAP", "ep-admins=admin, ep-ops=operator, ep-view=user");
    std::env::set_var("ELASTICPRO_PROXY_AUTH_DEFAULT_ROLE", "guest");
    std::env::set_var("ELASTICPRO_LOCAL_LOGIN", "break-glass-only");
    let dir = TempDir::new("idp");
    let c = Core::new_with_rounds(Some(dir.0.clone()), Edition::Hosted, 1);
    assert_eq!(c.proxy_groups_header().as_deref(), Some("x-auth-groups"));

    // Mapped: the highest group wins; unmapped: the default (guest here).
    let alice = c.caller_for_proxy_request("alice@corp", Some("ep-view, ep-ops")).expect("mapped");
    assert_eq!(alice.role, Role::Operator);
    let bob = c.caller_for_proxy_request("bob@corp", Some("marketing")).expect("default role");
    assert_eq!(bob.role, Role::Guest);
    let bob = c.caller_for_proxy_request("bob@corp", None).expect("no groups at all: still the default");
    assert_eq!(bob.role, Role::Guest);
    // Re-read every request: a group taken away takes the role with it.
    assert_eq!(c.caller_for_proxy_request("alice@corp", Some("ep-view")).unwrap().role, Role::User);
    // No groups (header absent or empty) is no groups: the default role, never the last one.
    assert_eq!(c.caller_for_proxy_request("alice@corp", Some("ep-ops")).unwrap().role, Role::Operator);
    assert_eq!(c.caller_for_proxy_request("alice@corp", None).unwrap().role, Role::Guest);
    assert_eq!(c.caller_for_proxy_request("alice@corp", Some("ep-ops")).unwrap().role, Role::Operator);
    assert_eq!(c.caller_for_proxy_request("alice@corp", Some("")).unwrap().role, Role::Guest);
    assert_eq!(c.caller_for_proxy_user("alice@corp").unwrap().role, Role::Guest, "the name-only re-check sees the same");
    // X-Auth-User carries the e-mail address, and the whole address is the account name: the
    // same address in another case (or with spaces around it) is the same one account; the same
    // local part at another domain is another person.
    let dana = c.caller_for_proxy_request("Dana.Smith@Example.com", Some("ep-view")).expect("an e-mail address");
    assert_eq!(dana.name, "Dana.Smith@Example.com");
    assert_eq!(c.caller_for_proxy_request("  dana.smith@example.COM ", Some("ep-view")).unwrap().name, dana.name, "one account, whatever the case");
    assert_eq!(c.caller_for_proxy_request("dana.smith@other.example", Some("ep-ops")).unwrap().role, Role::Operator);
    // A local account's name is never an IdP person's, whatever their groups.
    assert!(c.caller_for_proxy_request("Admin", Some("ep-admins")).is_none());
    assert!(c.caller_for_proxy_request("admin", Some("ep-admins")).is_none(), "nor in another case");

    // Break-glass only: the local Admin's password is refused until it is flagged.
    let r = c.handle(json!({ "type": "LOGIN", "name": "Admin", "password": DEFAULT_PASSWORD })).await;
    assert_eq!(r["ok"], json!(false), "{r}");
    let boss = c.caller_for_proxy_request("boss@corp", Some("ep-admins")).expect("an IdP admin");
    assert_eq!(boss.role, Role::Admin);
    let list = c.handle_as(json!({ "type": "USER_LIST" }), Some(boss.clone())).await;
    assert_eq!(list["identity"]["localLogin"], json!("break-glass-only"), "{list}");
    assert_eq!(list["breakGlassAdmins"], json!(0), "{list}");
    let made = list["users"].as_array().unwrap().iter().find(|u| u["name"] == json!("alice@corp")).expect("alice's row");
    assert_eq!(made["source"], json!("proxy"), "{made}");
    let danas = list["users"].as_array().unwrap().iter()
        .filter(|u| u["name"].as_str().is_some_and(|n| n.to_ascii_lowercase().starts_with("dana.smith@"))).count();
    assert_eq!(danas, 2, "two addresses, two accounts — not three: {list}");
    // Flagging is for local accounts only.
    let r = c.handle_as(json!({ "type": "USER_SET_BREAK_GLASS", "name": "alice@corp", "breakGlass": true }), Some(boss.clone())).await;
    assert_eq!(r["ok"], json!(false), "{r}");
    let r = c.handle_as(json!({ "type": "USER_SET_BREAK_GLASS", "name": "Admin", "breakGlass": true }), Some(boss.clone())).await;
    assert_eq!(r["ok"], json!(true), "{r}");
    let r = c.handle(json!({ "type": "LOGIN", "name": "Admin", "password": DEFAULT_PASSWORD })).await;
    assert_eq!(r["ok"], json!(true), "a flagged local admin signs in: {r}");
    // Below admin, nobody may flag.
    let r = c.handle_as(json!({ "type": "USER_SET_BREAK_GLASS", "name": "Admin", "breakGlass": false }), Some(alice)).await;
    assert_eq!(r["ok"], json!(false), "{r}");

    // Nobody unmapped is let in (DEFAULT_ROLE=none): someone whose groups stop mapping loses
    // access in the account itself, so an open stream's name-only re-check refuses them too;
    // and a stream lasts only as long as the proxy keeps vouching (REVALIDATE_MINUTES=1 here).
    std::env::set_var("ELASTICPRO_PROXY_AUTH_DEFAULT_ROLE", "none");
    std::env::set_var("ELASTICPRO_PROXY_AUTH_REVALIDATE_MINUTES", "1");
    let dir2 = TempDir::new("idp-none");
    let c = Core::new_with_rounds(Some(dir2.0.clone()), Edition::Hosted, 1);
    assert_eq!(c.caller_for_proxy_request("carol@corp", Some("ep-view")).unwrap().role, Role::User);
    let owner = EventsOwner { caller: None, reauth: Reauth::Proxy("carol@corp".into()) };
    assert!(matches!(c.events_revalidate(&owner), Some(Some(_))), "vouched for just now");
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
    assert!(c.proxy_vouch_fresh("carol@corp", now + 30));
    assert!(!c.proxy_vouch_fresh("carol@corp", now + 61), "past the limit the stream must reconnect");
    assert!(!c.proxy_vouch_fresh("nobody@corp", now), "never vouched for");
    assert!(c.caller_for_proxy_request("carol@corp", Some("marketing")).is_none(), "maps to nothing: refused");
    assert!(c.caller_for_proxy_user("carol@corp").is_none(), "and the stored account says so");
    assert!(c.events_revalidate(&owner).is_none(), "an open stream closes");
    let back = Core::new_with_rounds(Some(dir2.0.clone()), Edition::Hosted, 1);
    assert!(back.caller_for_proxy_user("carol@corp").is_none(), "kept across a restart");
    assert_eq!(c.caller_for_proxy_request("carol@corp", Some("ep-view")).unwrap().role, Role::User, "mapped again: access back");
    assert!(c.caller_for_proxy_user("carol@corp").is_some());

    // 0.3.113 review: identity-provider sign-ins are in the hash-chained activity log, not only
    // on stdout — the account made, the sign-in (once per vouch window, not per request), every
    // refusal (counted with the failed sign-ins the security push sends) — names only, never a
    // group list or a header's other contents.
    let dir3 = TempDir::new("idp-activity");
    let c = Core::new_with_rounds(Some(dir3.0.clone()), Edition::Hosted, 1);
    let src: Option<std::net::IpAddr> = Some("10.1.2.3".parse().unwrap());
    let failed_before = c.activity_security_figures()["failedLogins"].as_u64().unwrap();
    assert_eq!(c.caller_for_proxy_request_from("erin@corp", Some("ep-ops, secret-project-x"), src).unwrap().role, Role::Operator);
    c.caller_for_proxy_request_from("erin@corp", Some("ep-ops"), src).expect("the next request of the same visit");
    for _ in 0..5 {
        assert!(c.caller_for_proxy_request_from("frank@corp", Some("marketing"), src).is_none(), "maps to nothing");
    }
    assert!(c.caller_for_proxy_request_from("Admin", Some("ep-admins"), src).is_none(), "a local account's name");
    // The two refusals the HTTP layer makes (src/bin/bridge.rs), through the same call.
    c.record_proxy_refusal(None, "duplicate_identity_header", "proxy identity refused: identity header sent more than once", src,
                           Some(json!({ "userHeaders": 2, "groupHeaders": 1 })), true);
    c.record_proxy_refusal(None, "duplicate_identity_header", "proxy identity refused: identity header sent more than once", src,
                           Some(json!({ "userHeaders": 2, "groupHeaders": 1 })), true);
    for _ in 0..2 {
        c.record_proxy_refusal(Some("gina"), "unauthenticated", "sign-in refused: single sign-on is on and the proxy vouched for nobody",
                               src, Some(json!({ "msgType": "LOGIN" })), false);
    }
    c.flush_activity();
    let text = std::fs::read_to_string(dir3.join("activity.jsonl")).expect("the activity log");
    let events: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str(l).unwrap()).collect();
    let of = |action: &str, user: Option<&str>| events.iter()
        .filter(|e| e["event"]["action"] == json!(action) && e["user"]["name"].as_str() == user).cloned().collect::<Vec<_>>();

    let made = of("proxy_account_created", Some("erin@corp"));
    assert_eq!(made.len(), 1, "{text}");
    assert_eq!(made[0]["event"]["outcome"], json!("success"));
    assert_eq!(made[0]["user"]["roles"], json!(["operator"]));
    assert_eq!((made[0]["elasticpro"]["via"].as_str(), made[0]["elasticpro"]["auth_method"].as_str()), (Some("proxy"), Some("proxy")));
    assert_eq!(made[0]["source"]["ip"], json!("10.1.2.3"));
    assert_eq!(made[0]["elasticpro"]["detail"]["groups"], json!(2), "how many groups, never which");
    let signins = of("login", Some("erin@corp"));
    assert_eq!(signins.len(), 1, "one sign-in for the visit, not one per request: {text}");
    assert_eq!((signins[0]["event"]["outcome"].as_str(), signins[0]["elasticpro"]["auth_method"].as_str()), (Some("success"), Some("proxy")));
    for (who, n) in [(Some("frank@corp"), 1), (Some("Admin"), 1), (None, 1), (Some("gina"), 2)] {
        let refused = of("proxy_signin_refused", who);
        assert_eq!(refused.len(), n, "{who:?}: the same refusal once per vouch window, a sign-in message every time: {text}");
        assert!(refused.iter().all(|e| e["event"]["outcome"] == json!("failure") && e["error"]["type"].is_string()
            && e["elasticpro"]["via"] == json!("proxy")), "{refused:?}");
    }
    assert_eq!(of("proxy_signin_refused", Some("frank@corp"))[0]["error"]["type"], json!("no_access"));
    assert_eq!(of("proxy_signin_refused", None)[0]["elasticpro"]["detail"]["userHeaders"], json!(2));
    assert_eq!(c.activity_security_figures()["failedLogins"].as_u64().unwrap() - failed_before, 5, "each refusal recorded is a failed sign-in");
    for secret in ["secret-project-x", "marketing", "ep-ops", "ep-admins"] {
        assert!(!text.contains(secret), "no group name in the log: {secret}");
    }
    assert!(c.activity_verify_now().expect("a chain check").ok, "and the chain holds");

    // A change sent through the proxy by a name no account answers to is refused, and its record
    // (the activity event, and the `audit` line on stdout made from it, which log forwarders and
    // tools/hosted-check.sh read) names who the proxy said sent it — not "-", as before 0.3.113.
    // The name never stands in for an account: nothing is unlocked, and a name an account did
    // answer to (the session's) is not replaced. Without a vouched name the record names nobody.
    let unlock = json!({ "type": "WRITE_UNLOCK", "on": true });
    let r = c.handle_reply_vouched(unlock.clone(), None, Reauth::None, src, Some("frank@corp\n")).await;
    assert_ne!(r.value["ok"], json!(true), "no account, nothing unlocked: {:?}", r.value);
    c.handle_reply_as_from_at(unlock.clone(), None, Reauth::None, src).await;
    let session = c.handle_as_from_at(json!({ "type": "LOGIN", "name": "admin", "password": DEFAULT_PASSWORD }), None, Reauth::None, src).await
        ["session"].as_str().map(String::from);
    if let Some(tok) = session {
        let caller = c.caller_for_session(&tok);
        c.handle_reply_vouched(unlock, caller, Reauth::Session(tok.clone()), src, Some("frank@corp")).await;
    }
    c.flush_activity();
    let text = std::fs::read_to_string(dir3.join("activity.jsonl")).expect("the activity log");
    let unlocks: Vec<serde_json::Value> = text.lines().map(|l| serde_json::from_str::<serde_json::Value>(l).unwrap())
        .filter(|e| e["event"]["action"] == json!("write_unlock")).collect();
    assert!(unlocks.len() >= 2, "{text}");
    assert_eq!(unlocks[0]["user"]["name"], json!("frank@corp"), "the vouched name, control characters dropped");
    assert_eq!((unlocks[0]["elasticpro"]["via"].as_str(), unlocks[0]["event"]["outcome"].as_str()), (Some("proxy"), Some("failure")));
    assert!(unlocks[1]["user"]["name"].is_null(), "no vouched name, no name: {}", unlocks[1]);
    if let Some(third) = unlocks.get(2) {
        assert_ne!(third["user"]["name"], json!("frank@corp"), "an account's name is never replaced: {third}");
    }
    assert!(c.activity_verify_now().expect("a chain check").ok, "and the chain still holds");

    for k in ["ELASTICPRO_PROXY_AUTH_GROUPS_HEADER", "ELASTICPRO_PROXY_AUTH_ROLE_MAP", "ELASTICPRO_PROXY_AUTH_DEFAULT_ROLE", "ELASTICPRO_LOCAL_LOGIN",
              "ELASTICPRO_PROXY_AUTH_REVALIDATE_MINUTES"] {
        std::env::remove_var(k);
    }
}
