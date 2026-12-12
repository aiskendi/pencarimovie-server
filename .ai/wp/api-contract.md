# The API contract the client depends on

Base paths the desktop client and Mini App use:

```
/wp-json/pencarimovie-server/v1/{version,search,search-files,search-music,posts,
                                post-files,get-post,stream-files,lookup-id,
                                media-ids,report-diagnostic,catalog-ids,resolve-file}
/wp-json/fastdownloader/v1/*        legacy alias, same handlers
```

## Invariants

- **`/posts` takes `media_type`, `category`, `genre`, `year`, `search`, `limit`, `offset`.** A handler that reads only `limit`/`offset` returns the newest page for every catalogue — that was a real regression: all 64 catalogues looked identical.
- **`category` is a country/language slug** (`malay`, `indonesian`, `korea`, `anime`, …) or `popular`; an unknown slug returns `{"success":true,"data":[]}`.
- **JSON is PHP's `json_encode`**: escaped `/`, `\uXXXX` for non-ASCII, keys in insertion order. `serde_json` output is not the same bytes.
- **`resolve-file` is a different animal**: it returns a playable URL, answers 503 when delivery fails, and has no business answering 200 with an empty body plan.

## Client-side labels that lie

`{"error":"ORIGIN_BUSY","retry_after":5}` is produced by **the client** (`src/httpc.rs:280`), not the server. It is the client's own label for a 503, and the `retry_after` is invented. When you see it, look at the server's resolve status codes, not at the client.
