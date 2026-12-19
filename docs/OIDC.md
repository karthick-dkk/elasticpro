# Single sign-on through an identity provider (OIDC)

ElasticPro does not speak OIDC itself. An authenticating proxy in front of it does: the
`oidc` compose profile runs oauth2-proxy, which signs people in at your identity provider
(Entra ID, Okta, Keycloak, Google and so on) where MFA is enforced, and nginx asks it about
every request. The core trusts the identity that arrives in two request headers, and only
from the proxy itself: nginx, found by its compose name like for `X-Real-IP`, or an address in
`TRUSTED_PROXIES`. Turning the profile on is described in
`deploy/PRODUCTION.md`, "Single sign-on"; this page is what the **core** does with it.

```
browser ── nginx ── auth_request ──> oauth2-proxy ──> identity provider (MFA)
             │  X-Auth-User:   the verified user's e-mail address (the account name)
             │  X-Auth-Groups: the user's groups, comma-separated
             └──────────────> core (believes the headers only from nginx or TRUSTED_PROXIES)
```

## Settings (config.txt)

| Key | Value for the `oidc` profile | Why |
| --- | --- | --- |
| `PROXY_AUTH_HEADER` | `true` | single sign-on: believe `X-Auth-User`, and let nobody in without it |
| `TRUSTED_PROXIES` | nothing (nginx is trusted by its compose name) | only for a proxy that is not the shipped nginx; any other sender's headers are ignored |
| `PROXY_AUTH_GROUPS_HEADER` | `X-Auth-Groups` | turns on identity-provider mode, below. The groups are always read from `X-Auth-Groups`, the header nginx sets; another value is logged and read as that |
| `PROXY_AUTH_ROLE_MAP` | e.g. `ep-admins=admin, ep-operators=operator, ep-viewers=user` | your groups to ElasticPro roles |
| `PROXY_AUTH_DEFAULT_ROLE` | `user` (default), `guest` or `none` | someone in none of the mapped groups; `none` keeps them out |
| `LOCAL_LOGIN` | `break-glass-only` (recommended) | only flagged local administrators may use the password form |
| `PROXY_AUTH_REVALIDATE_MINUTES` | `15` (default) | how long a live-update stream stays open without the proxy vouching for the person again |

Full ranges and defaults: docs/SETTINGS.md.

## What the core does

* **Header safety.** `X-Auth-User` and `X-Auth-Groups` are believed only when
  `PROXY_AUTH_HEADER` is on and the request comes from the proxy: nginx, by its compose name
  (the same lookup that trusts its `X-Real-IP`), or an address in `TRUSTED_PROXIES`. nginx
  clears what the client sent and sets both headers on every proxied request (empty when the
  profile is off), so a browser cannot supply its own. The groups are read from `X-Auth-Groups`
  only — never a header name nginx might pass through untouched — whatever
  `PROXY_AUTH_GROUPS_HEADER` says; `X-Forwarded-Groups` from oauth2-proxy is what nginx copies
  into it. A request carrying either header more than once is refused its proxy identity
  altogether (audit line "proxy identity refused"): a second copy means something upstream
  let a client's header through.
* **Nobody past the core without the proxy.** With `PROXY_AUTH_HEADER` on, the core does not
  count on nginx having stopped anyone: a request with no single, non-empty `X-Auth-User` from
  the proxy cannot sign in (`LOGIN`, the Zabbix frame's sign-in, a Play link exchange, the
  first-administrator form — refused, audit line "sign-in refused: single sign-on is on") and
  any session it carries is not looked at. Only an API token stands on its own. nginx passes a
  Bearer `Authorization` header only as exactly `Bearer elasticpro_<64 lower-case hex>`; any
  other value naming the scheme (`bearer x`, other spacing, a malformed token) is answered 401
  at the edge. The core, behind it, refuses a Bearer that holds no valid token, never reading
  it as "no token". Every refusal here, every account made at a first sign-in and every
  sign-in through the proxy (once per vouch window) is an activity-log event (`proxy_signin_refused`,
  `proxy_account_created`, `login` with `via: proxy`); the refusals count as failed sign-ins.
* **The name.** `X-Auth-User` carries the person's e-mail address, and that is the account
  name, compared without regard to case.
* **An account per person.** The first request from a new name makes an account for it
  (`source: "proxy"`; "identity provider" on the Accounts page) and writes an audit line.
  It has no password here. The name can never be a local or Zabbix account's: that request is
  refused, so a person at the identity provider cannot become `Admin` by name.
* **The role, every request.** The highest role any of the person's groups maps to; none
  mapped — or no groups header at all, or an empty one: `PROXY_AUTH_DEFAULT_ROLE` (`user`
  unless set; `admin` and `operator` are never accepted as the default). No groups never means
  "keep the last role". Taken out of a group at the identity provider, the person has the
  lower role at the next page load; mapped to nothing with `PROXY_AUTH_DEFAULT_ROLE=none`, their
  account is marked No access (until a later request maps them again), so nothing that checks
  the name alone lets them in. An administrator can still set someone's role by hand on
  the Accounts page (it is then pinned), give them No access, block or lock them.
* **Sessions.** A person signed in through the proxy has no ElasticPro session: every
  request carries the identity again, and the identity provider's session (oauth2-proxy's
  cookie, 24 h by default with a refresh every hour) is the one that ends. The page's
  live-update stream, which cannot re-read headers, closes once the proxy has not vouched for
  the person for `PROXY_AUTH_REVALIDATE_MINUTES` (15 by default); the page reconnects through
  the proxy, with a fresh identity. Activity lines carry `via: proxy`. Sessions from the password form, the Zabbix frame and Play display
  links record how they began (`password`, `zabbix`, `display`).
* **MFA** is the identity provider's. ElasticPro has no second factor of its own; require it
  in the identity provider for the ElasticPro application.

Without `PROXY_AUTH_GROUPS_HEADER` the older proxy mode stands: the header must name an
existing local account, which then signs in as itself. Nothing is made automatically.

## Break-glass

Keep at least one local administrator for when the identity provider is down:

1. On the Accounts page, edit a local administrator and tick **Break-glass**. Give it a long
   password (14 characters at least) kept in your vault.
2. Set `LOCAL_LOGIN=break-glass-only` and apply the config (`deploy/deploy.sh --apply-config`).
3. When the identity provider is down: set `PROXY_AUTH_HEADER=false`, apply the config, reach
   ElasticPro without the proxy's sign-in (the way `deploy/PRODUCTION.md` describes) and sign
   in with that account. While single sign-on is on, the core refuses every password sign-in
   that did not come through the proxy — a break-glass account included.

With `break-glass-only`, the password form refuses every other account, and the core logs an
error at every start while no flagged, active, local administrator exists. The Accounts page
shows how many there are.

## Checking it

* Accounts page, "Sign-in rules": local login, the groups header, the role map and the
  default role in force.
* Sign in as someone in each mapped group; the Accounts page shows their row with the role
  you expect, and the audit log one "account made at first sign-in" line each.
* `curl -H 'X-Auth-User: Admin' https://<host>/...` from outside: no effect (nginx overwrote
  the header, and the core would not believe it from that address anyway).
* A request straight to the core (not through nginx) with a session cookie and no
  `X-Auth-User`: no caller. A `LOGIN` there: refused.
