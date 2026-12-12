# mu-plugins — the layer under everything

| file | does |
|---|---|
| `telegram-webhook.php` | webhook entry, sets globals, includes `parse3.php`, answers 404 to a bad secret |
| `zz-traffic-tap.php` | the traffic tap used for recordings |
| `zz-cors-local-player.php` | allows `127.0.0.1:8088` / `localhost:8088` as a REST origin (desktop player) |
| `trace-deprecated-skip-link.php` | deprecation trace |

## Things that bite

- A bad or missing `X-Telegram-Bot-Api-Secret-Token` answers **404**, not 401 — deliberate, so a caller learns nothing.
- CORS: WordPress sends `Access-Control-Expose-Headers` and `Allow-Headers` for these routes but **no `Allow-Origin`**, which is why the desktop player needed an explicit filter. Its requests also bypass the fastcgi cache for the same reason (a cached response has no origin header).
