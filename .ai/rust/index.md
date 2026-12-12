# rust/ — the desktop client (pencarimovie-server)

`C:\Users\ewangtlex\Desktop\pencarimovie` — package `pencarimovie-server`, version 3.1.9, edition 2024, `src/` 39 modules. It is **the implementation**, not a port of a running file: `backend.php` is dead and must not be used as a reference.

## Modules by job

| job | modules |
|---|---|
| HTTP entry, dispatch | `main.rs`, `routes.rs`, `respond.rs`, `httpc.rs` |
| Telegram transport | `telegram.rs`, `session.rs`, `lanes.rs`, `secret.rs`, `auth.rs` |
| delivery / content | `resolve.rs`, `wp_data.rs`, `download.rs`, `credentials.rs`, `fileid.rs`, `mint.rs`, `thumb.rs` |
| matching | `matcher.rs`, `media_probe.rs` |
| multi-part | `split_index.rs`, `split_remux.rs`, `zip_split.rs` |
| music addon | `music.rs`, `music_addon.rs`, `music_upstreams.rs` |
| platform | `tunnel.rs`, `update.rs`, `tray*.rs`, `cache.rs`, `config.rs`, `diagnostics.rs`, `storage.rs`, `log.rs`, `proc.rs`, `assets.rs` |

## Files that build API calls

`resolve.rs` (27 refs) · `routes.rs` (20) · `credentials.rs` (16) · `download.rs` (10) · `httpc.rs` (9) · `wp_data.rs` (3).

## The one that matters for contents

`routes.rs` is the catalogue surface: it builds `/posts` requests with `category`/`genre`/`year`/`media_type`. If those parameters are dropped upstream, every catalogue shows the same list.

See `../wp/api-contract.md` for the contract, `../rust/build.md` for building.
