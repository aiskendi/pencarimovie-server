# Tunnel stability — supervisor, verified registration, boot resume

Unit: `.ai/plan/cf-named-tunnel.md` §5 phase 3; audit gaps G1 (no boot start), G2 (restart only
on a status poll), G4-adjacent (a named hostname must never be rewritten). Written files:
`src/tunnel.rs` and `src/main.rs` only — `git diff --stat` is 11/+0 in main, 450/+17 in tunnel.

## Numbers

| check | before | after |
|---|---|---|
| `cargo test` lib | 553 passed, 0 failed, 2 ignored | 561 passed, 0 failed, 2 ignored |
| `cargo test` bench_cache + bench_redb | 3 + 1 passed | 3 + 1 passed |
| total passed / failed | 557 / 0 | 565 / 0 |
| `cargo build` warnings | 32 (bin), 27 (test) | 32 (bin), 27 (test) — same lines |
| `cargo clippy --all-targets` | **cannot run here** | same |

Clippy: `cargo-clippy.exe` is not installed for `stable-x86_64-pc-windows-msvc`, and
`rustup component add clippy` fails with a component-download error in this sandbox. To
compensate, the full `warning:` lines from the before/after `cargo test` compiles were compared
set-for-set: identical except the `generated N warnings` summary lines (same 32/27 counts) and
one dependency import warning a cached rebuild did not re-emit. No new compiler lint.

## New public API and spawn site

- `pub async fn supervise(server_port: u16)` — src/tunnel.rs:1836. First pass immediate, then a
  30 s `tokio::time::sleep`; the sleep is the rate limit.
- `pub async fn register_worker(tunnel_url: &str) -> bool` — src/tunnel.rs:1573. Both POSTs as
  before; returns whether the PRIMARY answered `ok`.
- `pub fn register_worker_async(&str)` — signature and its 4 call sites untouched. It now spawns
  `register_worker` and records `last_register_ok`, `last_register_at`, `last_registered_url`
  (on success) and `register_failures` (the backoff counter). `register_disabled()` still gates
  every path, heartbeat included, and `register_worker` re-checks it.
- Spawned exactly once at **src/main.rs:2110**: `tokio::spawn(tunnel::supervise(port));` — after
  the listener binds.

## Double-spawn guard

`static RESTARTING: AtomicBool` (src/tunnel.rs:1655) wraps the whole decide-then-spawn body of
`auto_restart`: `swap(true)` refuses the second caller, a `Drop` guard clears it (panic-safe).
The loser returns `false` at once; its next 30 s tick re-reads the state, sees the new pid and
does nothing. `restart_due()` also requires `enabled`, so a disabled tunnel never restarts.
`auto_restart` additionally returns early while `is_starting()` (an `enable` owns the process
lifecycle then). The poll's 5-minute `.last_autorestart` stamp is untouched and still throttles
the poll path; the supervisor is bounded by the existing 20 s `restart_attempt_at` cooldown.

Boot resume: `supervise_once()` restarts only when `state.enabled` is true. A `token.txt` without
`state.json` loads a token but leaves `enabled` false, so it never starts anything — pinned by a
test.

Heartbeat: quick tunnel only (`tunnel_token` empty). A CHANGED URL is due after 300 s (at once on a
fresh boot), an UNCHANGED one after 900 s so an entry the relay LOST while the URL did not change
(TTL, eviction, a Redis restart) heals, and a failed attempt retries on the ladder
(30/60/120/300 s). A named tunnel returns `false` before any of that.

## Tests added (all in `tunnel::tests`)

| test | pins |
|---|---|
| `a_disabled_tunnel_is_never_restarted_or_registered` | `enabled:false` never restarts or registers; a bare `token.txt` is not intent; live pid is left alone |
| `heartbeat_refreshes_an_unchanged_url_and_throttles_a_changed_one` | same name silent at 899 s, due at 900 s; failed refresh on the ladder (29 s silent, 30 s due); changed URL due at 300 s, not 299 s; empty URL never |
| `a_changed_url_is_published_on_the_next_tick` | a new `*.trycloudflare.com` host is published immediately when no attempt is on record, or hours after the last one |
| `a_named_tunnel_is_never_heartbeat_registered` | a non-empty token suppresses the heartbeat even with a changed URL and no prior attempt; the same state without the token is due |
| `a_failed_registration_retries_with_a_bounded_backoff` | ladder 30/60/120/300, capped, and the tick at 29 s does not fire |
| `a_registration_is_only_accepted_on_an_ok_answer` | `relay_ok`: bool/1/"1" accepted; false/0/`{}`(transport)/no-key rejected |
| `status_payload_keys_are_pinned` | the 15 keys of BOTH `/api/tunnel/status` payloads (named and quick/off) |
| `the_supervisor_future_is_send` | compile-time: `supervise()` is `Send` (Android/Linux/Windows `tokio::spawn`) |

Status JSON proof, before/after: keys extracted from HEAD's and the working copy's
`get_tunnel_status` region are identical —
`custom_domain, custom_domains, device_id, enabled, local_port, manifest_url, message,
metrics_port, ok, pid, public_url, running, started_at, tunnel_token, tunnel_url` (15/15), and
`git diff -U0` has no hunk inside that function at all.

## Deliberately not changed

- `spawn_args`, quick-tunnel discovery (`wait_for_url`/`read_quicktunnel_url`), the named spawn
  and the ingress parse — none of them is the bug, and G4/G5 stay open.
- `get_tunnel_status` byte for byte: the dashboard polls it every 1.5 s.
- `enable`, `start_async`, `disable`, `clear_state`. `state.json` only GAINS keys (the PHP
  ignores unknown ones); no key renamed or removed.
- No dependency added, no Windows-only API, no `cargo fmt` (it would have reflowed the file).

## Judgement calls

1. **Spawn after the bind, not inside the 1913-2050 block.** A second copy that finds 8088 taken
   exits into the browser; it must not own a connector. `port` is known earlier either way.
2. **A changed URL is throttled by the attempt clock, not exempt from it.** The brief says "at
   most every 5 minutes AND only when the URL differs". A change with no attempt on record
   (fresh boot) or older than the window publishes on the next 30 s tick; a change within 5
   minutes of a good answer waits at most one window. In practice `auto_restart` already
   registers the new URL at spawn time, so the dead-URL window stays 1-2 min, and a flapping
   URL cannot cause a two-POST burst every tick.
3. **`record_register_outcome` is skipped for `""`** (the `disable()` clear): a detached task
   must not recreate the `state.json` that `disable` just deleted.
4. **`auto_restart` also refuses while `is_starting()`** — one lifecycle owner at a time; the
   brief's "never two cloudflared" covers the enable path too.
5. **No network test for `register_worker`** — there is no relay in a unit test; `relay_ok` and
   `heartbeat_due` carry the decision logic, and the request shape is unchanged from the code
   that already shipped.

## Delta — unchanged-URL refresh (lead review)

The first cut treated `url == last_registered_url` as "nothing to do", which assumed the registry
can only go stale by URL rotation. It can also be LOST while the URL did not change — a 7-day TTL,
an eviction under memory pressure, a Redis restart, the WordPress transient fallback — and then the
stable name 502s forever with no signal. Added `REGISTER_REFRESH_SECS = 900` (the knob to loosen at
scale). The same-URL branch now returns `failures == 0 ? elapsed >= 900 : elapsed >=
register_backoff(failures)`: a successful last attempt refreshes every 15 minutes, a failed one
stays on the ladder so one transient error cannot cost a quarter of an hour.

Test renamed/extended: same name silent at 899 s and due at 900 s, failed refresh silent at 29 s
and due at 30 s, changed-URL 300 s assertions kept. Supervisor doc comment now names both jobs.

Numbers after the delta: `cargo test` lib **561 passed / 0 failed / 2 ignored** + 3 + 1 =
**565 passed, 0 failed**; `cargo build` 32 (bin) / 27 (test) warnings, unchanged (only the
pre-existing `tunnel.rs:669 tasklist_contains_pid` in this file). `git diff --stat` still only
`src/main.rs` (11/+0) and `src/tunnel.rs`.

## Lead verification (independent of the subagent's numbers)

`cargo test` re-run by the lead: exit **0**, 565 passed / 0 failed. `cargo build` exit 0.

Live proof of G1/G2, in an isolated root so the operator's live tunnel and its relay mapping were
never touched: `PM_APP_ROOT=<scratch>`, `--port 8099`, `PM_TUNNEL_NO_REGISTER=1`. The scratch
install minted its own device id (`e261230f365a`), which is why no production key could be
overwritten.

1. `POST /api/tunnel/enable` → quick tunnel `bill-any-parish-weekend`, pid 6532.
2. `Stop-Process` on 6532, then **no `/api/tunnel/status` request at all** — that endpoint is what
   used to revive it, and any poll would have let the old watchdog take the credit.
3. Revived on its own after **55.2 s**: new pid 16388, alive, new URL
   `educational-correctly-ddr-quality`. That is one supervisor tick (30 s) plus the respawn.

So the revival path works with no browser attached, which is the whole of gap G1/G2. Boot resume
is the same code path — a cold start also reaches `restart_due(enabled && !alive)` → `auto_restart`
on the first, immediate tick — but the server itself was not cold-started here.

NOT exercised, deliberately: `register_worker` against the real relay (that is a write to the
production Redis registry and the WordPress it sits behind), and therefore the 15-minute refresh.
Both are pinned by unit tests (`relay_ok`, `heartbeat_refresh…`) and the spawn path calls them, but
no end-to-end relay write was performed. A second full instance also enrols 14 Telegram lanes,
which is not something to spin up for a test.

Cleanup: sandbox server and its cloudflared stopped, 8099 down, live instance on 8088 still
answering 200 with cloudflared 3372 untouched, scratch root removed.

## Deployed on the live instance (release build)

Operator asked for the client to be killed, rebuilt and tested. Order was build-then-kill so the
downtime was seconds: `cargo build --release` exit 0 in 5m 02s.

1. Stopped server pid 22112 **and** cloudflared pid 3372, so the revival could not be a leftover
   process. 8088 confirmed free.
2. Started `target/release/pencarimovie-server.exe` on 8088 with the same shape as `start.bat`
   (cwd = repo root so the storage dir is the real one, `PM_LISTEN_HOST=0.0.0.0`).
3. Called NEITHER `/api/tunnel/enable` NOR `/api/tunnel/status`. The tunnel came back in **5.2 s**.

The log proves which path did it — the supervisor, not the status-poll watchdog:

```
tunnel supervisor started {"tick_secs":30}
tunnel supervisor: reviving cloudflared {"port":8088}
cloudflared spawned {"metrics_port":65458,"named":false,"pid":22760}
tunnel auto-restarted {"pid":22760,"url":"https://billion-insured-bloom-records.trycloudflare.com"}
tunnel register {"accepted":true,"ok":true,"url":"https://billion-insured-bloom-records.trycloudflare.com"}
```

(`get_tunnel_status`'s own restart logs `tunnel watchdog: reviving cloudflared`; that string never
appears. No poll was made either.)

End to end, on the real registry: `https://75d677-tunnel.pencarimovie.com/api/version` → **302** to
`https://billion-insured-bloom-records.trycloudflare.com`, and that origin answers **200** with
`"build":"3.1.9-dirty"` (the release binary). `state.json` now carries `last_register_ok:true`,
`last_registered_url` (the new URL), `register_failures:0`, `restart_attempt_at`. `public_url` is
unchanged — the stable name never moved, only its target did.

This also exercises the production registry write the earlier section said was not attempted: the
app performed it as its normal startup behaviour, with `accepted:true`, so the write path is
proven, not just unit-tested.

Still open, unchanged by this: a player that already followed a 302 and cached a dead
`trycloudflare.com` URL needs the addon re-added once, and the Worker's own 502-under-load seam
needs its source.

## Overnight failure, 2026-12-10 14:17 local — the supervisor cannot see a wedged connector

The operator reported `75d677-tunnel` redirecting to a dead `trycloudflare.com` 13 h later.
Evidence, in order:

1. Server pid 9876 and cloudflared pid 22760 were both still alive since 01:29. Nothing crashed.
2. `cloudflared.err.log`: the edge connection died at **06:17Z**, then the retry delay doubled —
   `17m4s` → `34m8s` → `1h8m16s` → **`2h16m32s`**. By 15:17 local it was asleep between attempts.
3. Its metrics `/ready` answered **503** the whole time, measured immediately before the kill:
   cloudflared itself was reporting "not connected".
4. `pid_alive()` only ADDS liveness — `/ready` returns true on `"status":200`, but a 503 falls
   through to "does the PID exist" → `true`. So `restart_due()` was false and the supervisor never
   acted. This is the gap the fix does not cover: process alive ≠ connector usable.
5. The 15-minute heartbeat then made it worse: it kept re-registering the SAME dead URL
   (`last_register_at` 07:04Z, `accepted:true`), so the relay held a *fresh-looking* mapping to a
   host that no longer existed.
6. Cloudflare **deletes a quick tunnel's DNS when its connector drops**. Both old hostnames are
   NXDOMAIN at 1.1.1.1. A stale mapping can never recover by itself; only restart + re-register.

Recovery: killed the wedged cloudflared only (server untouched). Supervisor revived in **24.3 s**
with a new URL, re-registered, relay updated. Verified: direct URL **200**, `/ready` **200**
(`readyConnections:1`), relay 302s to the new host.

Watch out when verifying: for ~4 minutes the new hostname was NXDOMAIN on the local resolver
(negative caching) while 1.1.1.1 already had it. The box's cache lies; test from the device.

### The follow-up unit this proves is needed

- **Readiness must subtract, not just add.** When the metrics port is known and `/ready` is not
  200, that is a dead tunnel even though the process exists — allow a spawn grace period, then
  treat it as dead so `auto_restart` fires. A restart also resets cloudflared's backoff.
- **Do not refresh the registry while unready.** Re-publishing a URL the connector cannot serve
  makes a dead mapping look valid; that is worse than leaving it.
- Consider capping the backoff: `--retries 99` lets cloudflared sleep for hours. A small retry
  count, letting it exit so the supervisor respawns on its own 30 s tick, keeps recovery bounded
  by the restart cooldown instead of cloudflared's timer.

## Unit: readiness gate (plan `.ai/plan/tunnel-readiness-gate.md`)

Baseline before this unit: `cargo test` **565 passed / 0 failed / exit 0**. After: lib
**566 passed / 0 failed / 2 ignored** + 3 + 1 = **570 passed, 0 failed, exit 0**; `cargo build`
exit 0, 32 (bin) / 27 (test) warnings — unchanged, the only `tunnel.rs` warning is the
pre-existing `tasklist_contains_pid` at :669. This unit edits `src/tunnel.rs` only; the `+11` in
`src/main.rs` in `git diff --stat` is the already-approved supervisor spawn from the previous unit.

### New functions (exact signatures as coded)

```rust
async fn connector_ready(metrics_port: u16) -> Option<bool>          // Some(true) only on "status":200
fn tunnel_health(process_alive: bool, ready: Option<bool>, started_at: i64, now: i64) -> Health
fn unready_backoff(streak: i64) -> i64                               // 0, 120, 240, 480, 900
fn unready_restart_due(state: &Value, now_secs: i64) -> bool          // measured from unready_restart_at
fn publish_allowed(health: Health) -> bool                            // Ok only
fn restart_cooldown_elapsed(last_attempt: i64, now_secs: i64) -> bool // the 20 s cooldown, pure
async fn wait_for_ready(timeout_secs: u64, metrics_port: u16, pid: i64) -> bool
pub async fn auto_restart_force(server_port: u16) -> bool             // skips only the pid_alive return
async fn auto_restart_inner(server_port: u16, force: bool) -> bool    // auto_restart() = inner(false)
enum Health { Dead, SpawnGrace, Unready, Ok }
```

### Verdict rule as coded (`tunnel_health`, table order matters)

process gone → `Dead`; `ready == None` (metrics port 0) → `Ok` (unjudgeable, today's behaviour);
`now - started_at < 90` → `SpawnGrace` (decided BEFORE readiness, so a young connector is never
held to `/ready`, even a ready one); `ready == Some(true)` → `Ok`; otherwise `Unready`.

### Restart and escalation as coded

`supervise_once` skips the whole pass while `RESTARTING` is held (a restart owns the lifecycle for
up to 60 s URL wait + 30 s readiness wait). `Dead` → `auto_restart` (as before). `Unready` and a
QUICK tunnel (empty token) → `unready_restart_due`? then record `unready_restarts+1` and
`unready_restart_at=now` BEFORE `auto_restart_force`, so a panic or a long restart cannot re-fire
on the next tick. `unready_restart_due` = streak 0 → true, else `now - unready_restart_at >=
unready_backoff(streak)`. Named tunnels never enter that branch. `publish_allowed(health)` gates the
heartbeat, i.e. publishing happens only on `Ok`; `Unready` restarts instead.

`auto_restart_inner` keeps the `RESTARTING` gate, `is_starting()`, the 20 s
`restart_attempt_at` cooldown, `kill_leftovers()`, the spawn, the URL wait and the registration;
`force` skips only `!force && pid > 1 && pid_alive(...)`. The quick path now calls
`wait_for_ready(30, …)` before `register_worker_async`, and logs/skips the publish when the
connector never answers `/ready` 200.

### State keys (only these three added)

`unready_since` (first Unready detection of the current episode), `unready_restarts` (forced
attempts in the episode), `unready_restart_at` (clock for the ladder). Cleared to 0 on `Ok` and
after a `Dead` restart, and only written when non-zero, so a healthy tunnel does not rewrite
`state.json` every 30 s.

### Tests (5 new; `cargo test` 566 lib passed)

- `the_health_verdict_table_is_exact` — Dead (with and without readiness), no-metrics → Ok, 89 s
  grace vs 90 s judged, ready+old → Ok, ready+young → SpawnGrace (table order), unready past grace,
  `started_at: 0` cannot claim grace.
- `the_unready_ladder_escalates_and_caps` — 0/120/240/480/900, cap at 99, negative streak waits 0.
- `a_wedged_connector_is_never_republished` — the heartbeat ALONE would publish (changed URL, hours
  since last try), but `Unready` and `SpawnGrace` are not publishable; `Ok` is.
- `a_second_forced_restart_inside_the_cooldown_does_nothing` — two forced attempts 5 s apart: the
  120 s ladder window and the 20 s cooldown both refuse the second; both reopen at 20 s / 120 s.
- `connector_ready_reads_the_ready_endpoint` (`#[tokio::test]`, real loopback sockets, no dev-deps)
  — 200+`"status":200` → `Some(true)`, 503 → `Some(false)`, 200 without the field → `Some(false)`,
  a bound-then-dropped port → `Some(false)`, port 0 → `None`; outer 15 s timeout so a missing accept
  fails instead of hanging the suite. Ran 3x, exit 0 each time (~1.0 s).

### Deviations from the plan / brief, and why

1. **`SpawnGrace` does NOT reset the streak** (the brief says `Ok`/`SpawnGrace` reset). With the
   table's order, `SpawnGrace` occurs for the first 90 s of EVERY replacement, so resetting there
   would make a permanently-unready connector restart every ~90 s forever — the Cloudflare
   quick-tunnel rate-limit storm the ladder exists to prevent. The streak resets on `Ok` (≤90 s
   later for a healthy tunnel) and on a `Dead` restart. Everything else in the escalation matches.
2. **Publishing is `Ok` only, not `Ok | SpawnGrace`.** `SpawnGrace` is only reached when `/ready`
   says NOT ready, and the restart path has just spent 30 s waiting and declined to publish;
   letting the heartbeat write that URL 30-90 s later would undo the "never publish a dead URL"
   rule. The grace still does its own job (a young connector is not restarted).
3. **`connector_ready` returns `Some(false)` for an unreachable metrics port**, per the addendum's
   explicit table and its closed-port test. The plan's rollback paragraph said "unreachable for
   any reason other than an explicit non-200 → Ok"; the two contradict, and the addendum (newer,
   with its own test) wins. A wedged cloudflared's metrics server is unreachable in practice, so
   `Unready` is the right answer; the 90 s grace is what keeps a slow spawn from counting.
4. **`supervise_once` returns early while `RESTARTING` is held.** Not in the plan, but without it a
   tick during the new 30 s readiness wait would probe the OLD metrics port and could record a
   false unready streak against a tunnel that is still being built.
5. The plan's live proof (rewrite `metrics_port` in the live `state.json`) was NOT run: the lead
   withdrew it as unsound, and no process or `state.json` was touched. `--retries 99`,
   `pid_alive()` semantics and `/api/tunnel/status` are unchanged; the status payload literals have
   no diff hunk.

**Review correction (lead, after reviewing the diff):** `tunnel_health` consulted the 90 s grace
BEFORE the readiness value, so a connector that was already serving stayed `SpawnGrace` — held back
from publishing for up to 90 s — while `publish_allowed`'s comment claimed grace was only reached
when `/ready` was not 200; readiness is now asked first, so `Ok` wins however young (also when
`started_at` is missing) and `SpawnGrace` means exactly "young AND not ready". Nothing else moved:
a young unready connector is still `SpawnGrace` (no restart, no streak reset), and the test now
pins ready+30 s and ready+`started_at:0` as `Ok`.

## Deployed and proved on the live instance (readiness gate)

**The gate was run the way `RULES.md` requires, which the earlier units had not done.** Invariant 3
names *tunnel* explicitly: `cargo test --release` is the gate, not `cargo test`. Run with the
documented overrides (`CARGO_PROFILE_RELEASE_LTO=off`, `CARGO_PROFILE_RELEASE_CODEGEN_UNITS=16`):
**566 + 3 + 1 = 570 passed, 0 failed**. The command exits 1 even when green — `RULES.md` says to
read the `test result:` lines, and they are all `ok`.

Two build traps hit in this session, both documented in `RULES.md` and both mine:

- A tuned `cargo build --release` started **while the server was running** stalls against the locked
  exe; the server has to be killed first. It burned ~6 minutes before being killed.
- `cargo build --release` under the tuned profile took **5m 02s**; the LTO link is the cost.

Deployed: tuned `target/release` binary at 19:08:23, server pid 25136 on 8088.

### Live proof 1 — boot resume

Server started with an `enabled` state and a dead recorded pid, no `enable`, no `status` call.
Tunnel back in **4.3 s**: cloudflared 24728, URL `plates-nitrogen-group-have`, `/ready` 200
(`readyConnections:1`), `last_register_ok:true`.

### Live proof 2 — a wedged connector is replaced

Simulated by pointing `state.json`'s `metrics_port` at a closed port while the process stayed alive
(the connector is healthy on its real port; the supervisor's probe is what fails):

```
[11:15:08] tunnel supervisor: cloudflared is alive but not ready, replacing it
           {"next_wait_secs":120,"pid":24728,"ready":false,"streak":1}
```

- replaced in **25.1 s** — one tick
- new cloudflared 10860, new URL `todd-brands-malpractice-active`, `/ready` 200
- state gained exactly `unready_since`, `unready_restarts:1`, `unready_restart_at`

### Live proof 3 — escalation holds

Second fake within the window: **no restart after 80 s**, cloudflared still 10860, streak still 1.
Then the real port was restored and the episode cleared on the next tick (`unready_restarts:0`,
`unready_since:0`) with no restart.

End to end after all three: `75d677-tunnel.pencarimovie.com/api/version` → 302 to
`todd-brands-malpractice-active.trycloudflare.com`, which answers 200.

### The trap in my own test, worth recording

The first simulation attempt did nothing for 100 s and looked like a code bug. It was not: I wrote
`state.json` with `Set-Content -Encoding UTF8`, which on PowerShell 5.1 emits a **UTF-8 BOM**, and
`serde_json` rejects it — so the app read an empty state, saw no `metrics_port` and no `enabled`,
and correctly did nothing. That is silent in both directions: no error, no log line. Write JSON for
this app with `[IO.File]::WriteAllText(..., UTF8Encoding($false))`.

### Documentation mismatches found while reading `README.md`

- `TUNNEL_TOKEN` is documented under Environment Variables as "Cloudflare Zero Trust Named Tunnel
  Token (auto-connects on startup)", but the string appears **nowhere in `src/`**. Nothing reads it,
  so there is no auto-connect — which is the same G1 the supervisor now covers, by a different
  mechanism. Either the doc or the feature is wrong; the doc is what users will believe.
- The README's headline says **"Zero Cloud Relay"**, while the quick-tunnel path routes every
  request through the VPS relay Worker (`*-tunnel.pencarimovie.com` → 302 → `trycloudflare.com`).
  Those two statements cannot both be true, and it is the same tension the named-tunnel design was
  raised to remove.
