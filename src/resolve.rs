//! Port of the `resolve` group, backend.php:3397-3967 and 4196-4470:
//! `fd_resolve_cache_store`, `fd_resolve_shortcode_cached`,
//! `fd_save_resolve_cache`, `fd_invalidate_resolve_cache`,
//! `fd_resolve_shortcode_fresh`, `fd_resolve_shortcode_concurrent`,
//! `fd_resolve_shortcode`, `fd_resolve_shortcodes_batch`,
//! `fd_warmup_resolve_batch`.
//!
//! The same 2h expiry (Telegram `file_reference` tokens die), the same 10 s fresh
//! memo, the same "poll 3x with force=1&nocache=1" retry ladder and the same
//! "not found for this request" short-circuit.
//!
//! Storage is [`crate::cache`] (L1 memory + redb), keyed `resolve` / `resolve_fresh`
//! on `short_code:bot_id` Ã¢â‚¬â€ a file id is **bot-specific**, so the bot is part of
//! the key. The old `resolve_cache_<md5>.json` files and the unbounded
//! `Mutex<HashMap>` are gone (the latter never evicted).

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use serde_json::Value;
use futures_util::stream::{FuturesUnordered, StreamExt as _};

use crate::cache;
use crate::config::wp_api_base;
use crate::httpc::http_json_h_status_body;
use crate::log::log;
use crate::session::{get_bot_id, get_bot_pool, pick_pool_bot};
use crate::storage::now;

/// Resolved rows do not expire on a timer. The downloader reads the cached
/// message and rebuilds its `file_reference`, so the original id's one-hour
/// reference lifetime is no longer a reason to throw the row away. The resolve
/// cache is bounded by cache capacity instead: L1 by its shard limits and the
/// periodic sweep trims the L2 prefix to its max-row limit, oldest first.
const RESOLVE_TTL: i64 = cache::NO_TTL;
/// The "one refresh per burst" memo the player's parallel Range requests share.
const FRESH_MEMO_TTL: i64 = 10;
/// How long a FAILED prewarm resolve suppresses a retry for that code.
///
/// Without it every `/stream` re-attempted the same 12 unresolvable codes: the
/// stress run recorded ~4 400 L1 misses and ~1 700 background resolve attempts in
/// one 12 s pass, all for codes the origin had already refused, and the extra
/// origin traffic is exactly what makes a Play slow. 60 s is short enough that a
/// newly indexed file still warms on the next browse.
///
/// ONLY a proven absence (`ok:0` + "File not found") may set this. A code the
/// origin merely QUEUED ("Enqueued for background warmup" / "Deferred (warmup
/// paced)") is not missing Ã¢â‚¬â€ suppressing it for 60 s is how the one row a viewer
/// taps stays cold.
const RESOLVE_MISS_TTL: i64 = 60;

/// How many short codes ONE `/resolve-files` request may carry.
///
/// The origin hard-caps the batch at 50 (`array_slice($short_codes, 0, 50)`,
/// main.php:5553) and SILENTLY DROPS the rest Ã¢â‚¬â€ so this must never exceed it.
/// 50 is also what the origin's own caller uses, and the batch endpoint is cheap
/// by construction (Redis per code + three batched Manticore queries for the
/// whole set), so a bigger payload costs the origin almost nothing extra while
/// saving a round trip.
pub const BATCH_CHUNK: usize = 50;

/// Client-side memo for a finished batch answer.
///
/// Two tabs opening the same title, or a re-open inside a minute, currently
/// re-hit a signed endpoint: every origin call carries a fresh PM-Auth
/// nonce/proof (httpc.rs) and a `fastdownloader_api_record_usage()` write
/// (main.php:5517), so request COUNT is the cost, not payload. 90 s is long
/// enough to collapse a browse burst and short enough that a newly indexed
/// file still appears.
const BATCH_MEMO_TTL: i64 = 90;

/// Memo TTL when the answer was mostly "queued at the origin".
///
/// Measured live: three codes came back `Enqueued for background warmup`, the
/// origin's drain warmed them seconds later, and a 90 s memo kept handing the
/// stale "queued" answer back Ã¢â‚¬â€ so the list never picked up the ids it had just
/// been given. A queued answer is a PROMISE, not a result, so it is memoised only
/// long enough to collapse the burst that produced it.
const BATCH_PENDING_MEMO_TTL: i64 = 15;

/// The ORIGIN'S OWN PENDING CAP, kept for reference.
///
/// This is NOT a per-request limit (see [`BATCH_CHUNK`]) and it no longer clamps
/// the lane warm pass (`lane_warm_code_cap()` defaults to all codes). It mirrors
/// `TGFILE_PREWARM_MAX_PENDING` (core-files.php:5332), which is 40 and keeps the
/// NEWEST codes:
///
/// ```php
/// $pending = array_values(array_unique(array_merge($list, $pending)));
/// if (count($pending) > $max_pending) { $pending = array_slice($pending, 0, $max_pending); }
/// ```
///
/// So anything past the first 40 of a pass is DISCARDED on arrival. Measured
/// before this cap: browsing seven episodes of one series pushed 83+79+67+66+58+
/// 73+68 = 494 codes into a 40-slot queue Ã¢â‚¬â€ ~92 % of the upload discarded, and each
/// episode evicting the previous episode's queue. Sending 40 produces the identical
/// warm set with half the chunks and 43 fewer Redis/Manticore lookups per request.
///
/// 40 is still 3.3Ãƒâ€” the old `PREWARM_LIMIT` of 12, and it is the most the origin
/// can hold anyway.
#[allow(dead_code)]
pub const PREWARM_HARD_CAP: usize = 40;

fn miss_key(short_code: &str, bot_id: &str) -> String {
    cache_key(short_code, bot_id)
}

/// `PM_FRESH_FIRST=1` enables the cold-miss mint rung (off by default).
///
/// Measured 2026-11-25: for a code that is cold everywhere the mint is a real
/// relay (1.7-3.5 s), so it only front-loads the same cost and adds one call when
/// it fails. For a code that is warm at the origin, the plain ask already answers
/// from the stored row in ~0.2 s, so there is nothing to win either. The rung stays
/// available for a caller that expects mostly warm-but-stale codes.
fn fresh_first_enabled() -> bool {
    match std::env::var("PM_FRESH_FIRST") {
        Ok(v) => {
            let v = v.trim().to_ascii_lowercase();
            v == "1" || v == "true" || v == "on" || v == "yes"
        }
        Err(_) => false,
    }
}
fn cache_key(short_code: &str, bot_id: &str) -> String {
    format!("{}:{}", short_code, bot_id)
}

fn has_id(v: &Value) -> bool {
    let a = v.get("file_id_mt").and_then(|x| x.as_str()).unwrap_or("");
    let b = v.get("file_id").and_then(|x| x.as_str()).unwrap_or("");
    !a.is_empty() || !b.is_empty()
}

/// The file id a resolve answer names, or empty.
fn answer_id(v: &Value) -> String {
    ["file_id_mt", "file_id_tmp", "file_id"]
        .iter()
        .map(|k| jstr(v, k))
        .find(|s| !s.is_empty())
        .unwrap_or_default()
}

/// True when the answer names an id DIFFERENT from the one the caller already
/// holds. A refresh that answers the same id is not a refresh: Telegram just
/// refused that reference, so it must neither be memoised as the 10 s
/// "resolve_fresh" answer nor be reused from the memo when the caller holds that
/// same id (otherwise the next attempt hits the memo, sees the same id, and the
/// download gives up with ORIGIN_BUSY).
fn names_new_id(v: &Value, held: Option<&str>) -> bool {
    let id = answer_id(v);
    if id.is_empty() {
        return false;
    }
    match held.map(str::trim).filter(|s| !s.is_empty()) {
        Some(h) => id != h,
        None => true,
    }
}

/// `fresh=1` answered with a MESSAGE to read instead of a file_id.
///
/// The origin names the message `saving_do_action()` recorded for the send, so the
/// caller renews the reference with `messages.getMessages` Ã¢â‚¬â€ a read, not a relay
/// send. Such an answer is a RESULT, not a miss: the retry ladder must stop on it
/// and the byte path must turn it into a target.
fn reads_message(v: &Value) -> bool {
    v.get("use_message_id").and_then(|x| x.as_i64()) == Some(1)
        && v.get("src_message_id").and_then(|x| x.as_i64()).unwrap_or(0) > 0
}

/// Only a resolved id is worth keeping: an error body must never be cached, or the
/// next request would replay it for two hours.
pub fn resolve_shortcode_cached(short_code: &str, bot_id: &str) -> Option<Value> {
    let key = cache_key(short_code, bot_id);
    let hit = cache::get("resolve", &key)?;
    // Two origin answers carry an id but NOT the catalog metadata:
    //   Ã¢â‚¬Â¢ `/resolve-files` (batch) Ã¢â‚¬â€ `ok/short_code/file_id_mt/bot_id` only;
    //   Ã¢â‚¬Â¢ `/resolve-file`'s stale-refresh branch Ã¢â‚¬â€ `refreshed:1` + the id, no
    //     `title`.
    // Cached as a "resolve" they are ids with nothing attached, and every
    // metadata consumer breaks: `/eclipse/stream/<code>` answered
    // `{"error":"Track not found"}` in **4.6 ms** for a code the origin resolves
    // perfectly. A real resolve always knows the size AND the file name, so
    // anything less is a MISS and gets resolved again.
    if has_id(&hit) && file_size_of(&hit) > 0 && !title_of(&hit).is_empty() {
        Some((*hit).clone())
    } else {
        None
    }
}

fn jstr(v: &Value, key: &str) -> String {
    v.get(key).and_then(|x| x.as_str()).unwrap_or("").trim().to_string()
}

/// The name a resolve is USABLE by: `title`, else `file_name`.
///
/// A stale-refresh answer (`refreshed:1`) carries the fresh id and the real
/// `file_size`, but its `title` comes from `tg_file_new` and music rows simply do
/// not have one. Requiring `title` alone dropped those ids on the floor: the
/// origin had just minted a working reference, the engine refused to keep it, and
/// the next Play re-resolved a code it had already answered. `file_name` is the
/// same fact under a different key, and both consumers already fall back to it Ã¢â‚¬â€
/// the stream builder and the eclipse builder in [`crate::routes`] each read
/// `title` and then `file_name`.
fn title_of(v: &Value) -> String {
    let t = jstr(v, "title");
    if !t.is_empty() {
        return t;
    }
    jstr(v, "file_name")
}

fn file_size_of(v: &Value) -> u64 {
    v.get("file_size")
        .and_then(|x| match x {
            Value::Number(n) => n.as_u64().or_else(|| n.as_i64().map(|i| i.max(0) as u64)),
            Value::String(s) => s.trim().parse::<u64>().ok(),
            _ => None,
        })
        .unwrap_or(0)
}

pub fn save_resolve_cache(short_code: &str, bot_id: &str, data: &Value) {
    // 2026-12-19: the origin's src_message_id is seeded as a read anchor at the end
    // of this function. grammers getMessages for a private chat needs only the
    // message id (a peer is not required), so the earlier "not an anchor" rule -
    // written when the origin-named message declined on a peer this session did not
    // hold - left every stale-reference refresh with no_anchor_for_this_pair.
    // read_target()/mint::resend() still write their own (stronger) anchors.
    let _ = (short_code, bot_id, data);
    if !has_id(data) {
        return;
    }
    // The single choke point for every writer, so a metadata-less id can never
    // be persisted as a resolve (see `resolve_shortcode_cached`). The id is
    // still returned to the caller and the origin keeps it in `tg_file_id`, so
    // the next single resolve is instant.
    if file_size_of(data) == 0 || title_of(data).is_empty() {
        log(
            "not caching an id-only answer as a resolve",
            &serde_json::json!({
                "short_code": short_code,
                "bot_id": bot_id,
                "has_size": file_size_of(data) > 0,
                "has_title": !jstr(data, "title").is_empty(),
                "has_file_name": !jstr(data, "file_name").is_empty(),
            }),
        );
        return;
    }
    // Stamp WHEN the id was minted. A Telegram `file_reference` lives ~1 h, and
    // the download path refuses an id that was never PROVEN by a real fetch once
    // it is older than that Ã¢â‚¬â€ otherwise every Play starts with a guaranteed
    // `FILE_REFERENCE_EXPIRED` plus a re-resolve the browser player does not
    // wait for (its `<audio>` element errors after ~20 s).
    let mut stamped = data.clone();
    if let Some(obj) = stamped.as_object_mut() {
        obj.insert("resolved_at".to_string(), serde_json::json!(now()));
    }
    let key = cache_key(short_code, bot_id);
    cache::put("resolve", &key, &stamped, RESOLVE_TTL, 0);
    // A success always clears the negative marker, so a code that resolves later is
    // immediately eligible again.
    cache::invalidate("resolve_miss", &key);
    // Seed the read anchor from the message the ORIGIN named. Without this every
    // stale-reference refresh logged `read-refresh declined {msg_id:0,
    // reason:"no_anchor_for_this_pair"}` and fell through to the relay mint. The
    // document id is checked against the held file id on the read (doc_id 0 =
    // unknown here), so a message that names another document is still declined.
    let src_msg = data.get("src_message_id").and_then(|x| x.as_i64()).unwrap_or(0) as i32;
    if src_msg > 0 && !short_code.trim().is_empty() && !bot_id.trim().is_empty() {
        let src_peer = data.get("src_peer_id").and_then(|x| x.as_i64()).unwrap_or(0);
        crate::mint::remember_anchor(bot_id, short_code, src_msg, src_peer, 0, 0);
    }
}

pub fn invalidate_resolve_cache(short_code: &str, bot_id: &str) {
    let key = cache_key(short_code, bot_id);
    cache::invalidate("resolve", &key);
    cache::invalidate("resolve_fresh", &key);
}

/// `fd_resolve_shortcode_fresh()`: one refresh per burst, memoised 10 s so the
/// player's other in-flight Range requests reuse it instead of re-resolving.
pub async fn resolve_shortcode_fresh(short_code: &str, bot_id: &str) -> Value {
    resolve_shortcode_fresh_from(short_code, bot_id, None).await
}

/// [`resolve_shortcode_fresh()`] that also carries the id the caller already
/// holds, so the forced branch can re-send THAT id locally (CHANGE 1).
///
/// The reference-expired ladder in [`crate::download`] is the caller that has the
/// id in hand: it passes it here instead of letting the resolve path fall back to
/// the mint cache, and the local re-send happens BEFORE the origin's
/// `force=1&nocache=1`. `None` (every other caller) means "use whatever local id
/// this process has", which is the mint cache or nothing.
pub async fn resolve_shortcode_fresh_from(
    short_code: &str,
    bot_id: &str,
    held: Option<&str>,
) -> Value {
    let key = cache_key(short_code, bot_id);
    if let Some(v) = cache::get("resolve_fresh", &key) {
        if has_id(&v) && names_new_id(&v, held) {
            log(
                "fresh resolve memo hit - reusing the refresh",
                &serde_json::json!({"short_code": short_code, "bot_id": bot_id}),
            );
            return (*v).clone();
        }
        if has_id(&v) {
            // The memo holds the very id the caller is trying to replace (the
            // answer that was just refused): reuse is pointless, ask again.
            log(
                "fresh resolve memo holds the refused id - resolving again",
                &serde_json::json!({"short_code": short_code, "bot_id": bot_id}),
            );
        }
    }
    log(
        "fresh resolve memo miss - resolving with force+nocache",
        &serde_json::json!({"short_code": short_code, "bot_id": bot_id}),
    );
    // `force=1&nocache=1` IS the refresh: the origin drops the ephemeral caches,
    // re-mints the reference with one send and persists it. There is no separate
    // `stale` parameter to send Ã¢â‚¬â€ one knob, one behaviour. The local re-send in
    // [`resolve_shortcode_status_inner`] runs first and only a `None` from it
    // reaches that knob.
    let res = resolve_shortcode_from(short_code, bot_id, true, held).await;
    if has_id(&res) && names_new_id(&res, held) {
        cache::put("resolve_fresh", &key, &res, FRESH_MEMO_TTL, 0);
    }
    res
}

/// [`resolve_shortcode_fresh_from()`] that NEVER reads the 10 s memo.
///
/// The mid-body recovery needs an id minted AFTER the failure. The memo is
/// written by the very mint that produced the dead id, and [`crate::cache`]
/// buffers writes for up to 400 ms Ã¢â‚¬â€ so `invalidate_resolve_cache()` can run
/// BEFORE that buffered put lands, and the "refresh" then hands back the same
/// dead reference. MEASURED 2026-11-26 on the first request through a new
/// api_id lane: mint, first body part 400 `FILE_REFERENCE_EXPIRED`, memo hit,
/// same id, body aborted at 512 KB. A single-lane body outlives the 400 ms
/// window, which is why this only showed up with a lane minted seconds before
/// its own first part.
pub async fn resolve_shortcode_forced(short_code: &str, bot_id: &str, held: Option<&str>) -> Value {
    let key = cache_key(short_code, bot_id);
    invalidate_resolve_cache(short_code, bot_id);
    let res = resolve_shortcode_from(short_code, bot_id, true, held).await;
    if has_id(&res) && names_new_id(&res, held) {
        cache::put("resolve_fresh", &key, &res, FRESH_MEMO_TTL, 0);
    }
    res
}

fn not_found_result(v: &Value) -> bool {
    v.get("message")
        .and_then(|m| m.as_str())
        .map(|m| m.to_ascii_lowercase().contains("not found for this request"))
        .unwrap_or(false)
}

/// The origin's verdict that this FILE is gone, for every caller: no bot holds a copy, or
/// the code left the catalogue (`404`, `stage: "file_gone"`; older origins sent a `410`
/// with the same sentence). It never says anything about the bot.
///
/// Narrower than [`not_found_result`] on purpose: "File ID not found for this request, try
/// to Reset and enter new bot token" is about one bot's token, and another bot may serve.
pub(crate) fn file_gone_verdict(v: &Value) -> bool {
    if dead_bot_result(v) || dest_dead_verdict(v) || has_id(v) {
        return false;
    }
    let text = |k: &str| v.get(k).and_then(|x| x.as_str()).unwrap_or("").to_ascii_lowercase();
    text("stage").trim() == "file_gone" || text("message").contains("file not found for this request")
}

/// How long one bot's "the file is gone" answer is reused. Short, so a file that is
/// uploaded again plays about a minute after the origin learns of it.
const FILE_GONE_TTL: i64 = 60;

pub(crate) fn remember_file_gone(short_code: &str, bot_id: &str) {
    let key = cache_key(short_code, bot_id);
    cache::put("file_gone", &key, &serde_json::json!(1), FILE_GONE_TTL, 0);
}

pub(crate) fn file_gone_for(short_code: &str, bot_id: &str) -> bool {
    cache::get("file_gone", &cache_key(short_code, bot_id)).is_some()
}

/// Did the origin REFUSE the BOT, rather than the file?
///
/// `bot_dead: true` is the origin's verdict carried in the body (`410` is the
/// status it uses for it). Both mean the row must leave the pool Ã¢â‚¬â€ the token is
/// dead and every retry costs the player a `Retry-After`.
pub fn dead_bot_result(v: &Value) -> bool {
    match v.get("bot_dead") {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0,
        _ => false,
    }
}

/// The origin's STRUCTURED dead-destination verdict.
///
/// The patched plugin no longer relies on the `bot_dead` flag alone: it answers a
/// machine-readable envelope with the action it wants taken (measured 2026-12-03
/// against the live lanes):
///
/// ```text
/// HTTP/1.1 410 Gone
/// {"ok":0,"short_code":"IQ6M6P","bot_id":8897924874,"retry_after":0,
///  "message":"destination bot is deactivated - reset and enrol a new bot",
///  "stage":"dest_dead","tried":0,"b2b_flood":false,"hard":true,"action":"reenroll"}
/// ```
///
/// The BATCH endpoint answers the same envelope with `short_codes` instead of
/// `short_code`. `stage`/`action` are read because they are the fields the origin
/// means a client to act on: `hard` rules a retry out, and `reenroll` is the
/// instruction to reset the binding and lease a new bot. Keying only on the 410
/// status would miss it wherever the body survives without the status (the batch
/// call used to drop it entirely), and keying on prose ("deactivated") would break
/// the next time the sentence changes.
pub fn dest_dead_verdict(v: &Value) -> bool {
    let stage = v.get("stage").and_then(|x| x.as_str()).unwrap_or("").trim();
    if stage.eq_ignore_ascii_case("dest_dead") || stage.eq_ignore_ascii_case("dest_deactivated") {
        return true;
    }
    // Older/narrower envelopes: no `stage`, but still a bot named and the
    // instruction to re-enrol. Without a bot id it is not about a bot.
    v.get("action").and_then(|x| x.as_str()).unwrap_or("").trim().eq_ignore_ascii_case("reenroll")
        && !verdict_bot_id(v).is_empty()
}

/// The bot id an origin verdict names, whether it is quoted or a JSON number.
///
/// The live envelope sends `"bot_id":8897924874` — a NUMBER. `jstr()`/`as_str()`
/// read that as empty, and the heal would then have re-enrolled the caller's bot
/// id instead of the one the origin actually deactivated.
pub fn verdict_bot_id(v: &Value) -> String {
    match v.get("bot_id") {
        Some(Value::String(s)) => s.trim().to_string(),
        Some(Value::Number(n)) => n.to_string(),
        _ => String::new(),
    }
}

/// The origin's shapes for "this bot can never resolve again": the `410` status,
/// the `bot_dead` flag, and the structured `dest_dead` envelope.
fn dead_verdict(v: &Value, status: u16) -> bool {
    if dead_bot_result(v) || dest_dead_verdict(v) {
        return true;
    }
    if status != 410 {
        return false;
    }
    // 410 is ALSO the origin's "this FILE is gone" verdict: measured 2026-11-29,
    // `resolve-file` answered `410 File not found for this request - no bot holds a
    // copy of it any more` for one code, and treating that as a dead-bot verdict
    // retired FOUR healthy lane bots ("dead bot retired", then `no_session`), so the
    // next bodies ran on half the lanes. A file nobody holds is a fact about the
    // file; only the token's own sentence may retire the bot.
    !not_found_result(v)
}

/// Remove a dead bot from the pool and log the origin's own reason.
///
/// The pool is the operator's: this only deletes the row (and its session), never
/// leases a replacement Ã¢â‚¬â€ see `session::lease_guest_bot`. Annotations are added
/// to `res` so the download path can answer `410 BOT_DEAD` with the same sentence.
pub(crate) fn retire_if_dead(bot: &str, res: &mut Value, status: u16) -> bool {
    if !dead_verdict(res, status) {
        return false;
    }
    if let Some(obj) = res.as_object_mut() {
        obj.insert("bot_dead".to_string(), Value::Bool(true));
    }
    let reason = res
        .get("message")
        .and_then(|v| v.as_str())
        .map(|s| s.trim())
        .filter(|s| !s.is_empty())
        .unwrap_or("the origin refused this bot")
        .to_string();
    log(
        "bot retired: the origin says it can no longer resolve",
        &serde_json::json!({"bot_id": bot, "status": status, "reason": reason}),
    );
    crate::session::mark_bot_dead(bot, &reason);
    // A LANE'S BOT IS NOT IN THE POOL, so retiring it is not the whole repair.
    //
    // The binding lives in `api_ids.json`, and nothing there notices a dead bot:
    // the lane stayed pinned to an id whose session had just been deleted, was
    // excluded from every body, and served nothing until the process restarted.
    // The origin's own instruction is `"action":"reenroll"`, so the lane is reset
    // and re-leased here — detached, because a lease plus a login must not delay
    // the answer this verdict arrived on.
    crate::session::heal_lane_after_dead_bot(bot, &reason);
    true
}

/// `fd_resolve_shortcode()`: WordPress `/resolve-file` with the retry ladder.
pub async fn resolve_shortcode(short_code: &str, bot_id: &str, bypass_cache: bool) -> Value {
    resolve_shortcode_from(short_code, bot_id, bypass_cache, None).await
}

/// One raw `/resolve-file` request for the message-first download path.
///
/// No cache, no local mint, no send fallback: the caller gets exactly the origin's
/// answer for `(short_code, bot_id)`, optionally forcing `fresh=1`, and decides
/// whether to read the message anchor it carries.
pub async fn resolve_file_once(short_code: &str, bot_id: &str, fresh: bool) -> (Value, u16) {
    let url = format!("{}/resolve-file", wp_api_base());
    let mut params = vec![
        ("short_code".to_string(), short_code.to_string()),
        ("bot_id".to_string(), bot_id.to_string()),
    ];
    if fresh {
        params.push(("fresh".to_string(), "1".to_string()));
    }
    http_json_h_status_body(&url, &params, "GET", 14, &[]).await
}

/// [`resolve_shortcode()`] that carries the id the caller already holds.
///
/// `held` is only consulted on the forced branch ([`resolve_shortcode_fresh_from`]
/// is its public caller); the cached branch and every other rung keep the id the
/// origin answers.
pub async fn resolve_shortcode_from(
    short_code: &str,
    bot_id: &str,
    bypass_cache: bool,
    held: Option<&str>,
) -> Value {
    resolve_shortcode_status_from(short_code, bot_id, bypass_cache, held)
        .await
        .0
}

/// Give the origin's answer a freshly MINTED `file_reference`, when one can be had.
///
/// This is the single seam every byte path passes through: `/api/download`'s
/// pre-flight and its recovery ladder both come here ([`resolve_shortcode`] and
/// [`resolve_shortcode_concurrent`], which is a loop over it), as do
/// `/api/resolve-shortcode`, the stream-list prewarm's per-code fallback, `/thumb`
/// and `/eclipse`. The batch endpoint is NOT a byte path Ã¢â‚¬â€ it answers metadata to
/// build `/stream` lists from, and a Play re-resolves its own code here Ã¢â‚¬â€ so
/// leaving `resolve_shortcodes_batch_ext` alone is deliberate: minting a 50-code
/// chunk would send 50 messages for a list render.
///
/// `bypass_cache` SKIPS the mint. That branch is `force=1&nocache=1` Ã¢â‚¬â€ the origin
/// has just re-minted the reference itself, so a send here would be a SECOND
/// round-trip for the same reference, on the most latency-sensitive path in the
/// engine. The local re-send the operator asked for (CHANGE 1) happens BEFORE
/// that origin call, in [`resolve_shortcode_status_inner`], and a mint failure
/// there falls through to this exact origin ladder.
async fn mint_adopt(short_code: &str, bot: &str, res: Value, bypass_cache: bool) -> Value {
    if bypass_cache || bot.trim().is_empty() {
        return res;
    }
    crate::mint::adopt(short_code, bot, res).await
}

/// [`resolve_shortcode()`] that ALSO reports the last origin HTTP status
/// (`0` = never completed, `200` = a cached hit).
///
/// The music route needs "the origin is BUSY" apart from "no such track". The
/// plugin answers `503 Server busy resolving file` with `retry_after: 5` while a
/// Telegram relay runs for that code, and the fast ladder below (1.2/1.5/1.5 s)
/// is entirely inside that window Ã¢â‚¬â€ so a busy origin reached the music client as
/// `404 Track not found` and the track was skipped. Measured live: four 503s in
/// 4.3 s, then `{"error":"Track not found"}`; the same code resolved in one try a
/// minute later.
///
/// Hard-bounded by [`RESOLVE_BUDGET`]: a ladder that runs out of time answers
/// status `0`, which both callers already read as "origin busy" Ã¢â€ â€™ 503 +
/// `Retry-After`, instead of hanging into the router's own kill.
/// The one body a resolve answers when the origin could not be reached at all.
///
/// `status 0` is what every caller already treats as "origin busy", and
/// `/api/download` turns it into `503 ORIGIN_UNREACHABLE` instead of a 400.
fn origin_unreachable_result() -> (Value, u16) {
    (
        serde_json::json!({
            "ok": 0,
            "error": crate::httpc::ORIGIN_UNREACHABLE,
            "message": crate::httpc::ORIGIN_UNREACHABLE_MSG,
        }),
        0,
    )
}

pub async fn resolve_shortcode_status(
    short_code: &str,
    bot_id: &str,
    bypass_cache: bool,
) -> (Value, u16) {
    resolve_shortcode_status_from(short_code, bot_id, bypass_cache, None).await
}

/// [`resolve_shortcode_status()`] that carries the id the caller already holds
/// into the forced branch's local re-send.
pub async fn resolve_shortcode_status_from(
    short_code: &str,
    bot_id: &str,
    bypass_cache: bool,
    held: Option<&str>,
) -> (Value, u16) {
    match tokio::time::timeout(
        RESOLVE_BUDGET,
        resolve_shortcode_status_inner(short_code, bot_id, bypass_cache, held),
    )
    .await
    {
        Ok(pair) => pair,
        Err(_) => {
            log(
                "resolve budget exceeded - answering busy instead of hanging",
                &serde_json::json!({
                    "short_code": short_code,
                    "bot_id": bot_id,
                    "budget_secs": RESOLVE_BUDGET.as_secs(),
                    "bypass_cache": bypass_cache,
                }),
            );
            (
                serde_json::json!({
                    "ok": 0,
                    "message": "The origin is busy resolving this file. Retry in a few seconds.",
                }),
                0,
            )
        }
    }
}

/// How long ONE `/resolve-file` ladder may occupy a request.
///
/// Heroku kills a request at 30 s (`H12`, then a 503 with no body Ã¢â‚¬â€ indistinguishable
/// from a dead file). The ladder in [`resolve_shortcode_status_inner`] costs, in the
/// worst case where the origin times out on every rung:
/// `6 + 5 + 6 + (1.2+6) + (1.5+6) + (1.5+6) Ã¢â€°Ë† 39 s`. One Play can trigger that
/// twice (the foreground resolve plus `/api/download`'s own refresh), which is
/// exactly the steady 3Ã¢â‚¬â€œ6 `503` per concurrency level the stress run recorded Ã¢â‚¬â€
/// including the warm-up, where 2 of 20 URLs died at 30.8 s each. 20 s leaves the
/// router headroom to send the answer.
const RESOLVE_BUDGET: Duration = Duration::from_secs(20);

/// Ceiling for one rung's LOCAL re-send (CHANGE 1).
///
/// A measured mint is 100-390 ms; this is only long enough for a slow one and
/// short enough that a stuck send still leaves the next rung its turn Ã¢â‚¬â€ the
/// download pre-flight gives this whole call 6 s
/// (`download::PREFLIGHT_RESOLVE_SECS`). `mint::MINT_TIMEOUT` (6 s) is the ceiling
/// on the adopt path, where the ladder around it still runs afterwards.
const LOCAL_REFRESH_TIMEOUT: Duration = Duration::from_millis(2500);

/// Ceiling for the read rung of a refused reference's refresh.
///
/// A read is 58-71 ms measured, so this is only long enough for a cold bot boot on
/// top of one round trip; short enough that a wedged socket still leaves the rungs
/// that can answer their turn. The read needs Telegram, never WordPress, so it is
/// not gated by the origin-down window the same way the origin rungs are.
const READ_REFRESH_TIMEOUT: Duration = Duration::from_millis(2000);

/// Ceiling for the `fresh=1` rung of a refused reference's refresh (CHANGE 2).
///
/// The pre-flight gives the whole refresh 6 s (`download::PREFLIGHT_RESOLVE_SECS`)
/// and the local re-send keeps its own 2.5 s ([`LOCAL_REFRESH_TIMEOUT`]), so 3 s is
/// the most this rung can take and still leave the local one its turn. A measured
/// origin mint is 1.5-2.3 s cold and 0.2-0.8 s warm, and the rungs run sequentially
/// only on FAILURE: the rung that answers ends the refresh, so an ordinary request
/// pays one of them, never all.
// 2026-11-28: 3 -> 10. This rung calls the origin's fresh resolve, which for a code
// this bot has never held performs a real Telegram send before it can answer. Measured
// on the Node gate: 1.0-6.2 s, and 3 s cut most cold codes off. A timeout here is not a
// "miss" - it is a transport failure, which arms httpc::WP_DOWN_SECS and takes every
// other code down with it for the length of that window.
const FRESH_ORIGIN_SECS: u64 = 10;

/// Ceiling for the ONE plain origin rung of a refused reference's refresh.
///
/// This is a real budget, not the 3 s ceiling the deleted `cache_only` rung used. That
/// rung claimed it only had to read a stored row, but the mode it called is now plain,
/// and plain MINTS INLINE on a cache miss in 0.3-3.8 s measured Ã¢â‚¬â€ so 3 s routinely cut
/// the mint off mid-flight and the caller retried a request the origin was already
/// answering. 10 s is deliberate headroom over the slow end of that measurement and
/// still leaves the rest of [`RESOLVE_BUDGET`] for the `fresh=1` rung behind it.
///
/// A timeout here is not a miss: it is a transport failure, which
/// [`crate::httpc`] turns into the origin-down gate rather than a per-code verdict.
const PLAIN_ORIGIN_SECS: u64 = 10;

/// One way to get a live reference for a refused one, in the order they are tried.
///
/// Kept as data, not as control flow, so the ORDER Ã¢â‚¬â€ which is the whole change Ã¢â‚¬â€ is
/// pinned by a test that touches no network.
#[derive(Debug, PartialEq, Eq)]
enum Refresh {
    /// READ the message this client itself sent, and rebuild the reference from the
    /// document it returns. Carries the id whose type/version bytes the rebuilt id
    /// keeps Ã¢â‚¬â€ the id the caller was streaming, because that is the document the
    /// anchor for `(bot, code)` must match.
    ///
    /// This is the spec's own recipe (`messages.getMessages`), measured 58-71 ms on
    /// this box against 145-153 ms for one `sendMedia`. It is first because it is the
    /// only rung that answers without a send, a relay leg or an origin round trip Ã¢â‚¬â€
    /// and it costs one cache lookup when there is no anchor, so a code this client
    /// never sent falls straight through.
    Read(String),
    /// Re-send an id this process holds. The label names the rung in the log line:
    /// `minted_id` (this process minted it, so the bot can address it) or
    /// `caller_id` (the id the caller was streaming when Telegram refused it).
    Local(String, &'static str),
    /// The origin's `fresh=1` mint. Its answer is a Bot-API id for THIS bot and is
    /// NOT read directly: this rung SENDs it once and answers with the reply's id.
    /// (The `force=1&nocache=1` answer is the one that is used as-is.)
    OriginFresh,
    /// The origin's PLAIN resolve: `/resolve-file` with NO flags at all.
    ///
    /// This is the ONE origin rung the ladder spends on the cache-or-cold question,
    /// because the resolver stopped distinguishing the two: `cache_only=1` used to be
    /// a separate "lookup only, decline at once" mode, and the origin removed it — it
    /// is now byte-for-byte plain. Keeping it as its own rung therefore cost a full
    /// round trip and a 3 s ceiling that cut a cold inline mint (0.3-3.8 s measured)
    /// off mid-flight, which surfaced to the client as `ORIGIN_BUSY` and 499s.
    ///
    /// Plain does the whole job in one request: it answers a WARM code from the row
    /// the destination bot's own webhook published (`tgfile_mint_{bot}_{code}`,
    /// ~50 ms), and a COLD one by minting inline (0.3-3.8 s). That is why "the cache
    /// rung" and "the cold rung" are the same request now.
    ///
    /// The answer is used AS-IS, like `force=1&nocache=1`: the id belongs to this bot,
    /// so no `sendMedia` is needed to make it addressable.
    OriginPlain,
}

/// The rungs, in order, for one refused reference.
///
/// 1. a READ of the message that carried the document, when an id is in hand to
///    rebuild from Ã¢â‚¬â€ `messages.getMessages`, ~58-71 ms, no send and no relay leg.
///    It declines (and the ladder continues) for a code this client never sent;
/// 2. the id THIS process minted for the pair (<= 300 s, so live) Ã¢â‚¬â€ a send it can
///    always address, ~100-390 ms;
/// 3. the origin's PLAIN resolve Ã¢â‚¬â€ ONE request that covers both the cache answer
///    (~50 ms for the id the destination's webhook already published) and a cold
///    inline mint (0.3-3.8 s). No flag is sent: `cache_only=1` no longer exists as a
///    distinct mode, so a lookup-only rung would just be this call with a shorter
///    ceiling;
/// 4. the origin's `fresh=1` mint (CHANGE 2) Ã¢â‚¬â€ an id minted FOR this bot by
///    construction, which is what the caller-id re-send could not produce:
///    `sendMedia` only accepts an id the sending bot owns, and Telegram answers
///    `MEDIA_EMPTY` otherwise (measured 39/19 on sinta/fikri, i.e. nearly every
///    attempt, after which the origin was paid anyway);
/// 5. the id the CALLER holds Ã¢â‚¬â€ the old first rung, kept as the fallback for an
///    origin that does not answer `fresh` (or answers the same id), so this change
///    can only add a rung, never remove one.
///
/// `origin_up` false drops rungs 3 and 4: the read, the local sends and the caller's
/// own id need Telegram, not WordPress, so a play still recovers while the origin is
/// unreachable.
///
/// Rung 5 is skipped when it is the SAME id rung 2 just re-sent: a refused send is
/// Telegram saying that id is dead, and sending it twice would spend a second
/// round-trip on the path that is already late.
fn refresh_rungs(
    short_code: &str,
    bot_id: &str,
    held: Option<&str>,
    origin_up: bool,
) -> Vec<Refresh> {
    let minted = crate::mint::live(short_code, bot_id);
    let held = held.map(str::trim).filter(|s| !s.is_empty());
    // A `FLOOD_WAIT` on THIS bot's account parks its `messages.sendMedia` for
    // hours. The local rungs are exactly that send, so they are skipped: only
    // the read and the origin's `fresh=1` can still produce a live reference
    // (the origin mints through its OWN accounts and answers a message the read
    // rung rebuilds without any send).
    let suppressed = crate::mint::suppress_remaining(bot_id) > 0
        || crate::session::flood_remaining_for(bot_id) > 0;
    let mut out: Vec<Refresh> = Vec::with_capacity(4);
    // READ FIRST (2026-11-30). The refused reference is usually on a file this client
    // sent itself, and that message is still in the bot's own history: reading it back
    // is the spec's recipe and the cheapest rung there is. It goes before the local
    // re-send because a read cannot be flood-refused and leaves no message behind.
    // `refresh_by_read` declines a document that no longer matches the anchor, so a
    // code whose anchor belongs to another file falls through to the sends.
    if let Some(id) = held.or(minted.as_deref()) {
        out.push(Refresh::Read(id.to_string()));
    }
    if let Some(id) = &minted {
        if !suppressed {
            out.push(Refresh::Local(id.clone(), "minted_id"));
        }
    }
    if origin_up {
        // ONE plain rung, then the regenerate rung. The plain call is the cheap half
        // for a WARM code (~50 ms) and also the cold half (it mints inline), so it no
        // longer needs a `cache_only` twin in front of it; only a code whose stored
        // row is the reference Telegram just refused needs `fresh=1` to be re-minted.
        //
        // With this bot's send parked, `fresh=1` goes FIRST: the plain answer is the
        // stored row (the reference just refused), and `fresh=1` is the only origin
        // rung that mints a NEW id/message through the origin's own accounts.
        if suppressed {
            out.push(Refresh::OriginFresh);
            out.push(Refresh::OriginPlain);
        } else {
            out.push(Refresh::OriginPlain);
            out.push(Refresh::OriginFresh);
        }
    }
    if let Some(id) = held {
        if !suppressed && minted.as_deref() != Some(id) {
            out.push(Refresh::Local(id.to_string(), "caller_id"));
        }
    }
    out
}

/// Why a `fresh=1` answer cannot be used, or the id that can.
///
/// Two answers are unusable, and both must fall through to the local rungs:
///
///   * no id at all Ã¢â‚¬â€ the origin could not mint one;
///   * THE id the caller already holds Ã¢â‚¬â€ that is the origin serving its own step-3
///     row (`tg_file_id`), i.e. the very reference Telegram just refused. Accepting
///     it would hand back a dead id AND skip the local send that might still work.
///     Same-id-means-cache is the rule a forced refresh already follows elsewhere
///     (`download.rs`, `--thumb-probe`).
fn fresh_id(res: &Value, held: Option<&str>) -> Result<String, &'static str> {
    let id = ["file_id_mt", "file_id_tmp", "file_id"]
        .iter()
        .map(|k| jstr(res, k))
        .find(|s| !s.is_empty())
        .ok_or("no_id")?;
    let held = held.map(str::trim).filter(|s| !s.is_empty());
    if held == Some(id.as_str()) {
        return Err("same_id");
    }
    Ok(id)
}

/// A usable `fresh=1` body, normalised so the byte path can read it.
///
/// The origin's step 4 answers `file_id_tmp` with `file_id_mt: null`
/// (core-files.php:4475-4628) Ã¢â‚¬â€ that IS the fresh Bot-API id, but every consumer
/// here reads `file_id_mt` then `file_id` (`download::id_of`, `mint::source_id`), so
/// a tmp-only answer would look like "no id". Both fields are rewritten to the one
/// id that names the new reference, exactly as [`crate::mint::adopt`] does.
fn fresh_body(res: Value, held: Option<&str>) -> Result<Value, &'static str> {
    let id = fresh_id(&res, held)?;
    let mut out = res;
    if let Some(obj) = out.as_object_mut() {
        obj.insert("file_id_mt".to_string(), serde_json::json!(id));
        obj.insert("file_id".to_string(), serde_json::json!(id));
    }
    Ok(out)
}

/// The origin's PLAIN resolve Ã¢â‚¬â€ the ONE origin rung of the refresh ladder.
///
/// NO flag is sent, and that is the point. The resolver no longer has a distinct
/// "lookup only, decline at once" mode: `cache_only=1` is identical to plain (the
/// operator removed the separate path), so this single request has to serve BOTH roles
/// the ladder used to split between two rungs. It answers a WARM code from whatever the
/// origin already holds for `(bot, code)` Ã¢â‚¬â€ normally the id the destination's own
/// webhook published, a ~50 ms round trip Ã¢â‚¬â€ and a COLD one by minting inline
/// (0.3-3.8 s measured). Asking twice is what the old `cache_only` step did, and its 3 s
/// ceiling cut that inline mint off mid-flight, so the client aborted and retried and
/// saw `ORIGIN_BUSY`/499 for a code the origin was about to answer.
///
/// The answer is used AS-IS (like `force=1&nocache=1`), because the id belongs to this
/// bot Ã¢â‚¬â€ no sendMedia is needed to make it addressable.
///
/// A refused reference on a WARM code used to fall straight into the cold path;
/// measured 2026-11-29: `Jius3X` 15.7 s and `0B0bs3` 18.5 s then busy, while
/// `tgfile_mint_*` for both was already populated.
async fn origin_plain(short_code: &str, bot_id: &str, held: Option<&str>) -> Option<Value> {
    let url = format!("{}/resolve-file", wp_api_base());
    let params = vec![
        ("short_code".to_string(), short_code.to_string()),
        ("bot_id".to_string(), bot_id.to_string()),
    ];
    let (res, status) = http_json_h_status_body(&url, &params, "GET", PLAIN_ORIGIN_SECS, &[]).await;

    let id = plain_id(&res, held)?;

    log(
        "origin answered the plain resolve - using its id as-is",
        &serde_json::json!({
            "short_code": short_code,
            "bot_id": bot_id,
            "file_id_len": id.len(),
            "status": status,
        }),
    );
    save_resolve_cache(short_code, bot_id, &res);
    Some(res)
}

/// The id a plain resolve may hand back, or `None` when the answer cannot refresh.
///
/// Split out of [`origin_plain`] so the ONE rule that must never regress is pinned by a
/// test that touches no network: **the caller's own refused id is not a refresh.**
/// Accepting it would hand back the reference Telegram just refused AND skip every rung
/// behind it that could still produce a live one.
fn plain_id(res: &Value, held: Option<&str>) -> Option<String> {
    let id = ["file_id_mt", "file_id_tmp", "file_id"]
        .iter()
        .map(|k| jstr(res, k))
        .find(|s| !s.is_empty())?;
    // The caller's own refused id is not a refresh. This guard is the reason the rung
    // exists at all, so it survives the collapse from `cache_only` to plain.
    let held = held.map(str::trim).filter(|s| !s.is_empty());
    if held == Some(id.as_str()) {
        return None;
    }
    if jstr(res, "ok") != "1" && res.get("file_id").is_none() {
        return None;
    }
    Some(id)
}

/// The origin's `fresh=1` mint for this `(file, bot)` (CHANGE 2).
///
/// `fresh=1` skips the origin's step-3 row lookup and runs step 4 unconditionally:
/// inputfilebot sends the document to `@B`, and the id in the send response is
/// minted FOR B. That is the reference the local re-send was trying to produce and
/// could not, because `sendMedia` only works when the id belongs to the sending bot.
///
/// The id is reported back to the origin: whether the origin's fresh branch writes
/// `tg_file_id` itself is not documented, and a duplicate upsert is cheap while a
/// cold next resolve is not.
async fn origin_fresh(short_code: &str, bot_id: &str, held: Option<&str>) -> Option<Value> {
    let url = format!("{}/resolve-file", wp_api_base());
    let params = vec![
        ("short_code".to_string(), short_code.to_string()),
        ("bot_id".to_string(), bot_id.to_string()),
        ("fresh".to_string(), "1".to_string()),
    ];
    let (res, status) =
        http_json_h_status_body(&url, &params, "GET", FRESH_ORIGIN_SECS, &[]).await;
    // READ THE MESSAGE, WHATEVER ELSE THE ANSWER CARRIED (2026-11-30).
    //
    // `PM_FRESH_READ` answers `{use_message_id:1, src_message_id, Ã¢â‚¬Â¦}` with no id, and
    // a normal mint answers a `file_id` PLUS the same `src_message_id`. Only the first
    // shape used to be read; the second was consumed as an id Ã¢â‚¬â€ and an id minted by
    // the origin's session answers 400 `FILE_REFERENCE_EXPIRED` on our first part, so
    // that path paid a `sendMedia` to convert it. Both shapes name a message this bot
    // can read, so both are read: the rebuilt id is ours, and the send is skipped.
    if res.get("src_message_id").and_then(|v| v.as_i64()).unwrap_or(0) > 0 {
        let msg_id = res
            .get("src_message_id")
            .and_then(|v| v.as_i64())
            .unwrap_or(0) as i32;
        let peer_id = res.get("src_peer_id").and_then(|v| v.as_i64()).unwrap_or(0);
        if let Some(held) = held {
            if let Some(id) =
                crate::mint::renew_from_message(bot_id, short_code, msg_id, peer_id, held).await
            {
                log(
                    "fresh=1 named a message - renewed it by reading, no send",
                    &serde_json::json!({
                        "short_code": short_code,
                        "bot_id": bot_id,
                        "msg_id": msg_id,
                    }),
                );
                return Some(id_body(short_code, bot_id, &id));
            }
        }
    }
    match fresh_body(res, held) {
        Ok(body) => {
            // Self-guards on "a size AND a name", so a fresh-mint body that carries
            // only the id is returned without being cached as a resolve.
            save_resolve_cache(short_code, bot_id, &body);
            log(
                "origin minted a fresh file id for this bot - no local re-send",
                &serde_json::json!({
                    "short_code": short_code,
                    "bot_id": bot_id,
                    "status": status,
                }),
            );
            Some(body)
        }
        Err(why) => {
            log(
                "origin fresh mint gave nothing usable - trying the local re-send",
                &serde_json::json!({
                    "short_code": short_code,
                    "bot_id": bot_id,
                    "status": status,
                    "reason": why,
                }),
            );
            None
        }
    }
}

/// ONE local re-send, bounded so a wedged send cannot spend the caller's budget.
async fn one_local(
    short_code: &str,
    bot: &str,
    source: &str,
    label: &'static str,
) -> Option<String> {
    match tokio::time::timeout(
        LOCAL_REFRESH_TIMEOUT,
        crate::mint::resend(short_code, bot, source, label),
    )
    .await
    {
        Ok(id) => id,
        Err(_) => {
            log(
                "local refresh did not finish in time - asking the origin",
                &serde_json::json!({
                    "short_code": short_code,
                    "bot_id": bot,
                    "window_secs": LOCAL_REFRESH_TIMEOUT.as_secs_f64(),
                }),
            );
            None
        }
    }
}

/// The body a locally refreshed id is returned in.
///
/// The cached answer, when one survived, is what carries the metadata (`title`,
/// `file_size`, `mime`) the callers of this branch may need; with none, the id and
/// the bot are the whole answer the byte path reads.
fn id_body(short_code: &str, bot: &str, id: &str) -> Value {
    let cached = resolve_shortcode_cached(short_code, bot);
    let mut body = cached
        .clone()
        .unwrap_or_else(|| serde_json::json!({"ok": 1, "short_code": short_code}));
    if let Some(obj) = body.as_object_mut() {
        obj.insert("file_id_mt".to_string(), serde_json::json!(id));
        obj.insert("file_id".to_string(), serde_json::json!(id));
        obj.insert("bot_id".to_string(), serde_json::json!(bot));
    }
    // Only a body that still knows the file is worth persisting; the id-only shape
    // would be refused by `save_resolve_cache` anyway.
    if cached.is_some() {
        save_resolve_cache(short_code, bot, &body);
    }
    body
}

/// One READ of the anchor message for this `(bot, code)`, bounded.
///
/// The returned id keeps the type and version bytes of `current_id` and carries only
/// a new `file_reference`, which is exactly what the byte path needs: everything else
/// about the file is unchanged, and Telegram compares the reference, not the string.
///
/// `None` for every reason the read cannot help Ã¢â‚¬â€ no anchor, a document that no
/// longer matches, an unchanged reference, a read that timed out. The caller's ladder
/// continues, so this rung can only add an answer, never turn one into a failure.
async fn read_refresh(short_code: &str, bot: &str, current_id: &str) -> Option<String> {
    // SAY SO BEFORE THE READ. Without this line a refusal shows only "fresh resolve
    // memo miss - resolving with force+nocache", which names the LAST rung and hides
    // the fact that every cheaper one ran first. Measured 2026-11-30 on `L4iCDC`: the
    // read declined for want of an anchor and the log looked like a forced mint.
    log(
        "read rung: reading the message before any send",
        &serde_json::json!({"short_code": short_code, "bot_id": bot}),
    );
    let id = match tokio::time::timeout(
        READ_REFRESH_TIMEOUT,
        crate::mint::refresh_by_read(bot, short_code, current_id),
    )
    .await
    {
        Ok(v) => v?,
        Err(_) => {
            log(
                "read refresh did not finish in time - trying the sends",
                &serde_json::json!({
                    "short_code": short_code,
                    "bot_id": bot,
                    "window_ms": READ_REFRESH_TIMEOUT.as_millis() as u64,
                }),
            );
            return None;
        }
    };
    // An unchanged id means the message still holds the reference Telegram refused:
    // the read told us nothing and another rung has to produce something new.
    if id.is_empty() || id == current_id {
        return None;
    }
    // This process can now address the id, so the next rung and every lane after it
    // gets it from `mint::live` instead of paying for a second read.
    crate::mint::remember(short_code, bot, &id);
    Some(id)
}

/// A REFUSED reference, refreshed before the origin's forced ladder (CHANGE 1+2).
///
/// Walks [`refresh_rungs`] and returns the body for the first rung that produced a
/// live id. `None` means every rung declined, and the caller's forced ladder
/// (`force=1&nocache=1`) is the only source left Ã¢â‚¬â€ byte-for-byte the behaviour
/// before this existed, so a mint failure can never change a request's outcome.
async fn refresh_before_origin(
    short_code: &str,
    bot: &str,
    held: Option<&str>,
) -> Option<Value> {
    let rungs = refresh_rungs(short_code, bot, held, crate::httpc::wp_origin_down_secs() == 0);
    for rung in rungs {
        match rung {
            Refresh::Read(id) => {
                if let Some(new_id) = read_refresh(short_code, bot, &id).await {
                    return Some(id_body(short_code, bot, &new_id));
                }
            }
            Refresh::Local(id, label) => {
                if let Some(new_id) = one_local(short_code, bot, &id, label).await {
                    return Some(id_body(short_code, bot, &new_id));
                }
            }
            Refresh::OriginPlain => {
                if let Some(body) = origin_plain(short_code, bot, held).await {
                    // Used AS-IS: the id belongs to this bot, so it is readable without
                    // spending a sendMedia.
                    return Some(body);
                }
            }
            Refresh::OriginFresh => {
                if let Some(body) = origin_fresh(short_code, bot, held).await {
                    // `fresh=1` is the ONE parameter whose answer must be SENT:
                    // it hands back a Bot-API id for this bot, not a reference our
                    // session can read, so this rung spends the single sendMedia
                    // the refresh needs and answers with the id that send returned.
                    // (`force=1&nocache=1` is the opposite rule anywhere it is
                    // used: that answer is taken as-is.)
                    let id = ["file_id_mt", "file_id_tmp", "file_id"]
                        .iter()
                        .map(|k| jstr(&body, k))
                        .find(|s| !s.is_empty())
                        .unwrap_or_default();
                    // A suppressed bot cannot send: the response already carries the
                    // reference rebuilt by `renew_from_message` when the origin named
                    // a readable message, so spend no `messages.sendMedia` here.
                    let suppressed = crate::mint::suppress_remaining(bot) > 0
                        || crate::session::flood_remaining_for(bot) > 0;
                    if !suppressed {
                        if let Some(new_id) = one_local(short_code, bot, &id, "fresh_id").await {
                            return Some(id_body(short_code, bot, &new_id));
                        }
                    }
                    // The send was refused: the origin's id is still worth more
                    // than nothing, and the caller's own refresh can retry it.
                    return Some(body);
                }
            }
        }
    }
    None
}

/// The body of [`resolve_shortcode_status()`]. Deliberately unbounded: the budget
/// lives in the wrapper so there is exactly one place that can end a ladder early.
async fn resolve_shortcode_status_inner(
    short_code: &str,
    bot_id: &str,
    bypass_cache: bool,
    held: Option<&str>,
) -> (Value, u16) {
    let mut bot = bot_id.trim().to_string();
    if bot.is_empty() {
        bot = get_bot_id();
        if bot.is_empty() {
            return (resolve_shortcode_concurrent(short_code, &[]).await, 0);
        }
    }
    // A bot the origin has already retired is not asked again: the verdict is
    // recorded in `dead_bots.json`, and re-asking costs the player an origin
    // round-trip for an answer we already have.
    //
    // It is also a heal trigger: a lane can still be bound to that id (the verdict
    // landed through the batch path, or in an earlier process), and a request that
    // names it is the only proof the binding is still live and still wrong.
    if crate::session::is_bot_dead(&bot) {
        crate::session::heal_lane_after_dead_bot(
            &bot,
            "the origin had already retired this bot",
        );
        return (
            serde_json::json!({
                "ok": 0,
                "bot_dead": true,
                "bot_id": bot,
                "message": "This bot token is dead. Remove it and add a working bot token.",
            }),
            410,
        );
    }
    if !bypass_cache {
        if let Some(cached) = resolve_shortcode_cached(short_code, &bot) {
            return (cached, 200);
        }
    }

    // A REFUSED REFERENCE IS REFRESHED BEFORE THE ORIGIN'S FORCED LADDER (CHANGE 1+2).
    //
    // `bypass_cache` is the ladder's `force=1&nocache=1` rung, which every caller
    // reaches after Telegram said the reference is dead or stale. It used to go
    // straight to the origin's own forced re-mint Ã¢â‚¬â€ the slowest, rate-limited way to
    // get a fresh `file_reference` Ã¢â‚¬â€ while `mint_adopt` deliberately skipped the mint
    // on this branch. [`refresh_before_origin`] runs first now, and it is a ladder in
    // its own right: a READ of the message this client already sent, this process's own
    // live mint, the origin's ONE plain resolve (a warm row or an inline cold mint, no
    // flag), the origin's `fresh=1` mint (an id minted FOR this bot, the one thing the
    // local re-send could not produce Ã¢â‚¬â€ `MEDIA_EMPTY`), and finally the id the
    // caller holds; only when all of them decline is the forced ladder paid.
    //
    // It sits BEFORE the origin-down gate on purpose: rungs 1 and 3 need Telegram,
    // not WordPress, so a play can still recover while the origin is unreachable Ã¢â‚¬â€
    // `refresh_before_origin` drops only the rung that needs the origin. Nothing here
    // can change the request's outcome: on `None` the ladder below is byte-for-byte
    // what it was, and one log line has already named the reason.
    if bypass_cache {
        if let Some(body) = refresh_before_origin(short_code, &bot, held).await {
            return (body, 200);
        }
    }

    // Fail fast while the origin gate is armed.
    //
    // Without this, every Play re-ran the whole 20 s ladder to rediscover the same
    // outage: measured against a dead origin, two consecutive `/api/download` for
    // different codes took **20.0 s each** and the answer arrived after the player
    // had already given up. The cache lookup above still runs first, so a code whose
    // id is already held keeps working (and stays instant) through an outage.
    let down = crate::httpc::wp_origin_down_secs();
    if down > 0 {
        log(
            "resolve skipped - origin down, answering unreachable",
            &serde_json::json!({
                "short_code": short_code,
                "bot_id": bot,
                "for_secs": down,
            }),
        );
        return origin_unreachable_result();
    }

    // Cold miss: try the mint before the origin's plain relay.
    //
    // OFF BY DEFAULT (`PM_FRESH_FIRST=1` enables it). Measured 2026-11-25: the
    // origin-wide p50 for `fresh=1` is 0.139 s, but that average is dominated by
    // codes that are already warm somewhere; for a code that is cold everywhere the
    // mint is a real relay and cost 1.7-3.5 s, no better than the plain ask and one
    // extra call when it fails. Kept as an opt-in rung for callers that expect
    // mostly warm-but-stale codes.
    if !bypass_cache && fresh_first_enabled() {
        if let Some(body) = refresh_before_origin(short_code, &bot, None).await {
            return (body, 200);
        }
    }

    let url = format!("{}/resolve-file", wp_api_base());
    let mut params = vec![
        ("short_code".to_string(), short_code.to_string()),
        ("bot_id".to_string(), bot.clone()),
    ];
    if bypass_cache {
        params.push(("force".to_string(), "1".to_string()));
        params.push(("nocache".to_string(), "1".to_string()));
    }

    // THE FIRST COLD CALL GETS LONGER THAN THE RELAY (2026-11-30).
    //
    // This was 6 s. A cold code's relay completes in ~13 s, so the 6 s answer was
    // always "no id yet": the client discarded a call that was about to succeed,
    // then spent the retry ladder re-asking, and the first byte landed at 26 s on
    // every cold tap measured today. Waiting once, long enough to collect the
    // answer the relay is already producing, is the difference between 26 s and
    // the relay's own duration. The 45 s origin-down breaker still protects the
    // requests that come AFTER this one.
    let (mut res, mut status) = http_json_h_status_body(&url, &params, "GET", 14, &[]).await;
    if has_id(&res) {
        res = mint_adopt(short_code, &bot, res, bypass_cache).await;
        save_resolve_cache(short_code, &bot, &res);
        return (res, status);
    }
    if retire_if_dead(&bot, &mut res, status) {
        return (res, status);
    }
    // An unanswered resolve used to leave no trail at all: the caller answered
    // "Track not found" and nothing said why.
    log(
        "resolve returned no file id",
        &serde_json::json!({
            "short_code": short_code,
            "bot_id": bot,
            "status": status,
            "has_size": file_size_of(&res) > 0,
            "message": res.get("message").cloned().unwrap_or(Value::Null),
        }),
    );
    // The origin is not going to answer five seconds from now: the call that just
    // failed ARMED the gate. Everything below Ã¢â‚¬â€ the 5 s backoff and the three
    // 1.2/1.5/1.5 s polls Ã¢â‚¬â€ was pure dead wait with the answer already known,
    // measured at 9.4 s per Play against a dead origin.
    if status == 0 && crate::httpc::wp_origin_down_secs() > 0 {
        return origin_unreachable_result();
    }
    // An origin 5xx (or a request that never completed) is NOT a miss: the relay
    // is still running.
    //
    // 2026-11-30: NO SLEEP HERE. This used to sleep on the origin's `retry_after`
    // (flat 5 s, later min(advertised, 3 s)) and then re-ask the SAME plain URL with
    // the SAME 6 s ceiling. That was a hard block in a path that must not block:
    //
    //   - it cost 3 s on every cold tap for a relay that takes 10-15 s anyway, so
    //     it could never outlast the work it was waiting for;
    //   - the call it guarded asked the identical question, so the wait bought
    //     nothing the next rung does not;
    //   - the origin's answer is not a verdict either Ã¢â‚¬â€ a busy origin is exactly
    //     what the `fresh=1` ladder below is for, and that rung MINTS and answers
    //     in the same call.
    //
    // Go straight to the ladder. A flooded PAIR is handled where it belongs Ã¢â‚¬â€ by
    // the per-(sender, chat) flood mark, which fails that pair fast instead of
    // making the whole bot wait.
    if !has_id(&res) && (status >= 500 || status == 0) && !not_found_result(&res) {
        log(
            "origin busy - going straight to the fresh ladder (no sleep)",
            &serde_json::json!({"short_code": short_code, "bot_id": bot, "status": status}),
        );
    }
    // A refusing origin is worth remembering: the prefetchers must not pile on.
    if note_resolve_rate_limit(&res.to_string(), &bot) {
        return (res, status);
    }
    if not_found_result(&res) {
        return (res, status);
    }
    // A read-this-message answer is the fresh reference already; asking again would
    // only spend another origin call for the same message id.
    if !has_id(&res) && reads_message(&res) {
        return (res, status);
    }

    // Telegram background relay was just triggered: retry, WAITING WHAT THE ORIGIN ASKED.
    //
    // The rungs ask for `fresh=1` (mint now) instead of `force=1&nocache=1` (refresh the
    // stored reference). Measured on production origin traffic 2026-11-25 (400 samples
    // each): fresh p50 0.139 s with 75 % 200s, force p50 0.485 s with 40 % 200s. A retry
    // exists to OBTAIN an id, and the mint is the cheap way to get one.
    //
    // THE SPACING CHANGED ON 2026-12-02, because the origin did. The delays used to be a
    // fixed [300, 500, 900] ms, which was right when `fresh=1` was not budget-gated: the
    // mint answered in ~0.14 s p50, so a short wait was all it needed. The mint budget is
    // GLOBAL now (`RR_MINT_PER_MIN`), so a shed answer quotes `retry_after` (usually 5 s)
    // and a 300 ms retry lands inside the same closed minute — three calls spent against
    // an origin that is already refusing, for nothing.
    //
    // So the wait is the origin's own quote. A retry after it is worth doing because the
    // origin heals between attempts (a holder whose reference aged out is re-enqueued,
    // thin files are seeded into extra bots); retrying sooner than it asked is not.
    //
    // Still BOUNDED, in three ways, and never a "keep trying" loop: a fixed attempt
    // count, a cap on each wait, and a stop when the next wait plus its call would not
    // fit [`RESOLVE_BUDGET`]. When it gives up it returns the origin's last body, so the
    // caller answers 503 with the quoted `retry_after` — the honest answer while the
    // budget is closed.
    const RETRY_ATTEMPTS: usize = 3;
    const RETRY_WAIT_DEFAULT_SECS: u64 = 3;
    const RETRY_WAIT_CAP_SECS: u64 = 6;
    const RETRY_CALL_SECS: u64 = 6;
    let mut retry = params.clone();
    retry.retain(|(k, _)| k != "force" && k != "nocache");
    if !retry.iter().any(|(k, _)| k == "fresh") {
        retry.push(("fresh".to_string(), "1".to_string()));
    }
    let started = std::time::Instant::now();
    for _ in 0..RETRY_ATTEMPTS {
        let quoted = origin_retry_after(&res.to_string()).unwrap_or(0).max(0) as u64;
        let wait = if quoted > 0 {
            quoted.min(RETRY_WAIT_CAP_SECS)
        } else {
            RETRY_WAIT_DEFAULT_SECS
        };
        if started.elapsed().as_secs() + wait + RETRY_CALL_SECS > RESOLVE_BUDGET.as_secs() {
            log(
                "resolve retries stopped - the next wait would not fit the budget",
                &serde_json::json!({
                    "short_code": short_code,
                    "bot_id": bot,
                    "wait_s": wait,
                    "spent_s": started.elapsed().as_secs(),
                    "budget_s": RESOLVE_BUDGET.as_secs(),
                }),
            );
            break;
        }
        tokio::time::sleep(Duration::from_secs(wait)).await;
        let (r, s) = http_json_h_status_body(&url, &retry, "GET", RETRY_CALL_SECS, &[]).await;
        res = r;
        status = s;
        if has_id(&res) {
            res = mint_adopt(short_code, &bot, res, bypass_cache).await;
            save_resolve_cache(short_code, &bot, &res);
            return (res, status);
        }
        if reads_message(&res) {
            return (res, status);
        }
        if retire_if_dead(&bot, &mut res, status) {
            return (res, status);
        }
        if not_found_result(&res) {
            return (res, status);
        }
    }
    (res, status)
}

/// `fd_resolve_shortcode_concurrent()`: the PHP races candidate bots with
/// `curl_multi` and returns the first winner. This port walks the same
/// candidate order serially Ã¢â‚¬â€ identical results, and it avoids N concurrent
/// WordPress calls from one request (which the origin rate-limits).
///
/// Bounded by [`RESOLVE_BUDGET`] exactly like [`resolve_shortcode_status`], and
/// for the same reason: this is the fan-out every caller reaches when it has no
/// bot id, so `N bots Ãƒâ€” one budgeted attempt` was still an UNBOUNDED request.
/// Measured against an unreachable origin, `/api/resolve-shortcode` hung for
/// **76 s** Ã¢â‚¬â€ far past the router's 30 s kill Ã¢â‚¬â€ because the per-attempt budget
/// bounded each bot and never the walk.
pub async fn resolve_shortcode_concurrent(short_code: &str, candidates: &[String]) -> Value {
    match tokio::time::timeout(
        RESOLVE_BUDGET,
        resolve_shortcode_concurrent_inner(short_code, candidates),
    )
    .await
    {
        Ok(v) => v,
        Err(_) => {
            log(
                "concurrent resolve budget exceeded - answering busy instead of hanging",
                &serde_json::json!({
                    "short_code": short_code,
                    "budget_secs": RESOLVE_BUDGET.as_secs(),
                }),
            );
            serde_json::json!({
                "ok": 0,
                "message": "The origin is busy resolving this file. Retry in a few seconds.",
            })
        }
    }
}

async fn resolve_shortcode_concurrent_inner(short_code: &str, candidates: &[String]) -> Value {
    // The candidate ORDER is a cache decision, not a load-balancing one.
    //
    // A `file_id` is bot-specific and `resolve_shortcode_cached()` is keyed
    // `short_code:bot_id`, so whichever bot answers FIRST is the bot every later
    // request has to ask. This used to start at `pick_pool_bot()`, which
    // round-robins: consecutive resolves of the same code each picked a different
    // bot and each missed the row the previous one had just written. Measured on
    // 2026-10-26 against a fresh cache Ã¢â‚¬â€ one code, three requests, **three
    // different file_ids** in 468/159/13632 ms, while the same code with the
    // active bot pinned answered the IDENTICAL id in 5 ms and 3 ms.
    //
    // So: explicit candidates first (a caller that names bots owns the order),
    // then the ACTIVE bot Ã¢â‚¬â€ what the single-bot path and every `/stream` already
    // use Ã¢â‚¬â€ and only then the pool rotation as fallback.
    let mut bots: Vec<String> = Vec::new();
    for c in candidates {
        let c = c.trim();
        if !c.is_empty() && !crate::session::is_bot_dead(c) && !bots.iter().any(|b| b == c) {
            bots.push(c.to_string());
        }
    }
    let active = get_bot_id();
    if !active.is_empty() && !crate::session::is_bot_dead(&active) && !bots.iter().any(|b| b == &active) {
        bots.push(active);
    }
    if let Some(picked) = pick_pool_bot() {
        let id = picked.get("bot_id").and_then(|v| v.as_str()).unwrap_or("");
        if !id.is_empty() && !bots.iter().any(|b| b == id) {
            bots.push(id.to_string());
        }
    }
    for b in get_bot_pool() {
        let id = b.get("bot_id").and_then(|v| v.as_str()).unwrap_or("");
        if !id.is_empty() && !crate::session::is_bot_dead(id) && !bots.iter().any(|b| b == id) {
            bots.push(id.to_string());
        }
    }
    // The api_id lanes serve the body; their bots are candidates too (2026-12-18).
    // The local pool is often empty on a desktop install, so without this the
    // "concurrent" race ran one bot while 19 lanes minted for the same code.
    for id in lane_warm_targets("") {
        if !crate::session::is_bot_dead(&id) && !bots.iter().any(|b| b == &id) {
            bots.push(id);
        }
    }

    let mut last = Value::Object(serde_json::Map::new());
    // A bot the origin quoted a wait for goes to the BACK of the order, not out of
    // the list: trying it first is what hammered a bot banned for 10 072 s every
    // fifteen seconds, while dropping it entirely could empty the candidate set
    // when every bot is flooded — which is worse than slow.
    let (ready, parked): (Vec<String>, Vec<String>) = bots
        .into_iter()
        .partition(|b| crate::session::flood_remaining_for(b) == 0);
    if !parked.is_empty() {
        log(
            "resolve candidates reordered - quoted-wait bots last",
            &serde_json::json!({
                "short_code": short_code,
                "ready": ready.len(),
                "parked": parked.len(),
            }),
        );
    }
    // EVERY CANDIDATE BOT IS ASKED AT ONCE, FIRST USABLE ANSWER WINS (2026-12-18).
    //
    // Sequential probing made the whole pool wait behind the first bot's cold
    // mint (~10 s) while another bot answered in ~1 s; the download pre-flight
    // then hit its 15 s budget and answered 503 ORIGIN_BUSY while the winning
    // id was already sitting in a lane's mint cache. Dropping `racing` cancels
    // the losers, so no request outlives the race.
    let mut racing: FuturesUnordered<_> = ready
        .into_iter()
        .chain(parked)
        .map(|bot| {
            let sc = short_code.to_string();
            async move {
                let res = resolve_shortcode(&sc, &bot, false).await;
                (bot, res)
            }
        })
        .collect();

    while let Some((bot, res)) = racing.next().await {
        if has_id(&res) {
            return res;
        }
        if not_found_result(&res) {
            return res;
        }
        let busy = note_resolve_rate_limit(&res.to_string(), &bot);
        if res.is_object() && !res.as_object().map(|o| o.is_empty()).unwrap_or(true) {
            last = res;
        }
        // A BUSY ORIGIN IS A GLOBAL VERDICT, not a per-bot miss.
        //
        // Once one bot quotes a wait no other bot can succeed either, so stop
        // the race instead of letting the rest of the pool hammer the endpoint.
        if busy {
            return last;
        }
    }
    last
}

/// A batch row the origin QUEUED rather than resolved.
///
/// These are the origin's own paced prewarm queue talking back: its batch
/// endpoint never relays inline, it stores the code in `tgfile_prewarm_pending_{bot}`
/// (cap 40, newest-first) and lets `tgfile_messageids_drain` do the send at its own
/// rate. Such a code is **not** missing and must never be retried inline.
pub(crate) fn is_pending_row(v: &Value) -> bool {
    let m = v
        .get("message")
        .and_then(|x| x.as_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    m.contains("enqueued")
        || m.contains("deferred")
        || m.contains("background warmup")
        || v.get("deferred").map(|d| !d.is_null()).unwrap_or(false)
}

/// A row that positively proves the file does not exist.
fn is_absent_row(v: &Value) -> bool {
    v.get("message")
        .and_then(|m| m.as_str())
        .map(|m| m.to_ascii_lowercase().contains("not found"))
        .unwrap_or(false)
}

/// Per-key async locks, so N concurrent callers for the same code set run ONE
/// origin request and the rest await its memo.
fn batch_lock(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    static LOCKS: OnceLock<Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> = OnceLock::new();
    let map = LOCKS.get_or_init(|| Mutex::new(HashMap::new()));
    let mut g = match map.lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    if g.len() > 256 {
        // Drop only the entries nobody else is holding.
        g.retain(|_, v| Arc::strong_count(v) > 1);
    }
    g.entry(key.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// Stable memo key for a code set: ORDER-INDEPENDENT, so the same list built in a
/// different order reuses one answer.
fn batch_memo_key(codes: &[String], bot_id: &str) -> String {
    let mut sorted: Vec<&str> = codes.iter().map(|s| s.as_str()).collect();
    sorted.sort_unstable();
    sorted.dedup();
    format!("{}|{}", bot_id, sorted.join(","))
}

/// Split a code list into `/resolve-files` payloads the origin will not truncate.
fn chunk_codes(codes: Vec<String>) -> Vec<Vec<String>> {
    if codes.is_empty() {
        return Vec::new();
    }
    codes.chunks(BATCH_CHUNK).map(|c| c.to_vec()).collect()
}

/// `fd_resolve_shortcodes_batch()`: the WordPress BATCH endpoint, one round trip
/// per [`BATCH_CHUNK`].
///
/// This is the CHEAP endpoint and it must stay the only one a prefetch uses. The
/// origin answers it from Redis plus three batched Manticore queries and never
/// relays inline (main.php:5515). `/resolve-file` is a different animal: it takes
/// a 15 s `tgfile_relay_lock_{bot}_{code}` and runs a real bot-to-bot media relay
/// (core-files.php:3685), so a per-code fallback here converts one cheap request
/// into N expensive ones Ã¢â‚¬â€ measured on a phone as a 285-code warm turning into 285
/// consecutive HTTP 503s that starved the user's own Play.
///
/// `allow_singles` therefore defaults OFF for every prefetch path. It exists for
/// the interactive refresh during playback, where a human is waiting on the first
/// byte and there is no later chance to fill the cache.
pub async fn resolve_shortcodes_batch(
    short_codes: &[String],
    bot_id: &str,
    timeout: u64,
) -> HashMap<String, Value> {
    resolve_shortcodes_batch_ext(short_codes, bot_id, timeout, true).await
}

/// [`resolve_shortcodes_batch()`] that never falls back to `/resolve-file`.
pub async fn resolve_shortcodes_batch_prefetch(
    short_codes: &[String],
    bot_id: &str,
    timeout: u64,
) -> HashMap<String, Value> {
    resolve_shortcodes_batch_ext(short_codes, bot_id, timeout, false).await
}

pub async fn resolve_shortcodes_batch_ext(
    short_codes: &[String],
    bot_id: &str,
    timeout: u64,
    allow_singles: bool,
) -> HashMap<String, Value> {
    let mut out: HashMap<String, Value> = HashMap::new();
    let mut seen: HashSet<String> = HashSet::new();
    let codes: Vec<String> = short_codes
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen.insert(s.clone()))
        .collect();
    if codes.is_empty() {
        return out;
    }
    let effective = if bot_id.trim().is_empty() {
        get_bot_id()
    } else {
        bot_id.trim().to_string()
    };
    // The batch is for CACHE FILLING. A code that already has a full resolve row
    // for this bot is part of the answer, not another reason to call the origin.
    for code in &codes {
        if let Some(row) = resolve_shortcode_cached(code, &effective) {
            out.insert(code.clone(), row);
        }
    }
    let codes: Vec<String> = codes
        .into_iter()
        .filter(|code| !out.contains_key(code))
        .collect();
    if codes.is_empty() {
        return out;
    }

    // Ã¢â€â‚¬Ã¢â€â‚¬ Request coalescing + client-side memo Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬
    // The memo key is order-independent, so two callers that walk the same list
    // differently still share one origin request. The lock makes the SECOND
    // caller wait for the first instead of firing its own Ã¢â‚¬â€ the standard
    // single-flight arrangement, and the only thing that stops a browse burst
    // (several tabs, or one tab re-opened) from multiplying the request count.
    let memo_key = batch_memo_key(&codes, &effective);
    if let Some(hit) = cache::get("resolve_batch", &memo_key) {
        if let Some(obj) = hit.get("results").and_then(|v| v.as_object()) {
            log(
                "resolve batch memo hit - no origin request",
                &serde_json::json!({"codes": codes.len(), "bot_id": effective}),
            );
            out.extend(obj.iter().map(|(k, v)| (k.clone(), v.clone())));
            return out;
        }
    }
    let gate = batch_lock(&memo_key);
    let _held = gate.lock().await;
    // Re-check under the lock: the caller we queued behind may have just filled it.
    if let Some(hit) = cache::get("resolve_batch", &memo_key) {
        if let Some(obj) = hit.get("results").and_then(|v| v.as_object()) {
            log(
                "resolve batch memo hit after coalescing",
                &serde_json::json!({"codes": codes.len(), "bot_id": effective}),
            );
            out.extend(obj.iter().map(|(k, v)| (k.clone(), v.clone())));
            return out;
        }
    }

    let chunks = chunk_codes(codes.clone());
    let mut origin_calls = 0usize;
    for chunk in &chunks {
        let url = format!("{}/resolve-files", wp_api_base());
        // NO `_t` cache-buster: PM-Auth already proves freshness, and a unique
        // URL per call only defeats the origin's own caching.
        let params = vec![
            ("short_codes".to_string(), chunk.join(",")),
            ("bot_id".to_string(), effective.clone()),
        ];
        // THE 4xx BODY IS THE VERDICT, and on this endpoint it is the ONLY place
        // the dead-destination envelope appears. `http_json()` discards a non-2xx
        // body, so a batch answered with `410 {"stage":"dest_dead",
        // "short_codes":[...],"action":"reenroll"}` reached every caller as "the
        // origin did not answer for these codes" — nothing retired the bot, nothing
        // re-enrolled it, and the same lane bot was asked again on the next list.
        let (res, status) = http_json_h_status_body(&url, &params, "GET", timeout, &[]).await;
        origin_calls += 1;
        if dest_dead_verdict(&res) {
            let dead = {
                let quoted = verdict_bot_id(&res);
                if quoted.is_empty() {
                    effective.clone()
                } else {
                    quoted
                }
            };
            let mut verdict = res;
            // Retires the row AND re-enrols the api_id lane it belongs to (see
            // `session::heal_lane_after_dead_bot`).
            retire_if_dead(&dead, &mut verdict, status);
            // No later chunk can do better: the bot the whole call is bound to is
            // gone. The caller's per-code fallback answers from the recorded dead
            // verdict without another origin call.
            break;
        }
        // A batch answer can be the origin's way of saying "slow down". Learn it
        // here as well, or a batch-only design has no feedback signal at all
        // (this used to be reachable only from the singular ladder).
        note_resolve_rate_limit(&res.to_string(), &effective);
        if let Some(results) = res.get("results").and_then(|v| v.as_object()) {
            for code in chunk {
                let Some(row) = results.get(code) else { continue };
                if !row.is_object() {
                    continue;
                }
                out.insert(code.clone(), row.clone());
                if has_id(row) && !effective.is_empty() {
                    // The batch row now carries the SAME shape as a single resolve
                    // Ã¢â‚¬â€ title, mime, extension, file_size, file_type, performer,
                    // duration (main.php:5820) Ã¢â‚¬â€ so persisting it is what makes
                    // `cached_duration()`/`cached_part()` work on the next list
                    // open without a second round trip.
                    let mut merged = resolve_shortcode_cached(code, &effective)
                        .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
                    if let (Some(dst), Some(src)) = (merged.as_object_mut(), row.as_object()) {
                        for (k, v) in src {
                            dst.insert(k.clone(), v.clone());
                        }
                    }
                    save_resolve_cache(code, &effective, &merged);
                }
            }
        }
    }

    if allow_singles {
        for code in &codes {
            // A refusing origin must STOP the per-code fallback, not walk it.
            if resolve_cooldown_remaining_sec() > 0 {
                log(
                    "resolve batch singles stopped (origin busy)",
                    &serde_json::json!({"remaining_codes": codes.len(), "bot_id": effective}),
                );
                break;
            }
            let Some(row) = out.get(code) else {
                // The origin did not answer for this code at all (truncated list,
                // dropped chunk) Ã¢â‚¬â€ that is not evidence of absence, but it is also
                // not something the batch can fix. Leave it for the Play.
                continue;
            };
            if has_id(row) {
                continue;
            }
            // QUEUED is not MISSING. Asking `/resolve-file` here is exactly the
            // storm this function is built to avoid: the origin already has the
            // code in its paced queue, and a relay now would fight that drain for
            // the same per-code lock.
            if is_pending_row(row) || is_absent_row(row) {
                continue;
            }
            let single = resolve_shortcode(code, &effective, false).await;
            out.insert(code.clone(), single);
        }
    } else {
        let queued = codes
            .iter()
            .filter(|c| out.get(*c).map(is_pending_row).unwrap_or(false))
            .count();
        if queued > 0 {
            log(
                "resolve batch queued at origin (no relay fired)",
                &serde_json::json!({
                    "queued": queued, "codes": codes.len(),
                    "chunks": chunks.len(), "bot_id": effective,
                }),
            );
        }
    }

    if !out.is_empty() {
        // A purely-queued answer must not be memoised as if it were a result: the
        // origin's own drain fills these within seconds, and a long memo would keep
        // replaying "queued" long after the ids exist.
        let all_queued = out
            .values()
            .all(|r| !has_id(r) && is_pending_row(r));
        let ttl = if all_queued {
            BATCH_PENDING_MEMO_TTL
        } else {
            BATCH_MEMO_TTL
        };
        cache::put(
            "resolve_batch",
            &memo_key,
            &serde_json::json!({ "results": out }),
            ttl,
            0,
        );
    }
    log(
        "resolve batch done",
        &serde_json::json!({
            "codes": codes.len(), "origin_calls": origin_calls,
            "allow_singles": allow_singles, "bot_id": effective,
        }),
    );
    out
}

/// How long the origin is refusing resolves for, in seconds (0 = clear).
///
/// The TDLib app keeps `resolveCooldownUntilMs` for exactly this reason: opening a
/// catalog page fires 24 prefetches at once, and before this gate the device logged
/// `[Resolve] upstream rate limit Ã¢â‚¬â€ pausing resolves for 5s` AND `[PostFiles] page 0
/// failed: timeout` **in the same second** Ã¢â‚¬â€ the prefetches were the load that
/// tripped the limiter. Prefetchers consult this before adding work.
pub fn resolve_cooldown_remaining_sec() -> i64 {
    // Was `resolve_cooldown.marker` (mtime + a number in the file = two syscalls on
    // every prewarm decision). The deadline is now the value itself.
    let Some(v) = cache::get("cooldown", "resolve") else {
        return 0;
    };
    let until = v.get("until").and_then(|x| x.as_i64()).unwrap_or(0);
    (until - crate::storage::now()).max(0)
}

/// The wait an origin answer quotes, when it quotes one.
///
/// The origin relays Telegram's own flood: `429 {"retry_after": 10072}` means the
/// bot it tried is banned for ~2.8 hours, and retrying it in fifteen seconds is
/// what a live phone spent an evening doing (every stream `ORIGIN_BUSY`, the log
/// full of `mint_lane resend … attempt:3` against the same banned bot).
fn origin_retry_after(msg: &str) -> Option<i64> {
    let lower = msg.to_ascii_lowercase();
    let at = lower.find("retry_after").or_else(|| lower.find("retry after"))?;
    let rest = &lower[at..];
    let digits: String = rest
        .chars()
        .skip_while(|c| !c.is_ascii_digit())
        .take_while(|c| c.is_ascii_digit())
        .collect();
    digits.parse::<i64>().ok().filter(|s| *s > 0)
}

/// A bot the origin quoted a wait for is parked for that wait, so the NEXT resolve
/// picks a different one instead of hammering this one.
///
/// Capped at an hour: the quote is Telegram's and is usually right, but a bad
/// value must not take a bot out for the rest of the day — and the re-quote
/// re-parks it if the flood is still on.
fn park_flooded_bot(bot_id: &str, msg: &str) -> i64 {
    const ORIGIN_FLOOD_CAP_SECS: i64 = 3600;
    let Some(quoted) = origin_retry_after(msg) else {
        return 0;
    };
    if bot_id.trim().is_empty() {
        return 0;
    }
    let secs = quoted.min(ORIGIN_FLOOD_CAP_SECS);
    let recorded = crate::session::note_flood_seconds(bot_id, secs, msg);
    if recorded > 0 {
        log(
            "origin quoted a wait - parking that bot",
            &serde_json::json!({
                "bot_id": bot_id,
                "quoted_s": quoted,
                "parked_s": recorded,
                "capped": quoted > ORIGIN_FLOOD_CAP_SECS,
            }),
        );
    }
    recorded
}

fn note_resolve_rate_limit(msg: &str, bot_id: &str) -> bool {
    let lower = msg.to_ascii_lowercase();
    // NOTE: "server busy" is deliberately NOT here. It is the origin QUEUEING
    // work, not Telegram refusing us: the log line in the caller says "going
    // straight to the fresh ladder (no sleep)", and treating it as a flood both
    // parked a healthy bot and returned before that ladder ever ran — so a cold
    // code answered 503 from /stream while `fresh=1` on the same code answered
    // 200 immediately. Measured 2026-12-02: plain 503 in 280 ms, fresh 200 in
    // 3.3 s on the same (code, bot).
    let hit = lower.contains("rate limit")
        || lower.contains("flood")
        || lower.contains("too many requests")
        || lower.contains("retry after");
    if hit {
        // The GLOBAL pause stays short on purpose: it throttles prefetchers, and a
        // long one would stop the bots that are healthy too. The per-bot wait is
        // what the origin actually quoted, and it is recorded against that bot.
        let secs = 5i64.max(15);
        cache::put(
            "cooldown",
            "resolve",
            &serde_json::json!({"until": crate::storage::now() + secs}),
            secs,
            0,
        );
        log(
            "resolve rate limited - pausing prefetches",
            &serde_json::json!({"seconds": secs, "bot_id": bot_id, "message": msg}),
        );
        park_flooded_bot(bot_id, msg);
    }
    hit
}

/// How many codes of a list are warmed per LANE bot (`PM_LANE_WARM_CODES`).
///
/// A Telegram `file_id` is per bot, so a row warmed for the bot that rendered the
/// list is a COLD row for every lane bot. Measured 2026-11-28: a title whose rows
/// existed for all six lane bots started on 6 lanes at ~500 ms TTFB; a title with
/// no lane rows started on ONE lane at 8.3 s, because each lane's first mint
/// exceeded the body's 6 s setup window and was dropped.
///
/// The origin cannot do this for us: its batch endpoint warms exactly one
/// `bot_id`, and the background drain that is supposed to finish the job is
/// `disabled` + inactive on the box, so a queued code never becomes a row. The
/// only thing that creates a lane's row is a resolve addressed to that lane's
/// bot, which is what this does Ã¢â‚¬â€ ahead of time, for the codes at the top of the
/// list (the ones a viewer actually taps).
///
/// Defaults to ALL codes: every code in the list gets a warm pass per lane bot.
/// The per-request bound is [`BATCH_CHUNK`] (50). An explicit `PM_LANE_WARM_CODES`
/// still caps the pass (and `0` disables it); it is no longer clamped to
/// [`PREWARM_HARD_CAP`]. [`usize::MAX`] means "all codes".
pub fn lane_warm_code_cap() -> usize {
    lane_warm_code_cap_from(crate::storage::env("PM_LANE_WARM_CODES").as_deref())
}

/// Pure half of [`lane_warm_code_cap`] so the default and the env override can be
/// tested without touching the process environment.
fn lane_warm_code_cap_from(raw: Option<&str>) -> usize {
    match raw {
        Some(v) => v.trim().parse::<usize>().unwrap_or(usize::MAX),
        None => usize::MAX,
    }
}

/// Every bot a body could be served by right now: the primary first, then each
/// lane whose bot has a session. Deduped, so a single-lane install yields just
/// the primary and the pass is the identity.
pub fn lane_warm_targets(primary: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let primary = primary.trim();
    if !primary.is_empty() {
        out.push(primary.to_string());
    }
    if let Some(reg) = crate::lanes::registry() {
        for lane in reg.lanes() {
            let bot = lane.bot_id();
            if bot.is_empty() || !crate::telegram::has_session_file(&bot) {
                continue;
            }
            if !out.iter().any(|b| b == &bot) {
                out.push(bot);
            }
        }
    }
    out
}

/// Give every LANE bot its own row for the codes of a list, in parallel (four lanes
/// in flight at once).
///
/// Returns `(lanes_warmed, codes_resolved)`. The primary is a target like any
/// other (first in `lane_warm_targets`); there is no separate primary pass. Any
/// code this process already holds a full resolve for is skipped per bot.
///
/// ONE batch request per lane, not one `/resolve-file` relay per (code, lane).
/// The relay form was measured at 15 s per code with a 250 ms gap between them,
/// so seven lanes Ãƒâ€” three codes was ~a minute of origin relays contending with
/// live streams for the same per-bot lock. `/resolve-files` answers the rows the
/// lane already has and parks the rest in the origin's own paced queue, which is
/// exactly the work this pass wants Ã¢â‚¬â€ and it costs a request, not a send.
pub async fn warm_lane_bots(codes: &[String], primary: &str) -> (usize, usize) {
    use futures_util::StreamExt as _;

    let cap = lane_warm_code_cap();
    if cap == 0 {
        return (0, 0);
    }
    let targets = lane_warm_targets(primary);
    if targets.is_empty() {
        return (0, 0);
    }
    let mut seen: HashSet<String> = HashSet::new();
    let mut wanted: Vec<String> = codes
        .iter()
        .map(|c| c.trim().to_string())
        .filter(|c| !c.is_empty() && seen.insert(c.clone()))
        .collect();
    if cap != usize::MAX {
        wanted.truncate(cap);
    }
    if wanted.is_empty() {
        return (0, 0);
    }
    // Every target (the primary first, then every lane bot with a session), minus
    // the ones already retired. Each gets the codes it neither has cached nor was
    // just proven to miss.
    let jobs: Vec<(String, Vec<String>)> = targets
        .iter()
        .filter(|bot| !crate::session::is_bot_dead(bot))
        .filter_map(|bot| {
            let missing: Vec<String> = wanted
                .iter()
                .filter(|c| {
                    resolve_shortcode_cached(c, bot).is_none()
                        && cache::get("resolve_miss", &miss_key(c, bot)).is_none()
                })
                .cloned()
                .collect();
            if missing.is_empty() {
                None
            } else {
                Some((bot.clone(), missing))
            }
        })
        .collect();
    // The batch endpoint is cheap and the request is already in the background, so
    // fan the lanes out four at a time instead of one after another. Each call still
    // chunks at BATCH_CHUNK inside resolve_shortcodes_batch_ext.
    let results: Vec<(String, usize, WarmupResult)> = futures_util::stream::iter(jobs)
        .map(|(bot, missing)| async move {
            let n = missing.len();
            let res = warmup_resolve_batch(&missing, &bot).await;
            (bot, n, res)
        })
        .buffer_unordered(4)
        .collect()
        .await;
    let mut lanes = 0usize;
    let mut warmed = 0usize;
    for (bot, code_count, res) in results {
        lanes += 1;
        warmed += res.resolved;
        // ONLY a proven absence suppresses a retry (per bot). A code the origin
        // merely QUEUED is in flight and must stay retryable.
        for code in &res.failed_codes {
            cache::put(
                "resolve_miss",
                &miss_key(code, &bot),
                &serde_json::json!(1),
                RESOLVE_MISS_TTL,
                0,
            );
        }
        log(
            "lane warm batch",
            &serde_json::json!({
                "bot_id": bot,
                "codes": code_count,
                "resolved": res.resolved,
                "queued": res.pending,
                "unknown": res.unknown,
            }),
        );
    }
    (lanes, warmed)
}

/// `fd_prewarm_streams_batch()` (backend.php:3701) and the Kotlin twin.
///
/// A stream list is built from file METADATA only; the Bot API `file_id` is
/// resolved later, when the player asks for bytes Ã¢â‚¬â€ so the first Play paid a
/// 1-3 s resolve. This warms every short code of the list that is not already
/// cached, in the BACKGROUND, so Play on a title you just browsed is instant.
/// Never blocks the response and never fails it: a resolve error is only logged.
///
/// Returns how many codes were sent to the background (0 = all already warm).
pub fn prewarm_streams_batch(codes: Vec<String>, bot_id: &str, context: &str) -> usize {
    prewarm_streams_batch_limited(codes, bot_id, context, 12)
}

/// Formerly "how many codes one prewarm may resolve" Ã¢â‚¬â€ now historical.
///
/// The measurement behind it is still true: warming a 285-code movie list turned
/// into 285 separate `/resolve-file` calls, every one **HTTP 503** ("server busy
/// resolving file"), starving the user's own Play (11.7 s to first byte). But the
/// conclusion drawn from it was wrong. The 503 storm came from the **per-code
/// `/resolve-file` fallback**, not from asking about many codes Ã¢â‚¬â€ and capping the
/// pass at 12 only hid that while leaving every other code permanently cold.
///
/// Both halves are fixed properly now: the fallback is gone from every prefetch
/// path ([`resolve_shortcodes_batch_prefetch`]), and the payload bound is
/// [`BATCH_CHUNK`] (50, the origin's own hard cap). Kept as a named constant only
/// so existing callers keep compiling; it no longer truncates anything.
pub const PREWARM_LIMIT: usize = 12;

pub fn prewarm_streams_batch_limited(
    codes: Vec<String>,
    bot_id: &str,
    context: &str,
    limit: usize,
) -> usize {
    let effective = if bot_id.trim().is_empty() {
        get_bot_id()
    } else {
        bot_id.trim().to_string()
    };
    if effective.is_empty() {
        return 0;
    }
    // The whole code set, deduped: the pass below runs over EVERY target (the
    // primary first, then each lane bot with a session) in one fan-out.
    let all_codes: Vec<String> = {
        let mut seen: HashSet<String> = HashSet::new();
        codes
            .iter()
            .map(|c| c.trim().to_string())
            .filter(|c| !c.is_empty() && seen.insert(c.clone()))
            .collect()
    };
    if all_codes.is_empty() {
        return 0;
    }
    // What is still cold for the PRIMARY (the list's own bot): kept for the return
    // value and the log. Every target gets the same question asked per bot inside
    // `warm_lane_bots`.
    let missing: Vec<String> = all_codes
        .iter()
        .filter(|c| match resolve_shortcode_cached(c, &effective) {
            Some(v) if has_id(&v) => false,
            // A code the origin just refused is not worth another attempt yet.
            _ => cache::get("resolve_miss", &miss_key(c, &effective)).is_none(),
        })
        .cloned()
        .collect();
    let targets = lane_warm_targets(&effective);
    let any_missing = !missing.is_empty()
        || targets
            .iter()
            .filter(|bot| !crate::session::is_bot_dead(bot))
            .any(|bot| {
                all_codes.iter().any(|c| {
                    resolve_shortcode_cached(c, bot).is_none()
                        && cache::get("resolve_miss", &miss_key(c, bot)).is_none()
                })
            });
    if !any_missing {
        return 0;
    }
    // The `limit` argument no longer truncates the code set.
    //
    // It used to cap the PASS, which was protecting the wrong thing: the origin's
    // batch endpoint is Redis-only (main.php:5555) and paces its own enqueue out
    // of the request (10 codes per call, chunks of 5, 60 ms apart, cap 40 pending
    // per bot). Truncating to 12 meant a 285-row list seeded at most 12 codes into
    // that queue and left 273 permanently cold, while the pass itself was what
    // fell through to the expensive `/resolve-file` relay. The per-REQUEST bound
    // that actually matters lives in `chunk_codes()` ([`BATCH_CHUNK`] = 50); the
    // SIZE cap is gone (2026-11-30) Ã¢â‚¬â€ a 100-row film list carries 216 codes
    // (joined/split rows hold several each), and truncating the pass to 40 threw
    // 176 of them away before the origin ever saw them.
    //
    // `limit` stays a no-op: the pass is bounded by the origin's queue, not here.
    let _ = limit;
    let before = missing.len();
    if before > 100 {
        // Informational only Ã¢â‚¬â€ nothing is dropped. Keeps the "why is this request
        // taking 2 s" question answerable from one log line.
        log(
            "prewarm is sending a very large pass",
            &serde_json::json!({"context": context, "missing": before}),
        );
    }
    if resolve_cooldown_remaining_sec() > 0 {
        log(
            "prewarm skipped (resolve cooldown)",
            &serde_json::json!({"context": context, "missing": before}),
        );
        return 0;
    }
    // Never compete with live playback: a resolve in flight holds the same origin
    // and Telegram budget the stream needs.
    if crate::download::active_streams() > 0 {
        log(
            "prewarm skipped (stream active)",
            &serde_json::json!({"context": context, "missing": before}),
        );
        return 0;
    }
    let n = missing.len();
    let ctx = context.to_string();
    log(
        "prewarm streams batch",
        &serde_json::json!({"context": ctx, "missing": n, "bot_id": effective,
                            "targets": targets.len()}),
    );
    // Detached: the list goes back to the player now. `warmup_resolve_batch`
    // persists each hit, so the NEXT Play skips the resolve entirely.
    //
    // This path NEVER falls back to `/resolve-file`: the origin's batch endpoint
    // already parked every code it could not answer in its own paced queue, and a
    // relay here would contend with that drain for the same `tgfile_relay_lock`.
    tokio::spawn(async move {
        // ONE fan-out over every target (primary + lanes): one `/resolve-files`
        // batch per bot, four in flight. There is no separate primary pass; the
        // primary is simply the first target `lane_warm_targets` returns.
        let t0 = std::time::Instant::now();
        let (lanes, resolved) = warm_lane_bots(&all_codes, &effective).await;
        log(
            "prewarm streams batch finished",
            &serde_json::json!({
                "context": ctx,
                "targets": targets.len(),
                "lanes_warmed": lanes,
                "resolved": resolved,
                "ms": t0.elapsed().as_millis() as u64,
            }),
        );
    });
    n
}

pub struct WarmupResult {
    pub total: usize,
    pub resolved: usize,
    /// Codes the origin QUEUED into its own paced prewarm drain.
    ///
    /// Kept apart from [`Self::failed`] on purpose: a queued code will be warm in
    /// seconds without us doing anything, and treating it as a miss (which the
    /// caller turns into a `resolve_miss` suppression) is what kept the row a
    /// viewer was about to tap cold.
    pub pending: usize,
    /// Codes the origin said NOTHING about: a dropped chunk, a truncated list, or
    /// a request it never answered (504 at the gate's ceiling).
    ///
    /// This used to be counted as `pending`, which is how a 20 s timeout with
    /// **zero** work done came back looking like "10 codes queued at the origin".
    /// It is neither queued nor absent, so it gets its own count and stays
    /// retryable.
    pub unknown: usize,
    pub failed: usize,
    pub failed_codes: Vec<String>,
    pub pending_codes: Vec<String>,
    pub unknown_codes: Vec<String>,
    pub results: HashMap<String, Value>,
    pub bot_id: String,
}

/// `fd_warmup_resolve_batch()`: resolve and PERSIST so the next Play is instant.
///
/// Prefetch ONLY Ã¢â‚¬â€ it never calls `/resolve-file`. Anything the batch endpoint
/// could not answer is already in the origin's queue by the time this returns.
pub async fn warmup_resolve_batch(short_codes: &[String], bot_id: &str) -> WarmupResult {
    let mut seen: HashSet<String> = HashSet::new();
    let unique: Vec<String> = short_codes
        .iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty() && seen.insert(s.clone()))
        .collect();
    let effective = if bot_id.trim().is_empty() {
        get_bot_id()
    } else {
        bot_id.trim().to_string()
    };
    let results = resolve_shortcodes_batch_prefetch(&unique, &effective, 60).await;
    let mut resolved = 0usize;
    let mut failed_codes: Vec<String> = Vec::new();
    let mut pending_codes: Vec<String> = Vec::new();
    let mut unknown_codes: Vec<String> = Vec::new();
    for code in &unique {
        match results.get(code) {
            Some(row) if has_id(row) => resolved += 1,
            Some(row) if is_pending_row(row) => pending_codes.push(code.clone()),
            // No row at all = the origin did not speak about this code (dropped
            // chunk / truncated list / 504). That is "unknown", not "absent" Ã¢â‚¬â€ do
            // not suppress it, the next pass will ask again.
            None => unknown_codes.push(code.clone()),
            Some(_) => failed_codes.push(code.clone()),
        }
    }
    log(
        "warmup resolve batch completed",
        &serde_json::json!({
            "total": unique.len(),
            "resolved": resolved,
            "queued": pending_codes.len(),
            "unknown": unknown_codes.len(),
            "failed": failed_codes.len(),
            "bot_id": effective
        }),
    );
    WarmupResult {
        total: unique.len(),
        resolved,
        pending: pending_codes.len(),
        unknown: unknown_codes.len(),
        failed: failed_codes.len(),
        failed_codes,
        pending_codes,
        unknown_codes,
        results,
        bot_id: effective,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The origin's quote is the only number that matters for how long a bot is
    /// useless, and it is Telegram's, not ours.
    #[test]
    fn the_origin_retry_after_is_parsed_from_its_answer() {
        assert_eq!(origin_retry_after("{\"retry_after\":10072}"), Some(10072));
        assert_eq!(
            origin_retry_after("{\"message\":\"Upstream Telegram rate limit\",\"retry_after\":137}"),
            Some(137)
        );
        assert_eq!(origin_retry_after("retry after 40 seconds"), Some(40));
        assert_eq!(origin_retry_after("{\"retry_after\":0}"), None);
        assert_eq!(origin_retry_after("File not found for this request"), None);
        assert_eq!(origin_retry_after(""), None);
    }

    /// A quoted wait parks THAT bot, capped, and leaves the others alone — which is
    /// the self-heal: the next resolve picks a bot that is not banned.
    #[test]
    fn a_quoted_wait_parks_only_the_bot_that_hit_it() {
        let bot = "test-origin-flood-bot";
        let quoted = park_flooded_bot(bot, "{\"retry_after\":10072}");
        assert_eq!(quoted, 3600, "a 2.8-hour quote is capped at an hour");
        assert!(
            crate::session::flood_remaining_for(bot) > 0,
            "the bot is parked for the next resolve to skip"
        );
        assert_eq!(
            crate::session::flood_remaining_for("test-origin-flood-other"),
            0,
            "another bot is untouched"
        );
        assert_eq!(park_flooded_bot("test-origin-flood-bot2", "{\"ok\":0}"), 0);
        assert_eq!(park_flooded_bot("", "{\"retry_after\":5}"), 0);
    }

    /// No lane registry is published in a test binary, so the lane warm-up pass
    /// must collapse to the bot that already rendered the list Ã¢â‚¬â€ never to nothing,
    /// and never to a phantom bot.
    #[test]
    fn lane_warm_targets_keep_only_bots_that_can_serve() {
        assert_eq!(lane_warm_targets("bot_a"), vec!["bot_a".to_string()]);
        assert_eq!(lane_warm_targets("  bot_a  "), vec!["bot_a".to_string()]);
        assert!(lane_warm_targets("").is_empty());
    }

    /// The lane warm pass is uncapped by default; only an explicit
    /// `PM_LANE_WARM_CODES` limits it, and `0` still disables it.
    #[test]
    fn lane_warm_code_cap_defaults_to_all_codes() {
        assert_eq!(lane_warm_code_cap_from(None), usize::MAX);
        assert_eq!(lane_warm_code_cap_from(Some("")), usize::MAX);
        assert_eq!(lane_warm_code_cap_from(Some("not-a-number")), usize::MAX);
        assert_eq!(lane_warm_code_cap_from(Some(" 41 ")), 41);
        assert_eq!(lane_warm_code_cap_from(Some("7")), 7);
        assert_eq!(lane_warm_code_cap_from(Some("0")), 0);
    }

    /// The real `/resolve-files` row shape (measured against the origin): an id
    /// and nothing else. Caching it as a resolve is what made `/eclipse/stream`
    /// answer "Track not found" for a code that resolves fine.
    #[test]
    fn a_batch_row_is_never_cached_as_a_resolve() {
        let batch = serde_json::json!({
            "ok": 1, "short_code": "batch1", "file_id_mt": "AQADbatch", "bot_id": 8469916399i64
        });
        save_resolve_cache("batch1", "test-bot", &batch);
        assert!(resolve_shortcode_cached("batch1", "test-bot").is_none());

        let full = serde_json::json!({
            "ok": 1, "file_id_mt": "AQADbatch", "file_size": 18552780,
            "title": "02.Billie.Eilish.LUNCH.flac", "mime": "audio/x-flac"
        });
        save_resolve_cache("batch1", "test-bot", &full);
        let hit = resolve_shortcode_cached("batch1", "test-bot").expect("a full row is usable");
        assert_eq!(hit["title"], "02.Billie.Eilish.LUNCH.flac");
    }

    #[tokio::test]
    async fn a_full_batch_row_is_reused_without_an_origin_call() {
        let code = "batch-local-reuse-test";
        let bot = "batch-local-reuse-bot";
        let row = serde_json::json!({
            "ok": 1,
            "file_id_mt": "AQADbatch",
            "file_size": 123456,
            "title": "Batch.Local.Reuse.mkv",
            "mime": "video/x-matroska",
            "bot_id": bot,
            "message_id": 42,
            "src_message_id": 42,
            "src_peer_id": 987654321i64
        });
        save_resolve_cache(code, bot, &row);

        // A one-second timeout proves this is answered locally: if the cache
        // prefilter missed, this would have to reach the origin.
        let got = resolve_shortcodes_batch_ext(&[code.to_string()], bot, 1, false).await;
        let hit = got.get(code).expect("cached code is part of the batch answer");
        assert_eq!(hit["file_id_mt"], "AQADbatch");
        assert_eq!(hit["src_message_id"], 42);
        assert_eq!(hit["src_peer_id"], 987654321i64);
    }

    /// The body bot-app answers for a file nobody holds (2026-12-30).
    #[test]
    fn a_gone_file_is_about_the_file_and_never_the_bot() {
        let gone = serde_json::json!({
            "ok": 0, "short_code": "RmZiuQ", "bot_id": 8897924874i64, "retry_after": 0,
            "message": "File not found for this request - no bot holds a copy of it any more. \
                        Uploading it again restores playback.",
            "stage": "file_gone", "why": "no_copy"
        });
        assert!(file_gone_verdict(&gone));
        // Neither status may retire the bot: 410 is what the older origin sent.
        assert!(!dead_verdict(&gone, 404));
        assert!(!dead_verdict(&gone, 410));

        for other in [
            serde_json::json!({"ok": 0, "stage": "dest_dead", "bot_id": 1, "action": "reenroll"}),
            serde_json::json!({"ok": 0, "bot_dead": true, "message": "File not found for this request"}),
            serde_json::json!({"ok": 0, "message": "File ID not found for this request, try to Reset and enter new bot token."}),
            serde_json::json!({"ok": 0, "message": "Server busy resolving file, please retry shortly."}),
            serde_json::json!({"ok": 1, "file_id_mt": "AQADx"}),
            Value::Null,
        ] {
            assert!(!file_gone_verdict(&other), "{other}");
        }
    }

    #[test]
    fn a_gone_file_is_remembered_per_bot() {
        remember_file_gone("GoneT1", "111");
        assert!(file_gone_for("GoneT1", "111"));
        assert!(!file_gone_for("GoneT1", "222"));
        assert!(!file_gone_for("GoneT2", "111"));
    }

    /// The origin's verdict on a DEAD BOT must be recognised without guessing
    /// from prose.
    ///
    /// 2026-11-20: a deleted bot resolved to `404 {"message":"File ID not found
    /// for this request, try to Reset and enter new bot token."}` while the
    /// origin's own log said `relay destination bot no longer exists`. Nothing
    /// retired the row, `/api/download` answered `503 ORIGIN_BUSY + Retry-After:
    /// 5`, and the player retried a permanent fault. The flag (and the 410 the
    /// patched origin now sends with it) is what ends that loop.
    #[test]
    fn a_dead_bot_is_recognised_by_the_flag_not_by_prose() {
        assert!(dead_bot_result(&serde_json::json!({"ok": 0, "bot_dead": true})));
        assert!(dead_bot_result(&serde_json::json!({"ok": 0, "bot_dead": 1})));
        assert!(dead_verdict(&serde_json::json!({"ok": 0}), 410));
        // A missing FILE is not a dead bot: retiring on a plain 404 would empty a
        // healthy pool the first time someone asked for a deleted title.
        assert!(!dead_verdict(
            &serde_json::json!({
                "ok": 0,
                "message": "File ID not found for this request, try to Reset and enter new bot token.",
            }),
            404
        ));
        assert!(!dead_verdict(&serde_json::json!({"ok": 1, "file_id_mt": "AQADx"}), 200));
        assert!(!dead_verdict(&Value::Null, 0));
    }

    /// The live `410 dest_dead` envelope (2026-12-03, an api_id lane) carries NO
    /// `bot_dead` flag: `stage`/`action` are the verdict, and the bot id is a JSON
    /// NUMBER. Missing either half is what leaves a lane bound to a deactivated bot.
    #[test]
    fn the_structured_dest_dead_envelope_is_a_verdict_without_a_bot_dead_flag() {
        let single = serde_json::json!({
            "ok": 0, "short_code": "IQ6M6P", "bot_id": 8897924874i64, "retry_after": 0,
            "message": "destination bot is deactivated - reset and enrol a new bot",
            "stage": "dest_dead", "tried": 0, "b2b_flood": false, "hard": true,
            "action": "reenroll"
        });
        assert!(!dead_bot_result(&single), "the new envelope has no bot_dead flag");
        assert!(dest_dead_verdict(&single));
        assert!(dead_verdict(&single, 410));
        // The batch endpoint answers the same envelope with `short_codes`.
        let mut batch = single.clone();
        batch["short_codes"] = serde_json::json!(["IQ6M6P", "oR4H2k"]);
        assert!(dest_dead_verdict(&batch));
        // The heal must name the bot the origin deactivated, not the caller's.
        assert_eq!(verdict_bot_id(&single), "8897924874");
        assert_eq!(verdict_bot_id(&serde_json::json!({"bot_id": " 42 "})), "42");
        assert_eq!(verdict_bot_id(&serde_json::json!({"bot_id": null})), "");
        assert_eq!(verdict_bot_id(&serde_json::json!({})), "");

        // A stage about the FILE, or a `reenroll` that names no bot, must not
        // retire a healthy lane bot.
        assert!(!dest_dead_verdict(&serde_json::json!({"ok": 0, "stage": "file_dead"})));
        assert!(!dest_dead_verdict(&serde_json::json!({"ok": 0, "action": "reenroll"})));
        assert!(!dest_dead_verdict(&serde_json::json!({"ok": 1, "file_id_mt": "AQADx"})));
        assert!(!dest_dead_verdict(&Value::Null));
    }

    /// Entries already on disk from an older build must read as a MISS, not as a
    /// metadata-less hit, or the 2 h redb copy keeps breaking playback after the
    /// upgrade.
    #[test]
    fn a_stored_entry_without_a_size_reads_as_a_miss() {
        let key = cache_key("poison1", "test-bot");
        cache::put(
            "resolve",
            &key,
            &serde_json::json!({"ok": 1, "file_id_mt": "AQADpoison"}),
            60,
            0,
        );
        assert!(cache::get("resolve", &key).is_some(), "the raw entry is there");
        assert!(resolve_shortcode_cached("poison1", "test-bot").is_none());
    }

    /// A stale-refresh answer carries the fresh id, a real `file_size` and a
    /// `file_name`, but no catalog `title` (music rows have none). Requiring
    /// `title` alone dropped the id the origin had just minted, so the next Play
    /// re-resolved a code that was already answered.
    #[test]
    fn a_refresh_row_with_a_file_name_is_usable_without_a_title() {
        let refreshed = serde_json::json!({
            "ok": 1, "file_id_mt": "AQADrefreshed", "refreshed": 1,
            "file_size": 4372611, "file_name": "03.SZA.Kill.Bill.flac",
            "mime": "audio/x-flac"
        });
        save_resolve_cache("refresh1", "test-bot", &refreshed);
        let hit = resolve_shortcode_cached("refresh1", "test-bot")
            .expect("an id with a size and a file name is a usable resolve");
        assert_eq!(hit["file_name"], "03.SZA.Kill.Bill.flac");
    }

    /// The gate is `a size AND a name`. An id with neither is still a MISS, or
    /// `/eclipse/stream` answers "Track not found" in 4.6 ms again
    /// (see `a_batch_row_is_never_cached_as_a_resolve`).
    #[test]
    fn an_id_without_a_size_or_a_name_is_still_refused() {
        let id_only = serde_json::json!({
            "ok": 1, "file_id_mt": "AQADnoname", "file_size": 1234, "title": ""
        });
        save_resolve_cache("noname1", "test-bot", &id_only);
        assert!(resolve_shortcode_cached("noname1", "test-bot").is_none());
    }

    /// CHANGE 2's order: the origin's `fresh=1` mint runs BEFORE the caller's own
    /// id, because the caller's id is the one Telegram keeps answering
    /// `MEDIA_EMPTY` for. The order IS the change, so it is pinned with no network.
    #[test]
    fn a_refused_reference_tries_the_fresh_mint_before_the_callers_id() {
        // Nothing local: the origin's plain resolve comes first, because for a WARM code
        // it is answered from the id the destination's webhook already published (~50 ms)
        // and a genuinely cold code gets its inline mint from the SAME call. Only a code
        // whose stored row is the refused reference pays for `fresh=1`. Measured
        // 2026-11-29: Jius3X 15.7 s and 0B0bs3 18.5 s-then-busy with the ids already in
        // Redis. There is exactly ONE plain rung: `cache_only=1` was removed from the
        // resolver, so a lookup-only twin in front of it would be this same request with
        // a shorter ceiling.
        assert_eq!(
            refresh_rungs("rungA", "botA", None, true),
            vec![Refresh::OriginPlain, Refresh::OriginFresh]
        );
        assert_eq!(
            refresh_rungs("rungA", "botA", None, true)
                .iter()
                .filter(|r| matches!(r, Refresh::OriginPlain))
                .count(),
            1,
            "the cache rung and the cold rung are the same request - one plain rung only"
        );
        assert!(
            refresh_rungs("rungA", "botA", None, false).is_empty(),
            "an origin that is down leaves nothing local to try"
        );
        // The caller's id alone: the READ first (it can renew the reference without
        // sending anything), then plain, then fresh, then that id as the fallback.
        assert_eq!(
            refresh_rungs("rungA", "botA", Some("caller-held"), true),
            vec![
                Refresh::Read("caller-held".into()),
                Refresh::OriginPlain,
                Refresh::OriginFresh,
                Refresh::Local("caller-held".into(), "caller_id")
            ]
        );
        // A blank held id is nothing to re-send.
        assert_eq!(
            refresh_rungs("rungA", "botA", Some("   "), true),
            vec![Refresh::OriginPlain, Refresh::OriginFresh]
        );
    }

    /// An id THIS process minted goes before the caller's, and it is never re-sent a
    /// second time as the caller's id: one refused send is Telegram's verdict on that
    /// id. The READ still leads both, because it is the only rung that sends nothing.
    #[test]
    fn a_live_mint_never_forgets_that_it_was_already_sent() {
        crate::mint::seed_minted("rungB", "botB", "minted-live");
        assert_eq!(
            refresh_rungs("rungB", "botB", Some("minted-live"), true),
            vec![
                Refresh::Read("minted-live".into()),
                Refresh::Local("minted-live".into(), "minted_id"),
                Refresh::OriginPlain,
                Refresh::OriginFresh
            ],
            "the same id must not be sent twice"
        );
        assert_eq!(
            refresh_rungs("rungB", "botB", Some("caller-held"), true),
            vec![
                Refresh::Read("caller-held".into()),
                Refresh::Local("minted-live".into(), "minted_id"),
                Refresh::OriginPlain,
                Refresh::OriginFresh,
                Refresh::Local("caller-held".into(), "caller_id")
            ]
        );
        assert_eq!(
            refresh_rungs("rungB", "botB", Some("caller-held"), false),
            vec![
                Refresh::Read("caller-held".into()),
                Refresh::Local("minted-live".into(), "minted_id"),
                Refresh::Local("caller-held".into(), "caller_id")
            ],
            "the read and both local rungs still run with the origin down - a play can recover"
        );
    }

    /// The READ leads, and it exists only when there is an id to rebuild from: with no
    /// id at all there is no document to read, and the ladder must not invent one.
    #[test]
    fn a_refused_reference_is_re_read_before_anything_is_sent() {
        assert_eq!(
            refresh_rungs("rungC", "botC", Some("refused-id"), true).first(),
            Some(&Refresh::Read("refused-id".into()))
        );
        assert!(
            !refresh_rungs("rungC", "botC", None, true)
                .iter()
                .any(|r| matches!(r, Refresh::Read(_))),
            "no id in hand - nothing to read"
        );
    }

    /// The `fresh=1` answer is usable only when it is a NEW id. The origin serving
    /// its own step-3 row is the reference Telegram just refused, and accepting it
    /// would skip the local rungs that might still work.
    #[test]
    fn a_fresh_mint_is_accepted_only_when_it_is_a_new_id() {
        let body = serde_json::json!({"ok": 1, "file_id_mt": "fresh-mt"});
        assert_eq!(fresh_id(&body, Some("stale")).as_deref(), Ok("fresh-mt"));
        assert_eq!(
            fresh_id(&body, Some("fresh-mt")),
            Err("same_id"),
            "the origin served its row - that is the dead reference"
        );
        assert_eq!(fresh_id(&body, Some("   ")).as_deref(), Ok("fresh-mt"));
        assert_eq!(fresh_id(&body, None).as_deref(), Ok("fresh-mt"));
        assert_eq!(fresh_id(&serde_json::json!({"ok": 0}), None), Err("no_id"));
        // Step 4 answers `file_id_tmp` with `file_id_mt: null`, so tmp must be read.
        let tmp = serde_json::json!({"ok": 1, "file_id_mt": null, "file_id_tmp": "fresh-tmp"});
        assert_eq!(fresh_id(&tmp, None).as_deref(), Ok("fresh-tmp"));
    }

    /// THE guard the plain rung exists for: a caller's own refused id must never be
    /// accepted back as a refresh, or the ladder hands the dead reference straight back
    /// to the byte path and skips every rung that could have produced a live one.
    #[test]
    fn a_held_id_is_never_accepted_back_as_a_plain_refresh() {
        let row = serde_json::json!({"ok": 1, "file_id_mt": "held-dead", "file_id": "held-dead"});
        assert_eq!(plain_id(&row, Some("held-dead")), None, "same id is not a refresh");
        assert_eq!(plain_id(&row, Some("  held-dead  ")), None, "trimmed, still the same id");
        assert_eq!(plain_id(&row, None).as_deref(), Some("held-dead"));
        // A different id IS the refresh, and so is no held id at all.
        assert_eq!(plain_id(&row, Some("other")).as_deref(), Some("held-dead"));
        assert_eq!(plain_id(&row, Some("   ")).as_deref(), Some("held-dead"));
        // No id at all: nothing to refresh with.
        assert_eq!(plain_id(&serde_json::json!({"ok": 0}), Some("held")), None);
        // The "usable answer" rule is carried over from the rung this replaced,
        // unchanged: a tmp-only row without a `file_id` is not enough to refresh from.
        let tmp = serde_json::json!({"ok": 1, "file_id_mt": null, "file_id_tmp": "tmp-only"});
        assert_eq!(plain_id(&tmp, None), None);
    }

    /// `fresh=1` can answer with a MESSAGE instead of an id. That answer is neither a
    /// miss nor an id: `fresh_id` must keep rejecting it (there is nothing to send),
    /// and the rung routes it to `mint::renew_from_message` instead.
    #[test]
    fn a_use_message_id_answer_is_a_read_not_an_id() {
        let body = serde_json::json!({
            "ok": 1, "use_message_id": 1, "src_message_id": 2515, "src_peer_id": 8903291273i64
        });
        assert!(reads_message(&body));
        assert_eq!(fresh_id(&body, Some("held")), Err("no_id"));
        assert!(!reads_message(&serde_json::json!({"ok": 1, "file_id_mt": "x"})));
        assert!(!reads_message(&serde_json::json!({"ok": 1, "use_message_id": 1, "src_message_id": 0})));
    }

    /// A tmp-only mint has to be normalised, or the byte path (`download::id_of`,
    /// which reads `file_id_mt` then `file_id`) sees "no id" and re-resolves a code
    /// the origin just answered.
    #[test]
    fn a_fresh_mint_body_names_the_new_reference_in_both_id_fields() {
        let body = serde_json::json!({
            "ok": 1, "file_id_mt": null, "file_id_tmp": "fresh-tmp", "file_id": "stale"
        });
        let out = fresh_body(body, Some("stale")).expect("a tmp-only mint is usable");
        assert_eq!(out.get("file_id_mt").and_then(|v| v.as_str()), Some("fresh-tmp"));
        assert_eq!(out.get("file_id").and_then(|v| v.as_str()), Some("fresh-tmp"));
        // `file_id_mt` stays the preferred key, in the order the engine reads.
        let both = serde_json::json!({"file_id_mt": "MT", "file_id_tmp": "TMP"});
        assert_eq!(
            fresh_body(both, None).unwrap().get("file_id_mt").and_then(|v| v.as_str()),
            Some("MT")
        );
    }

    /// The origin NEVER relays inside `/resolve-files` Ã¢â‚¬â€ it parks the code in its
    /// own paced queue and says so. Both of those wordings must read as "queued",
    /// because the alternative is a `/resolve-file` relay that fights the drain for
    /// the same per-code lock and answers 503 to the user's own Play.
    #[test]
    fn a_queued_batch_row_is_pending_and_never_a_miss() {
        for message in [
            "Enqueued for background warmup",
            "Deferred (warmup paced)",
        ] {
            let row = serde_json::json!({"ok": 0, "short_code": "q1", "message": message});
            assert!(is_pending_row(&row), "{message} must read as queued");
            assert!(!is_absent_row(&row), "{message} must never read as absent");
        }
    }

    /// Only a proven absence may suppress a retry.
    #[test]
    fn only_a_not_found_row_counts_as_absent() {
        let absent = serde_json::json!({"ok": 0, "short_code": "n1", "message": "File not found"});
        assert!(is_absent_row(&absent));
        assert!(!is_pending_row(&absent));

        let resolved = serde_json::json!({
            "ok": 1, "short_code": "n2", "file_id_mt": "AQADx", "bot_id": 1
        });
        assert!(!is_absent_row(&resolved));
        assert!(!is_pending_row(&resolved));
    }

    /// The origin silently drops everything past 50 codes
    /// (`array_slice($short_codes, 0, 50)`, main.php:5553), so a chunk must never
    /// exceed that Ã¢â‚¬â€ a bigger one would look answered while half the list vanished.
    #[test]
    fn a_batch_chunk_never_exceeds_the_origin_cap() {
        assert_eq!(BATCH_CHUNK, 50);
        let codes: Vec<String> = (0..285).map(|i| format!("c{i}")).collect();
        let chunks = chunk_codes(codes.clone());
        assert_eq!(chunks.len(), 6, "285 codes need 6 requests at 50 each");
        assert!(chunks.iter().all(|c| c.len() <= BATCH_CHUNK));
        let total: usize = chunks.iter().map(|c| c.len()).sum();
        assert_eq!(total, codes.len(), "no code may be dropped");
    }

    /// Order must not change the memo key, or two callers walking the same list
    /// differently each pay for their own origin request.
    #[test]
    fn the_batch_memo_key_ignores_order_and_duplicates() {
        let a = batch_memo_key(
            &["b".to_string(), "a".to_string(), "c".to_string()],
            "bot1",
        );
        let b = batch_memo_key(
            &["c".to_string(), "a".to_string(), "b".to_string(), "a".to_string()],
            "bot1",
        );
        assert_eq!(a, b);
        // A different bot is a different answer: file ids are bot-specific.
        assert_ne!(a, batch_memo_key(&["a".to_string(), "b".to_string(), "c".to_string()], "bot2"));
    }
}
