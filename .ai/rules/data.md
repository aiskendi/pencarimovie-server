# data.md — keys, and the queries the code actually runs

Manticore: `9306` (MySQL protocol) · `9312` (HTTP `/sql?mode=raw`) · MariaDB `3306`, database `wordpress`.

## `tg_file_new` — the catalogue, one row per file

Lookup by **`short_code`** only. Its `id` is the row's own primary key and is used for nothing else. `file_unique_id` is the bridge to holders.

## `tg_file_id` — holders, one row per (file, bot)

`id` is derived, never stored from elsewhere:

```rust
create_id(&format!("{uid}{ftype}{fsize}{bot}"))   // crates/resolve/src/serve.rs:2247
```

```sql
-- does bot B hold it?
SELECT file_id FROM tg_file_id WHERE id = <create_id(uid||ftype||fsize||bot)> LIMIT 1

-- who holds it at all?  (add size + type: uid alone is not the identity)
SELECT bot_id FROM tg_file_id
 WHERE file_unique_id='<uid>' AND REGEX(file_unique_id,'^<uid>$')
   AND file_size=<fsize> AND file_type='<ftype>' LIMIT 300
```

`tg_file_new.id` joined to `tg_file_id.id` returns **zero rows for every code** — a wrong join that reads as "no holders exist". It cost an hour once.

## Reading a failure

| symptom | means | fix |
|---|---|---|
| no `tg_file_new` row | unknown code | — |
| row, no `tg_file_id` rows | never registered | mint |
| holders, `MEDIA_EMPTY` on send | copy gone from that account | try another holder / mint |
| `biz_flood` 429 | sender rate-limited (`retry_after` up to 30k s) | wait or rotate |
| `persist_error … 9312` | mint delivered, write failed | see `resolve.md` |

`wp_url_shorten` is **legacy**: do not read it for identity.
