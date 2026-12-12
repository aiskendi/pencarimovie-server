# .ai — load only what the task needs

**Every new session and every subagent reads this file first, then one index, then one leaf.**
Never load two areas at once; they overlap in ways that mislead.

| task | load | skip |
|---|---|---|
| change a WordPress plugin (pages, AJAX, REST) | `wp/index.md` + the one leaf it names | all of `rust/` |
| change the desktop client or its API calls | `rust/index.md` + `wp/api-contract.md` | `wp/*` beyond the contract |
| debug a stream that will not play | `rules/resolve.md` + `wp/api-contract.md` | page/theme docs |
| touch the database or Manticore | `rules/data.md` | UI docs |
| anything that restarts a service | `rules/services.md` **first** | — |
| anything that changes routing, a query or a service | `rules/mistakes.md` — 32 failures and the rule each produced | — |
| port, record or verify behaviour | `rules/rust-anything.md` — run the tool | ad-hoc curl scripts |
| hand work to a subagent, or pick work up | `rules/subagents.md` + the live registry in `~/bot-app/rust/research/subagents.md` | the whole tree |

## Live ownership (2026-12-08 13:15)

```
POST /?bot_id=  (webhook host)   bot-app   /api/tg/webhook
/wp-json/…/v1/{version,posts,search,search-files,search-music,
               post-files,get-post,stream-files,lookup-id,
               media-ids,report-diagnostic}   bot-app  /api/*
resolve-file / resolve-files     resolve-rust   127.0.0.1:8099
/link/, /search/                 PHP            my-function/functions.php
every other /wp-json/…           PHP            main.php
bot-app                          ACTIVE and serving the two blocks above
```

Gates: `app replay` 78/78 · `cargo test` 731 · `precutover-check.sh` READY ·
`parity.py` 27 SAME / 0 DIFF.
## The layout

```
.ai/
  README.md              this file — the router
  wp/
    index.md             the three plugins and how they relate
    api-contract.md      what the client calls, and the byte-level contract
    my-function.md       pages, AJAX, theme, i18n
    my-rest-api.md       the REST surface
    telegram-bot.md      the webhook and its includes
    mu-plugins.md        the mu-plugin layer
  rust/
    index.md             the desktop client's modules
    build.md             building, versions, packaging
  rules/
    subagents.md         one unit, one subagent — briefs, journals, serialisation
    services.md          what may be restarted, and when
    data.md              tables, keys, the queries the code runs
    resolve.md           stream resolves: diagnosis in three commands
    rust-anything.md     analyze / bridge / record / diff / gate / app replay
    mistakes.md          every failure and the rule it produced — read before changing anything
```

## Rules that apply to everything

1. **PHP is the reference.** A port is correct only when it returns the same bytes; `app replay` green does not prove production, `cmp` does.
2. **Never restart nginx, PHP-FPM, MariaDB, Manticore, or bot-app on a busy box.** State `cat /proc/loadavg`, say what goes down, ask.
3. **A query is only valid if it is the one the code runs.** Do not invent joins — see `rules/data.md`.
4. **An entry point is its include graph.** `parse3.php` without `inc/pcommand.php` is a different program.
5. **Prove behaviour with rust-anything, not with a curl pair.** `analyze` → `record` → `diff` → `gate`.
6. **Never route a path that is not ported.** A route moves only after its recorded cases and a byte comparison agree; otherwise it stays on PHP.

## For subagents

Read `.ai/README.md`, then `rules/subagents.md`, then the one leaf your brief names. Do
not read the whole folder. If your brief does not name a leaf, say so in your journal and
work from the router rather than loading everything.

Every unit of work is a subagent; the lead only routes and reads journals. The registry —
who is in flight, what each owns — is `~/bot-app/rust/research/subagents.md` on the VPS,
with one findings file per agent under `~/bot-app/rust/research/journal/`. It is kept in
one place on purpose: two registries drift, and a drifted registry is worse than none.


