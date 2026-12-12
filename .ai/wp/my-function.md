# my-function/functions.php — 658 KB, 14,642 lines, 163 functions

Serves every page and every `wp_ajax_*`. Notable: 66 of the "functions" are JavaScript inside inline `<script>` blocks, not PHP.

## Where things are

| concern | look for |
|---|---|
| page render `/link/<code>/<slug>` | `link_request()` |
| page render `/search/<slug>` | `startlist()` |
| AJAX endpoints | `add_action('wp_ajax_*')` |
| catalogue → Manticore clause | `stream_catalog_match_query()`, `stream_genres()`, `ajax_stream_posts()` |
| role/entitlement gates | `check_user_role()`, `user_no_ads`, `free_tier_*` |
| link monetisation (per bot owner) | `if ($ownerid == 5123716955)` block |
| thumbnails | `tgthumb` block, ranks `botapiurl === 'localhost'` first |

## Traps

- `$user_no_ads` is **not** one rule: `/link` gates on `check_user_role(['administrator'])`, `/search` gates on four roles. A member is `false` on one page and `true` on the other.
- The member tiers exist as **capabilities** (`membership`, `penyewarobot`), not timestamps: `membership_time`/`penyewarobot`/`trial_expire` have zero rows in 60 M usermeta rows.
- `share_ref()` is hooked at `:3403` and defined **nowhere in this file** — do not assume its behaviour.
