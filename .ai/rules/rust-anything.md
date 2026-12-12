# rust-anything — use the tool, not a markdown guess

The point of the tool is that a port is *proven* against the original, not described. Any change that alters behaviour goes through it.

## The binary

```
VPS:  ~/tools/ra/node_modules/rust-anything/binaries/linux-x64/rust-anything
```

## When to use which command

| you are about to | run first |
|---|---|
| port a function/section | `analyze <repo>` → pick a unit → `bridge` → `record` → `diff` → `gate` |
| change a whole-app route | `app replay .` (the case set is the contract) |
| add a route to the live proxy | `app record` (from the loopback original) **before** switching |
| check a port is done | `gate <crate>` — fmt, clippy, test, no stubs, behaviour matches |
| find what changed upstream | `map <repo>` — flags `changed_upstream` |

## The replay invocation that matches this repo

```sh
cd ~/bot-app
rust-anything app replay . --build "env NO_PROXY=127.0.0.1,localhost \
  PM_WEBHOOK_SECRET=scratch-webhook-secret rust/app/target/debug/bot-app"
```

Session-dependent page cases live in their own root and do **not** run under that command — they need `scripts/pages/logged-in.sh`, which mints a session and restores `session_tokens` byte-identically. A green `app replay` says nothing about them.

## Rules learned the hard way

1. **Replay green does not mean production matches.** Replay exercises the door; nginx serves the handler. `cmp` the deployed handler against the loopback original.
2. **Never switch a route before its cases exist.** Two routes were switched early (a 401 stub, a pagination-only handler) and both silently dropped behaviour.
3. **One body builder, two callers** (`src/http/bodies/`): the handler and the unit call the same function, so they cannot drift.
4. **A case that needs a session cannot live in the unattended set** — it replays as a guest and fails its own page.
