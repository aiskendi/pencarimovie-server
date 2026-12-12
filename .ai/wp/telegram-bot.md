# telegram-bot — the webhook, 291 KB / 5,156 lines

Entry: `mu-plugins/telegram-webhook.php` sets `$token`, `$bot_id`, `$botusername` and includes `parse3.php`. WordPress never loads this plugin.

`parse3.php` defines only 3 functions; its size is one `try {}` with ~100 sequential `if` branches, in order. Port the **branch**, never the file.

## The include graph (this is the contract)

```
parse3.php
├── includes/class-free-tier.php        21 free_tier_* functions
├── includes/class-notifyme.php         14 notifyme_*
├── includes/handler-admin-commands.php inline script, 17 admin commands
├── inline2.php                         + tgfile_packaging_* (guarded)
├── includes/handler-guest-message.php  + same two fns, different bodies
├── includes/handler-forcejoin.php      inline script
├── inc/pcommand.php                    6 fns + 64 commands
│   └── includes/command-membership.php 13 membership commands
├── includes/handler-getfile.php        callback + delivery
└── includes/handler-search.php         + 1 fn
```

`inline2.php` and `handler-guest-message.php` both declare `tgfile_packaging_search_query()` / `tgfile_packaging_shortcode()` under `function_exists` guards with **different bodies** — a port must pick one deliberately.

## Trap

131 commands live in these includes. Moving the webhook without them silently disables all of them — that happened once.
