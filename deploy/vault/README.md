# deploy/vault — a lab Vault, optional

**This is a lab and test setup, not a production Vault.** It runs one Vault node from a file
backend, unsealed by a helper with the unseal key on the same host (`secrets/unseal_key`), and
`setup.sh` keeps the root token in `secrets/vault-init.json` beside it. That is enough to try the
Zabbix-and-ElasticPro password hand-over end to end; it does not meet SOC 2 or CIS expectations for
a secrets store (separation of the unseal key, an HA backend, audit devices, TLS on the listener).

ElasticPro does not need it. Without Vault the core keeps the cluster passwords Zabbix hands over
sealed in its own store (`cluster-secrets.json`, under the key in `deploy/secrets/cluster-secret/key`
since 0.3.113), and the credentials you type on the Config page encrypted the same way.

For production with Vault, point ElasticPro at your organisation's Vault instead
(`ELASTICPRO_VAULT_ADDR` and the AppRole files in `deploy/zabbix/compose.hosts.yml`), with:

- TLS on the listener, and the CA given to the core;
- auto-unseal (cloud KMS or HSM) or Shamir keys held by different people, never on the Vault host;
- an audit device turned on and shipped off the host;
- the root token revoked after setup (`vault token revoke <root>`), and AppRole secret IDs with a TTL.

To use this lab copy anyway:

```bash
docker network create vault_net
cd deploy/vault && docker compose up -d && ./setup.sh
```

It listens on `vault_net` and on 127.0.0.1:8200 only. Remove it with `docker compose down` here; its
data volume stays until you delete it by hand.
