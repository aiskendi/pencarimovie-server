# cf-tunnel-setup — research only, nothing built

Unit changed mid-flight (build → research) before any file was written.
`tools/cf-tunnel-setup.mjs` does **not** exist; `git status --short` still shows only the
44 pre-existing untracked paths. No Cloudflare call was made, no credentials requested.

Sources (developers.cloudflare.com): the guide
`/cloudflare-one/…/get-started/create-remote-tunnel-api/`; API reference for tunnels
create / list / config-update / token, zones list, DNS records create+list+update; and
`/fundamentals/api/reference/limits/`.

## Endpoints, exact permission wording

| step | method + path | permission, verbatim |
|---|---|---|
| zone lookup | `GET /zones?name=<zone>` | `Zone Zone Read` |
| tunnel find | `GET /accounts/{account_id}/cfd_tunnel?name=<n>&is_deleted=false` | one of `Connectivity Directory Read`, `Cloudflare One Connectors Read/Write`, `Cloudflare One Connector: cloudflared Read/Write`, `Cloudflare Tunnel Read/Write` |
| tunnel create | `POST /accounts/{account_id}/cfd_tunnel` | `Cloudflare Tunnel Write` |
| config replace | `PUT /accounts/{account_id}/cfd_tunnel/{tunnel_id}/configurations` | `Cloudflare Tunnel Write` |
| dns find | `GET /zones/{zone_id}/dns_records?type=CNAME&name=<host>` | `DNS Read`, `DNS Write` |
| dns create | `POST /zones/{zone_id}/dns_records` | `DNS Write` |
| dns overwrite | `PUT /zones/{zone_id}/dns_records/{id}` (whole record) | `DNS Write` |
| dns partial | `PATCH /zones/{zone_id}/dns_records/{id}` | `DNS Write` |
| token | `GET /accounts/{account_id}/cfd_tunnel/{tunnel_id}/token` | `Cloudflare Tunnel Write` |

The guide's own token table is worded differently — verbatim: **Account | Cloudflare
Tunnel | Edit** and **Zone | DNS | Edit**. Per-endpoint pages say `Cloudflare Tunnel
Write` / `DNS Write`; list+create also accept `Cloudflare One Connector: cloudflared
Write` and `Cloudflare One Connectors Write`.

**Gotcha (verified):** the guide's table never grants `Zone Zone Read`, yet `GET /zones`
requires it. A token built exactly from that table can 403 on step 1 — so `--account-id`,
or documented `Zone:Read`, is the safe fallback.

## Bodies, as documented

Create tunnel — `name` **required**; `config_src` **optional, default `"local"`**, enum
`local|cloudflare`. Omit it and you get a locally-managed tunnel, so send
`{"name":"pencarimovie-pm","config_src":"cloudflare"}`.

Configurations PUT — body is `{"config":{…}}`; `ingress` is a list of
`{hostname, service, path?, originRequest?}` with `hostname`+`service` required; `service`
is `http://…`/`https://…`/`unix://`/`tcp://`/`ssh://`/`rdp://`/`unix+tls://`/`smb://` **or**
`http_status:[code]`. The guide is explicit: *"Your ingress rules must include a catch-all
rule at the end"* — the trailing `{"service":"http_status:404"}` is required, not optional.

DNS — `POST` `{"type":"CNAME","name":…,"content":"<tunnel_id>.cfargotunnel.com",
"proxied":true}` (+ optional `comment`). `PUT` = "Overwrite" (whole record), `PATCH` =
"Update" (partial); `PATCH` is the better idempotent re-run call.

Token — `GET …/token` returns `result` as a **bare string** (the JWT), not an object.
Guide: *"Treat the token as a secret."*

## Verified vs inferred

Verified: every path/method above; `name` required and `config_src` defaulting to
`local`; the `http_status:404` catch-all requirement; CNAME → `<tunnel_id>.cfargotunnel.com`
with `proxied:true`; token is a string; rate limits; DNS `PATCH` exists; zone objects carry
`account.id`, so the account id comes free with the zone lookup.

Inferred / unstated: whether `is_deleted=`, `name=` and `type=` are plain REST query params
(the docs present them as *filter attributes* with `exact`/`contains` operators — exact
match exists, the parameter name is not spelled out, so also match `result[]` on exact
name client-side). Duplicate-name behaviour of tunnel create, and the duplicate-DNS error
code, are not documented — check-then-create is the only safe shape. Token stability
across calls is not documented; never cache it to disk.

**Ambiguous, needs a decision:** `originRequest` timeouts. The API reference types
`connectTimeout`, `tcpKeepAlive`, `keepAliveTimeout`, `tlsTimeout` as **integer**
(example `"connectTimeout": 10`), while cloudflared's local YAML uses `10s` strings. The
dashboard's accepted form is not documented. Safest: omit `originRequest` (defaults are
fine for a localhost origin) or send integers.

## Re-run behaviour

Rate limit: 1,200 requests / 5 min per user, cumulative across dashboard+API+key; over it
**all** calls are blocked five minutes with `429` + `retry-after`. A run is ~5 calls, so a
re-run is nowhere near — but a retry loop must honour `retry-after`, not spin.

Idempotency: tunnel — list with `is_deleted=false` then create only if absent (a deleted
tunnel keeps its name, so the flag matters). Config — `PUT` is a full replace, naturally
idempotent. DNS — find the exact record, then `PATCH`; a second `POST` is what breaks.

Wildcard: `*-tunnel.pencarimovie.com` already points at an unrelated VPS relay. An
exact-name record wins over a wildcard at that name (RFC 1034 §4.3.3 — a wildcard only
applies when no exact match exists), so `pm-tunnel.pencarimovie.com` shadows it for that
one host and nothing else. The script must only ever act on the exact `name=<hostname>`
record and never list-and-touch the wildcard.
Also from the guide: a **multi-level** subdomain needs an Advanced Certificate;
`<label>-tunnel.pencarimovie.com` is one level, so the universal cert covers it.
