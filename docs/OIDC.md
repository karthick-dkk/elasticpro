# Single sign-on through an identity provider (OIDC)

ElasticPro does not speak OIDC itself. An authenticating proxy in front of it does: the
`oidc` compose profile runs oauth2-proxy, which signs people in at your identity provider
(Entra ID, Okta, Keycloak, Google and so on) where MFA is enforced, and nginx asks it about
every request. The core trusts the identity that arrives in two request headers, and only
from the proxy's own address. Turning the profile on is described in
`deploy/PRODUCTION.md`, "Single sign-on"; this page is what the **core** does with it.

```
browser ── nginx ── auth_request ──> oauth2-proxy ──> identity provider (MFA)
             │  X-Auth-User:   the verified user name
             │  X-Auth-Groups: the user's groups, comma-separated
             └──────────────> core (believes the headers only from TRUSTED_PROXIES)
```

## Settings (config.txt)

| Key | Value for the `oidc` profile | Why |
| --- | --- | --- |
| `PROXY_AUTH_HEADER` | `true` | believe `X-Auth-User` |
| `TRUSTED_PROXIES` | nginx's address on the compose network | the headers count only from there; any other sender's are ignored |
| `PROXY_AUTH_GROUPS_HEADER` | `X-Auth-Groups` | turns on identity-provider mode, below |
| `PROXY_AUTH_ROLE_MAP` | e.g. `ep-admins=admin, ep-operators=operator, ep-viewers=user` | your groups to ElasticPro roles |
| `PROXY_AUTH_DEFAULT_ROLE` | `user` (default), `guest` or `none` | someone in none of the mapped groups; `none` keeps them out |
| `LOCAL_LOGIN` | `break-glass-only` (recommended) | only flagged local administrators may use the password form |

Full ranges and defaults: docs/SETTINGS.md.

## What the core does

* **Header safety.** `X-Auth-User` and `X-Auth-Groups` are believed only when
  `PROXY_AUTH_HEADER` is on and the request comes from an address in `TRUSTED_PROXIES`. nginx
  overwrites both headers on every request (empty when the profile is off), so a browser
  cannot supply its own. With `PROXY_AUTH_HEADER` on and `TRUSTED_PROXIES` unset, the core
  logs a warning and ignores the header.
* **An account per person.** The first request from a new name makes an account for it
  (`source: "proxy"`; "identity provider" on the Accounts page) and writes an audit line.
  It has no password here. The name can never be a local or Zabbix account's: that request is
  refused, so a person at the identity provider cannot become `Admin` by name.
* **The role, every request.** The highest role any of the person's groups maps to; none
  mapped: `PROXY_AUTH_DEFAULT_ROLE` (`user` unless set; `admin` and `operator` are never
  accepted as the default). Taken out of a group at the identity provider, the person has the
  lower role at the next page load. An administrator can still set someone's role by hand on
  the Accounts page (it is then pinned), give them No access, block or lock them.
* **Sessions.** A person signed in through the proxy has no ElasticPro session: every
  request carries the identity again, and the identity provider's session (oauth2-proxy's
  cookie, 24 h by default with a refresh every hour) is the one that ends. Activity lines
  carry `via: proxy`. Sessions from the password form, the Zabbix frame and Play display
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
3. Reach ElasticPro without the proxy's sign-in (the way `deploy/PRODUCTION.md` describes)
   and sign in with that account.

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
