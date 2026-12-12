# Building the client

```
cargo build --release          # target/release/pencarimovie-server
```

Pinned families: `rustc 1.99.1`, edition 2024, `axum 0.8`, `grammers` for MTProto. Version lives in `Cargo.toml` (`3.1.9`).

## Two API servers — never mix them

Every bot carries `botapiurl`: **`cloud` (14,497 bots) or `localhost` (1,149)**. A `file_id` is valid only on the server that minted it; a local id sent to `api.telegram.org` answers `MEDIA_EMPTY`. The local server here is `127.0.0.1:8880`.

The client's own server listens on `127.0.0.1:8088` (`/manifest.json`, `/catalog/…`, `/api/health` is not a route).

## Trap

`/api/download` is the client's local endpoint; when its upstream resolve fails it reports `{"error":"ORIGIN_BUSY"}` — a client-side label for a server 503, with a `retry_after` the client invents.
