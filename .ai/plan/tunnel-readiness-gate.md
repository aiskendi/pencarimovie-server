# Readiness gate — a wedged cloudflared must be replaced, not believed

Status: plan, approved to build. Scope: `src/tunnel.rs` only, plus the spawn site if needed.

## The failure this fixes (measured 2026-12-10, not theorised)

`75d677-tunnel.pencarimovie.com` redirected to a dead quick tunnel for ~13 hours while
**both processes stayed alive**:

- cloudflared pid 22760 lost its edge connection at `06:17Z`, then slept between retries on a
  doubling timer: `17m4s` → `34m8s` → `1h8m16s` → **`2h16m32s`**.
- Its metrics `/ready` answered **503** for that entire window.
- `pid_alive()` (`src/tunnel.rs:694`) returns true when `/ready` says `"status":200`, but on
  anything else it falls through to the process table — and the process existed. So
  `restart_due()` stayed false and the supervisor never touched it.
- The 15-minute heartbeat then re-registered the SAME dead URL (accepted `07:04Z`), so the relay
  held a fresh-looking mapping to a hostname Cloudflare had already stopped publishing.

Root cause in one line: **process liveness was used as a proxy for tunnel usability, and the one
signal that could tell them apart was only ever used to add confidence, never to subtract it.**

## What changes

All in `src/tunnel.rs`. No new dependency, no wire-contract change.

### 1. A separate readiness probe

```rust
/// Some(true) ready, Some(false) not ready, None unjudgeable (no metrics port).
async fn connector_ready(metrics_port: u16) -> Option<bool>
```

Reuses `local_http_get` against `http://127.0.0.1:<port>/ready` and requires `"status":200`.
Deliberately **not** folded into `pid_alive`: that function's answer is used for kill/leftover
logic and the status payload, and both must keep meaning "the process is there".

### 2. A pure health verdict

```rust
fn tunnel_health(process_alive: bool, ready: Option<bool>, started_at: i64, now: i64) -> Health
// Health: Dead | SpawnGrace | Unready | Ok
```

| condition | verdict |
|---|---|
| process gone | `Dead` |
| readiness unknown (no metrics port) | `Ok` — cannot judge, keep today's behaviour |
| `now - started_at < 90 s` | `SpawnGrace` — a fresh connector is legitimately unready |
| `ready == Some(true)` | `Ok` |
| otherwise | `Unready` |

### 3. Restart on `Unready`, escalated so an outage cannot become a storm

A new tunnel means a new `trycloudflare` hostname and a new Cloudflare quick-tunnel registration,
and Cloudflare rate-limits those — so the first detection must be fast and the repeats must back off.

- first `Unready` (`unready_restarts == 0`) → force-restart immediately.
- later ones → wait `unready_backoff(streak)`: **120 s, 240 s, 480 s, capped at 900 s**, measured from
  the last forced attempt.
- `Ok` / `SpawnGrace` / a `Dead` restart → reset `unready_restarts` to 0.

New state keys only: `unready_since`, `unready_restarts`, `unready_restart_at`.

### 4. A forced restart path

`auto_restart` returns early while `pid_alive` is true. Add `auto_restart_force(server_port)` (or a
`force: bool` parameter) that skips **only** that one early return and keeps everything else: the
`RESTARTING` guard, `is_starting()`, the 20 s `restart_attempt_at` cooldown, `kill_leftovers()`,
spawn, URL wait, and registration.

### 5. Never publish a URL the connector cannot serve

- `supervise_once` runs the heartbeat **only** on `Ok`/`SpawnGrace`. On `Unready` it restarts
  instead — republishing a dead URL is what made the mapping look healthy overnight.
- The post-spawn registration (in the restart path) waits for readiness, bounded to ~30 s, and
  skips the publish if the connector never becomes ready, leaving the previous mapping alone rather
  than overwriting it with a URL that does not answer.

## Explicit non-goals

- **`--retries 99` stays.** Lowering it would make cloudflared exit so the supervisor respawns,
  which sounds tidier but changes spawn behaviour and interacts with `wait_for_url` at enable time.
  The readiness gate already bounds recovery; revisit only if measurement shows it is not enough.
- `pid_alive` semantics unchanged, `/api/tunnel/status` values unchanged (its key set is pinned by a
  test and the dashboard polls it every 1.5 s).
- Named tunnels untouched — their hostname is fixed server-side, so a restart does not rotate it.

## Tests

Pure, no sleeping, no network:

1. `tunnel_health` truth table: dead, no-metrics, grace boundary at 89/90 s, ready, unready.
2. `unready_backoff` ladder: 120 / 240 / 480 / 900, capped, and streak 0 never waits.
3. The heartbeat is never due while `Unready` (composed predicate, not the whole loop).
4. A forced restart does not clear the `restart_attempt_at` cooldown (i.e. two forced calls 5 s
   apart restart once).

## Definition of done

- `cargo test` exit 0, 0 failed, count ≥ 565 plus the new tests.
- `cargo build` clean, no new warnings.
- `git diff --stat` limited to `src/tunnel.rs` (and `src/main.rs` only if the spawn site must change).
- Live proof on the running instance: rewrite `metrics_port` in `state.json` to a dead port while
  the process is alive — the supervisor must log the unready verdict and replace the tunnel within
  ~2 minutes, with a new URL, a fresh registration, and the relay following it. Then confirm a
  second simulated wedge does not restart inside the 120 s escalation window.

## Rollback

The change is additive behind a verdict: if `metrics_port` is 0 or `/ready` is unreachable for any
reason other than an explicit non-200, the verdict is `Ok` and behaviour is exactly today's.
Reverting is `git checkout src/tunnel.rs`.
