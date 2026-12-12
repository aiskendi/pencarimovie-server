# resolve.md — a stream will not play, in three commands

`ORIGIN_BUSY` is the client's own label for a 503. Never debug the client first.

```sh
# 1 does the row exist?
mysql -h127.0.0.1 -P9306 -N -e "SELECT short_code,file_type,file_size,file_unique_id \
  FROM tg_file_new WHERE short_code='<code>'"

# 2 who holds it? (uid + type + size, not uid alone)
mysql -h127.0.0.1 -P9306 -N -e "SELECT bot_id,message_id FROM tg_file_id \
  WHERE file_unique_id='<uid>' AND file_size=<size> AND file_type='<type>'"

# 3 what did the last attempt do?
journalctl -u resolve-rust-serve --since "10 min ago" | grep "<code>"
```

## The three classes, from the logs

```
biz_refused  400 MEDIA_EMPTY     the holder's copy is gone
biz_refused  0                   no candidate at all
biz_flood    429                 the sender is rate-limited (retry_after can be hours)
```

## Facts worth keeping

- A `file_id` belongs to the bot that received it — another bot cannot send it, and a third bot cannot copy a message it never received. Only the **sender** can `copyMessage` from its own chat (verified end to end).
- `business_connection_id` must **not** be added when messaging a connection's owner: Telegram answers "messages must not be sent to self".
- `botapiurl` splits the fleet: a `file_id` minted on the local server (`127.0.0.1:8880`) is unknown to `api.telegram.org`.
- `resolve-rust-serve` needs the `resolve-rust-worker@N` units running, or nothing mints and dead copies never refresh.
