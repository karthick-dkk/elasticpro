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

    for k in ["ELASTICPRO_PROXY_AUTH_GROUPS_HEADER", "ELASTICPRO_PROXY_AUTH_ROLE_MAP", "ELASTICPRO_PROXY_AUTH_DEFAULT_ROLE", "ELASTICPRO_LOCAL_LOGIN",
              "ELASTICPRO_PROXY_AUTH_REVALIDATE_MINUTES"] {
        std::env::remove_var(k);
    }
}
