# wp — the three plugins

| plugin | entry | serves |
|---|---|---|
| `my-function/functions.php` | WordPress loads it every request | every page, every `wp_ajax_*`, theme output, i18n |
| `my-rest-api/main.php` | WordPress plugin | `/wp-json/{pencarimovie-server,fastdownloader}/v1/*` |
| `telegram-bot/parse3.php` | **not** loaded by WordPress — only by the webhook mu-plugin | one Telegram update per request |

Sizes: `functions.php` 658 KB / 14,642 lines · `main.php` 367 KB / 7,743 lines · `parse3.php` 291 KB / 5,156 lines.

## The include graph matters

`parse3.php` includes ~9 files that are **scripts, not libraries** — `handler-admin-commands.php`, `handler-forcejoin.php`, `handler-getfile.php` define zero functions and act on include. `inc/pcommand.php` holds 64 commands as bare `if`s. Moving the webhook without them is how 131 commands went silent once.

`my-function` is also the shared library: `telegram-bot` and `my-rest-api` both load pieces of it (`class-free-tier.php` by both, `kw-or-match.php` by `main.php`).

## Which file to read

- rendering a page or an AJAX response → `my-function.md`
- an API the client or Mini App calls → `my-rest-api.md`
- a bot message, command or callback → `telegram-bot.md`
- cookie/cache/security headers → `mu-plugins.md`
