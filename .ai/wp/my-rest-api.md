# my-rest-api/main.php — 367 KB, 7,743 lines, 104 functions

30 `register_rest_route()` calls × 2 namespaces = 60 endpoints.

## Read this before changing a route

`ajax_stream_posts()` is the reference for every catalogue listing: it reads `media_type`, `category`, `genre`, `year`, `search`, `limit`, `offset` and builds `(catalog) (genre) (year) (type)` clauses into one Manticore statement. Page 1 emits **no ORDER BY**.

## Permission shapes

- `/posts`, `/search*`, `/stream-files`, `/get-post` — public read
- `/catalog-ids`, `/media-ids`, `/lookup-id` — authenticated (401 for anonymous, same body as WordPress)
- `resolve-*` — credential-checked; a refusal is a 401, never an empty 200

## Traps

- `fastdownloader/v1` is the **legacy alias** nginx does not proxy — it is the fallback path a client can use when a ported route misbehaves.
- `wp_send_json_success()` encodes with `json_encode`: escaped `/`, `\uXXXX`. A Rust port must match the bytes, not the value.
