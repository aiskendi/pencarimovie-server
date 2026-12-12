# Stable own-subdomain tunnels for a mass-user client

Status: **plan for approval — nothing implemented.**
Constraint from the operator: Cloudflare carries all traffic and bandwidth; the VPS may exist
only as a control plane, never in the data path.

## 1. What the client does today (evidence, not memory)

Live `/api/tunnel/status` on this machine, 2026-12-10:

```json
"public_url":   "https://75d677-tunnel.pencarimovie.com",
"manifest_url": "https://75d677-tunnel.pencarimovie.com/manifest.json",
"custom_domain": "", "custom_domains": [],
"tunnel_url":   "https://attitudes-seeker-married-susan.trycloudflare.com",
"local_port": 8088, "running": true
```

- The URL handed to Stremio is already stable and already ours — it is derived from the device
  id, not from the tunnel (`src/tunnel.rs:1817`, `:2210`).
- The tunnel behind it is a **Quick Tunnel**: `cloudflared tunnel --url`, random
  `*.trycloudflare.com`, new URL on every restart (`src/tunnel.rs:1293-1325`).
- `*-tunnel.pencarimovie.com` is a **proxied wildcard** in Cloudflare; the relay behind it
  answered `GET /api/version` with *"PencariMovie VPS Tunnel Relay (Redirect Mode) is online.
  Usage: https://{bot_username}-tunnel.pencarimovie.com/"* (fetched 2026-12-10).
- The client registers its quick-tunnel URL with that relay (`src/tunnel.rs:1570`, `:1577`).

So the instability is precisely this: the stable name **redirects** to a throwaway origin. The
client is pinned to whatever `trycloudflare.com` host it was redirected to, that host dies on
every cloudflared restart, and the VPS sits in the path.

**Consequence:** "fix the relay to proxy instead of redirect" would stabilise the URL but keeps
the VPS carrying the bytes — excluded by the constraint. The only design left is a **real
named tunnel per install**, which is also the only one that removes both the VPS and
trycloudflare from the data path.

## 2. Architecture: provisioned named tunnel per install

```
 enroll (once, small JSON)                    data path (all traffic)
 ┌──────────┐   POST /api/tunnel/provision   ┌────────────┐
 │  client  │ ─────────────────────────────► │ VPS control│
 │ (install)│ ◄──────── {hostname, token} ── │   plane    │──► Cloudflare API
 └────┬─────┘                                └────────────┘
      │ cloudflared tunnel run --token <JWT>
      ▼
 ┌───────────────────────────── Cloudflare edge ─────────────────────────────┐
 │  <device>-tunnel.pencarimovie.com  ──CNAME──►  <tunnel-id>.cfargotunnel.com│
 └───────────────────────────────────┬────────────────────────────────────────┘
                                     ▼  (direct connector, no hop)
                               client 127.0.0.1:8088
```

- **Control plane** (VPS): creates the tunnel, its ingress config and the DNS record with the
  Cloudflare API, then returns the tunnel token. Hit once per install, and again only on
  re-enroll. Never carries media.
- **Data plane**: cloudflared dials Cloudflare directly. No VPS, no trycloudflare.
- **Hostname**: `<device_id>-tunnel.pencarimovie.com` — *the same name the client already
  reports*, so the URL Stremio holds keeps working; it simply starts pointing at the install's
  own tunnel instead of the relay.

The pre-existing wildcard is **not touched**. An exact record wins over a wildcard
([Cloudflare: specific records take precedence](https://developers.cloudflare.com/dns/manage-dns-records/reference/wildcard-dns-records/)),
so a provisioned install bypasses the relay automatically and an un-provisioned one still gets
the old behaviour. That makes the rollout incremental and reversible per device.

## 3. Capacity — the constraint that decides everything

A wildcard cannot fan out to N different tunnels (one wildcard = one target), so **one exact
DNS record per install is unavoidable**. That makes the zone's DNS record quota the ceiling,
not bandwidth:

| resource | limit | source |
|---|---|---|
| DNS records, free zone created on/after 2024-09-01 | **200** | [DNS records](https://developers.cloudflare.com/dns/manage-dns-records/) |
| DNS records, free zone created before 2024-09-01 | 1,000 | same |
| DNS records, Pro / Business / Enterprise | 3,500 | same |
| cloudflared tunnels per account | 1,000 included, then **$4.50/tunnel/month** | [Account limits](https://developers.cloudflare.com/cloudflare-one/account-limits/), [Tunnels for Platforms](https://developers.cloudflare.com/changelog/post/2026-10-16-tunnels-for-platforms-and-50k-routes/) |

**Capacity = min(records, tunnels).** 200 or 1,000 installs on the current plan; 3,500 with Pro;
beyond that the lever is more tunnels (paid) **plus more zones** (records are per zone).

This number, not engineering effort, sets how many users this design can serve. It is the one
thing to settle before any code is written.

## 4. Provisioning contract (control plane)

`POST /api/tunnel/provision` — authenticated with the client's existing device credentials.
Body carries the device id and the local port. Response:

```json
{"ok":1,"hostname":"75d677-tunnel.pencarimovie.com","tunnel_token":"eyJhIjoi...","reused":false}
```

Server-side sequence, all against `https://api.cloudflare.com/client/v4`:

1. `POST /accounts/{account_id}/cfd_tunnel` — `{"name":"pm-<device_id>","config_src":"cloudflare"}`.
   `config_src` is **required**: omit it and the tunnel is locally managed, and remote ingress
   silently never applies. Look for an existing tunnel by name first and reuse it, so a re-enroll
   is idempotent.
2. `PUT /accounts/{account_id}/cfd_tunnel/{tunnel_id}/configurations` —
   `{"config":{"ingress":[{"hostname":"<host>","service":"http://127.0.0.1:<port>"},{"service":"http_status:404"}]}}`.
   The trailing catch-all is mandatory.
3. `POST /zones/{zone_id}/dns_records` —
   `{"type":"CNAME","name":"<host>","content":"<tunnel_id>.cfargotunnel.com","proxied":true}`.
   Update in place if it already exists; never list-and-touch anything else in the zone.
4. `GET /accounts/{account_id}/cfd_tunnel/{tunnel_id}/token` — returns a **bare string**, not an
   object.

`originRequest` is left out entirely: the API reference types those timeouts as integers while
cloudflared's YAML takes `"10s"` strings, and cloudflared's defaults are fine.

**API token permissions** ([create a tunnel — API](https://developers.cloudflare.com/cloudflare-one/networks/connectors/cloudflare-tunnel/get-started/create-remote-tunnel-api/)):
Account → *Cloudflare Tunnel* → Edit; Zone → *DNS* → Edit. That table omits Zone Read, which
`GET /zones` needs — so either add **Zone → Zone → Read** or pin `CF_ACCOUNT_ID` and `CF_ZONE_ID`
as configuration and skip discovery. The token lives **only** on the VPS, in a root-owned env
file, never in the client, never in git.

## 5. Client changes

- **`enable` prefers provision, falls back to the quick tunnel.** If the control plane is
  unreachable or at capacity, the install keeps working exactly as it does today (quick tunnel
  + relay). Playback must never depend on the control plane being up.
- **Nothing else in the URL path changes**, because the hostname already equals
  `{device_id}-tunnel.pencarimovie.com`.
- Token handling already exists: `run --token` (`src/tunnel.rs:1293-1325`), persisted to
  `storage/tunnel/token.txt`, with an ingress-hostname parse at startup.
- **Boot resume does not exist — this is the real "unstable" bug, and it is ours, not
  Cloudflare's.** `tunnel::start_async` has one caller: the enable handler
  (`src/routes.rs:832`). `auto_restart` is reached only from inside `get_tunnel_status`
  (`src/tunnel.rs:1694`), i.e. only when something polls `GET /api/tunnel/status`. On a cold
  start with `token.txt` present and no state, `enabled` is false and the tunnel stays down
  until a human clicks Enable. A named tunnel alone does not fix that; phase 3 is mandatory.

### Audit findings to absorb (`.ai/journal/tunnel-host-audit.md`)

| # | gap | evidence |
|---|---|---|
| G1 | nothing starts the tunnel at boot | `routes.rs:832` is the only `start_async` caller |
| G2 | restart is poll-driven, so headless installs never recover | `tunnel.rs:1694` |
| G3 | `pms tunnel <TOKEN>` ignores the token | launcher path |
| G4 | no way for a server to hand the app its hostname; it is parsed from cloudflared's log and silently empty on failure | `tunnel.rs:1728-1734`, `:2102-2104` |
| G5 | no provisioning path (expected — that is this plan) | — |
| G6 | a named tunnel never registers with the relay | — |
| G7 | hostname label is a 48-bit device id; cloned images collide | `diagnostics.rs:228` |
| G8 | no collision detection | — |
| G9 | one-tunnel-per-install singleton assumptions | — |

The good news from the audit: a request arriving as `Host: <label>-tunnel.pencarimovie.com` from
the loopback hop is already classified as a tunnel (`src/auth.rs:121`, `src/routes.rs:10729`), so
the auth and addon-identity paths need no change.

G4 matters for this design: the control plane knows the hostname, so it should answer with it and
the client should store it, instead of re-deriving it from a log line that can fail silently.

## 6. Phases — each one a separate unit with its own gate

| # | unit | gate |
|---|---|---|
| 0 | decide capacity + plan tier; mint the scoped API token | your answer in §8 |
| 1 | VPS `POST /api/tunnel/provision` + tunnel/DNS provisioning, idempotent, reaper for stale installs | dry-run against a scratch device label; second call returns `reused:true` and creates nothing |
| 2 | client: prefer named tunnel, fall back to quick | `cargo test` green; provisioning unreachable ⇒ old behaviour byte-identical |
| 3 | boot/reconnect: the tunnel returns after restart with the same hostname | kill the process and reboot; same hostname serves `/api/version` 200 |
| 4 | capacity guard: refuse gracefully at the record/tunnel ceiling, count before creating | at the limit, new installs fall back instead of erroring |
| 5 | docs + the relay's retirement/stay decision | — |

## 7. Verification the operator can run

1. Fresh enroll → `curl https://<label>-tunnel.pencarimovie.com/api/version` → 200.
2. `dig +short <label>-tunnel.pencarimovie.com` → CNAME to `<id>.cfargotunnel.com`, not the relay.
3. Stream a file and confirm **the VPS is not in the path** — no matching request in the VPS
   access log, and `cloudflared` metrics show the connector serving it.
4. Restart the client, then the machine → same hostname still 200.
5. Enroll a second machine → different hostname, both live, no collision.
6. Stop the control plane → a new install still plays (fallback), an existing one is unaffected.

## 8. Open questions — needed before phase 1

1. **How many installs in the next 12 months?** ≤200, ≤1,000, or ≤3,500. This chooses free zone,
   Pro, or a multi-zone plan, and whether the capacity guard is a hard requirement.
2. **Is the zone's record cap 200 or 1,000?** It depends on when `pencarimovie.com` was added to
   Cloudflare; the dashboard shows it, or `GET /zones?name=pencarimovie.com` exposes `created_on`.
3. **Control-plane location:** the existing VPS next to WordPress, or a separate small service.
   The token's blast radius (account-wide tunnel control) argues for its own process, own user,
   and its own env file rather than living inside the WordPress box.

## 9. Risks

- **Token blast radius.** That API token can create and delete every tunnel and DNS record in the
  zone. Dedicated token, one zone, VPS-only, 600 perms, rotatable, and a documented revoke path.
- **Leaked capacity.** Abandoned installs keep a tunnel and a record forever. The reaper in phase
  1 is not optional: last-seen stamp stored per tunnel, delete after a long idle window.
- **Free-plan terms on large media.** This already streams video through Cloudflare today, so the
  design does not change the exposure — but if volume grows, re-read Cloudflare's terms on
  non-HTML content rather than assuming "unlimited".
- **The wildcard must stay** for installs that never enroll, or the fallback path breaks.
- **`device_id` as a public hostname** assumes it is stable across reinstalls and unique per
  install; the audit in flight confirms this (`.ai/journal/tunnel-host-audit.md`).
