# Subagents — who is doing what

**One unit of work, one subagent.** The lead routes, dispatches and reads journals;
it does not build. That keeps the lead's context small enough to hold the whole map,
which is the only reason this folder works.

**The live registry is not here.** It is
`~/bot-app/rust/research/subagents.md` on the VPS — one table, one place, so two copies
cannot drift apart. Read it before starting anything:

```sh
ssh -n admin@159.195.95.182 'cat ~/bot-app/rust/research/subagents.md'
ls ~/bot-app/rust/research/journal/          # one file per subagent, its findings
```

This file is the protocol. That one is the state.

## A brief is paths, not prose

Every brief names, and only names:

1. `~/bot-app/rust/research/README.md` — the router, read first, always.
2. The 2-4 ledger files that matter for the unit.
3. The exact files the subagent may **write**. Everything else is read-only.
4. Definition of done, as a command and a number.
5. The decision branches, pre-decided — a subagent cannot ask the human.

Never paste source, diffs or logs into a brief. If it needs the code it reads the code;
the brief says which file and which line range. A pasted diff is context the lead pays
for twice.

## The rules a subagent works under

1. **Read the router, then only the named files.** No exploring the tree.
2. **Write only what you own.** If a fix belongs elsewhere, hand it off in the journal.
2. **Journal as you go** — `~/bot-app/rust/research/journal/<id>.md`, one entry per
   attempt: the command, the number, the conclusion. The lead reads this, not your chat.
4. **A red result is a claim until the harness is clean.** `pkill -f "php -S 127.0.0.1:" ;
   rm -f /tmp/bot-cases-stack.pid`, re-run, then believe it. Instrument to a **file** —
   streams get captured and suppressed — and read the **diff**, never the byte total. A
   stale scratch stack has faked two mismatches in this project.
5. **Never route an unported path.** Record from the loopback original → diff → 0 hunks →
   only then move a URL. No live toggling while debugging.
6. **`app record` rewrites `rust/app-cases/`.** Back it up with the exact timestamped path
   first, and never let two agents record at once — one owner per directory.

## Serialisation

Two things may not be concurrent, whatever the registry says:

- **`app record`** — it wipes and rewrites `rust/app-cases/`.
- **`src/` edits** — one owner at a time, or the diffs are unreadable and the tests lie.

Investigations (read-only, journal-only) can run alongside a code unit freely.

## Reporting to the human

The registry, the numbers from the journals, and which units are still open. Not the diffs.
