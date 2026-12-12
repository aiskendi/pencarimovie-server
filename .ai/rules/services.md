# rules/services.md — what may be restarted

Read before touching any service.

```
nginx          reload (-s reload) is fine; restart only if asked
php8.3-fpm     reload, not restart
mariadb        never on a busy box; state the load and ask
manticore      never; a SIGTERM at load 58 once wedged searchd for ~5 min
bot-app        now disabled — nothing routes to it
resolve-rust   serve (:8099) + workers 1-4 are the resolve path
```

## The rule

State `cat /proc/loadavg` before any restart, say what goes down and for how long, then wait for an explicit instruction. Above roughly one runnable thread per core, the answer is "not now".

## Known topology (2026-12-08)

```
resolve-file / resolve-files   →  resolve-rust 127.0.0.1:8099
everything else /wp-json/…     →  PHP
webhook POST /?bot_id=         →  PHP (mu-plugin → telegram-bot/parse3.php)
/link/, /search/               →  PHP
```
