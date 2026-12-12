# mistakes.md — every failure and the rule it produced

Read before changing routing, a query, or a service. Append; never rewrite.
The server copy is `~/bot-app/rust/research/mistakes.md` (31 entries); this is the
same list, kept beside the client and plugin trees because the same traps recur here.

## Routing before porting

| what happened | why it looked fine | rule |
|---|---|---|
| `catalog-ids` routed as a 401 stub | it answered | route only after recorded cases **and** a byte `cmp` |
| `/posts` routed reading only `limit`/`offset` | 200, valid JSON | diff the PHP handler's parameters against ours |
| webhook routed with bot-sender guards unported | 78 cases green | cases cover what you recorded, not what traffic does |
| blanket `sed 8091→8081` also rewrote `/rust-test/` | nginx -t passed | list every hit before a bulk replace |

## Wrong query, wrong conclusion

| what happened | rule |
|---|---|
| joined `tg_file_id.id` to `tg_file_new.id` → 0 rows | `tg_file_id.id = create_id(uid\|type\|size\|bot)` |
| a query returning the same answer for every input | that is a broken query, not a finding |
| Manticore `LEFT()` / unknown column | `DESC <table>` first — Manticore is not MySQL |

## Misreading evidence

| what happened | rule |
|---|---|
| `ORIGIN_BUSY` treated as a server error | it is the client's label (`src/httpc.rs:280`) for a 503 |
| called a file "dead" | verify with `sendDocument` from each holder before concluding |
| `app replay` green read as production parity | replay runs the door; nginx serves the handler — `cmp` |

## Harness traps

| what happened | rule |
|---|---|
| `cmd-*` cases failed | replay needs `scripts/app-original/replay-webhook-build.sh` |
| parity reported "other vs other" | it sent no `Host`; the service answers 400 without `pencarimovie.com` |
| session case replayed unattended | it replays as a guest and silently fails |
| `app record --inputs` wiped cases | back up `rust/app-cases/` first |
| `skeleton.py --write` clobbered curated `link.skel` | hand-edit the curated skeleton, never `--write` |
| live-data case pinned an exact count | refresh from the original and say so |
| briefed a byte `cmp` against `:8091` while the fix was uncommitted worktree code — tests green, source correct, yet no 200 could exist | compare a **build**, not a source tree: `ps -o lstart` + exe mtime + `git show HEAD:<file>` before writing the probe. Order is build → deploy → **then** cmp; a pair test is the last step, never the first |
| nearly owned the 23:00 timeout spike because it began 90 s after my 22:58 nginx reload | check the 5-minute bucket that *straddles* the change and the traffic share first: 22:55 already held 222×503 and music was 23 of 42,634 requests |

## Service discipline

| what happened | rule |
|---|---|
| restarting Manticore at load 58 wedged it ~5 min | never restart manticore/mariadb/php-fpm/nginx on a busy box |
| stopping retired worker units stopped all minting | ask who consumes a queue before stopping its consumer |
| a synthetic webhook update with the real secret | probe with a **bad** secret (expect 404) |
| a command enabled bot-app as a side effect | one command, one effect; re-check `is-enabled` after any edit |
| disk full → Manticore answered 200 with 0 bytes | check `df -h` before blaming code |
| `backend.php` used as a reference | it is dead; `main.php` is the reference |

## Tunnel and process liveness (2026-12-10)

| what happened | why it looked fine | rule |
|---|---|---|
| `75d677-tunnel` redirected to a dead `trycloudflare.com` for ~13 h | server and cloudflared were both alive, and `pid_alive()` said so | **a live process is not a working tunnel.** cloudflared's `/ready` answered 503 the whole time while its retry delay grew to `2h16m32s`. Watchdog on readiness (`/ready` `"status":200`), never on the process table; `pid_alive()` may only ADD liveness, so it can never report a wedged connector |
| the heartbeat re-registered the dead URL for hours (`accepted:true`) | the relay answered OK, so the mapping looked fresh | **never publish a URL the connector cannot serve.** A fresh-looking mapping to a dead host is worse than a stale one: it hides the fault and keeps clients pointed at it |
| a fake-wedge test did nothing for 100 s and looked like a code bug | the file was valid JSON to PowerShell | `Set-Content -Encoding UTF8` on PowerShell 5.1 writes a **BOM**, and `serde_json` rejects it — the app read an empty state and silently did nothing. Write JSON with `[IO.File]::WriteAllText($p, $j, UTF8Encoding($false))`, and confirm byte 0 is not `EF` |
| a tuned `cargo build --release` ran ~6 min and never finished | it looked like a slow LTO link | the running server holds `pencarimovie-server.exe` open on Windows, so the link cannot replace it. Kill the server first — `RULES.md` "The fast gate" says so, and `cargo test --release` is the gate for tunnel changes, not `cargo test` |
