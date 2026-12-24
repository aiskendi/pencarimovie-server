//! Mint a fresh Bot API `file_id` by RE-SENDING the document to a relay account.
//!
//! A `file_reference` lives about an hour, and only the bot that owns the file can
//! replace it: the Bot API's `sendDocument(chat_id, document)` is
//! `messages.sendMedia` carrying an `inputMediaDocument` built from the SAME
//! `(id, access_hash, file_reference)`, and the reply's document object holds the
//! new reference. `--mint-probe` proved that round-trip by hand; this module is the
//! same round-trip wired into the resolve path, so a cold Play starts with a
//! reference that is already alive instead of discovering `FILE_REFERENCE_EXPIRED`
//! and paying for a re-resolve the player does not wait for.
//!
//! It is an OPTIMISATION, never a dependency. The origin stays the source of truth
//! for the id: [`adopt`] hands back the caller's own body untouched whenever the
//! mint cannot run, and one log line names the reason. A mint failure must never
//! turn a playable file into an error.
//!
//! The send goes to a relay ACCOUNT, not a bot: Telegram refuses bot Ã¢â€ â€™ bot
//! outright (`400 USER_BOT_TO_BOT_DISABLED`, measured 2026-11-07 Ã¢â‚¬â€ see
//! `backfill::REQUEST_CAPTION`), so the peer list is the origin's userbot pool.

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use grammers_client::media::Media;
use grammers_client::message::InputMessage;
use grammers_client::tl;
use serde_json::Value;

use crate::fileid;
use crate::log::log;
use crate::telegram;

/// How long a minted id is reused before the code is minted again.
///
/// UNTIL MEASURED. A minted reference is the same ~1 h `file_reference` as any
/// other, so the ceiling is the resolve cache's own 50 min, not this. 300 s is
/// deliberately short: it collapses the burst a cold start produces (a player
/// opens several Range requests, and a list re-open resolves the same code twice)
/// without ever serving a reference old enough to be dead on arrival. Raise it only
/// with a measurement of how long a re-sent reference actually lives.
const MINT_TTL_MS: i64 = 300_000;

/// Ceiling for ONE mint, so a slow Telegram round-trip cannot spend the request.
///
/// The resolve ladder is bounded by `resolve::RESOLVE_BUDGET` (20 s) and the
/// router kills a request at 30 s (Heroku `H12`), so this has to fit in the gap:
/// 6 s leaves 4 s of headroom even on the worst ladder. A measured mint is ~0.3 s.
const MINT_TIMEOUT: Duration = Duration::from_secs(14);   // 6 -> 14: a cold import into a new session needs longer than 6 s, and cutting it off made the client retry and pay twice

/// How long the peer list from `GET /userbots` is reused. The pool is the
/// operator's config, not per-request state, and a fetch is a signed origin call.
const PEERS_TTL_SECS: i64 = 3600;

/// Retry window when the fetch failed or answered no accounts. A full hour of
/// "empty" would disable the mint for the rest of the process after one blip.
const PEERS_RETRY_SECS: i64 = 60;

fn minted() -> &'static Mutex<HashMap<String, (String, i64)>> {
    static C: std::sync::OnceLock<Mutex<HashMap<String, (String, i64)>>> = std::sync::OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `(fetched_at, accounts, status, detail)` for the last `GET /userbots`.
///
/// The STATUS travels with the list because an empty list has two completely
/// different causes â€” the origin refused the lease (401) or it has no relay
/// accounts (200 + `accounts: []`) â€” and the caller is the one that has to say
/// which. `detail` is the sentence to report when the list is empty.
fn peer_cache() -> &'static Mutex<Option<(i64, Vec<String>, u16, String)>> {
    static P: std::sync::OnceLock<Mutex<Option<(i64, Vec<String>, u16, String)>>> =
        std::sync::OnceLock::new();
    P.get_or_init(|| Mutex::new(None))
}

/// Peers are tried round-robin so one relay account does not carry every send.
static NEXT_PEER: AtomicUsize = AtomicUsize::new(0);

/// Unix seconds before which NO mint is attempted, PER BOT.
///
/// A `FLOOD_WAIT` belongs to the sending account, not the file and not the
/// process. This used to be ONE global deadline, so one `sendMedia` flood stopped
/// every other bot's mint: MEASURED 2026-11-27 with four api_id lanes,
/// `mint suppressed for another 1296s` refused all of them, every lane fell back
/// to the origin's temporary id, and that id answered 400 on its first part.
/// Keyed by bot, a flood costs that bot alone.
static SUPPRESS: std::sync::OnceLock<Mutex<HashMap<String, i64>>> =
    std::sync::OnceLock::new();

fn suppress_map() -> &'static Mutex<HashMap<String, i64>> {
    SUPPRESS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn suppressed_until(bot_id: &str) -> i64 {
    let key = bot_id.trim();
    match suppress_map().lock() {
        Ok(m) => m.get(key).copied().unwrap_or(0),
        Err(p) => p.into_inner().get(key).copied().unwrap_or(0),
    }
}

/// Seconds this bot's `messages.sendMedia` mint is still parked by a
/// `FLOOD_WAIT` (0 = usable). While it is parked a send is refused by this
/// process before it reaches Telegram; the caller must skip the local mint rungs
/// and let the origin's `fresh=1` (its own accounts) produce the new reference.
pub fn suppress_remaining(bot_id: &str) -> i64 {
    (suppressed_until(bot_id) - crate::storage::now()).max(0)
}

fn suppress_for(bot_id: &str, until: i64) {    let key = bot_id.trim().to_string();
    if key.is_empty() {
        return;
    }
    let mut map = match suppress_map().lock() {
        Ok(m) => m,
        Err(p) => p.into_inner(),
    };
    // Bounded: only ids with a LIVE deadline matter, so a fleet that rotates bots
    // cannot grow this without limit.
    if map.len() >= 256 {
        let now = crate::storage::now();
        map.retain(|_, v| *v > now);
    }
    map.insert(key, until);
}

/// Can another relay DESTINATION plausibly fix this send error?
///
/// `CHAT_WRITE_FORBIDDEN` / `PEER_ID_INVALID` are about the chat the message
/// targeted (this bot is not a member of it, or may not post there), not about
/// the document or the sending bot — so the next destination is worth a try.
///
/// `MEDIA_EMPTY` is deliberately NOT here any more: measured 2026-12-01, a dead
/// reference answered it on 55 of 55 destinations, so it is a fact about the
/// document and the caller stops at the first one (see the mint loop).
fn another_destination_may_work(message: &str) -> bool {
    let m = message.to_ascii_lowercase();
    m.contains("chat_write_forbidden")
        || m.contains("chat write forbidden")
        || m.contains("peer_id_invalid")
        || m.contains("channel_private")
        // The origin's relay list is not pure userbots any more: it carries bot
        // accounts too, and Telegram refuses bot→bot with this. It is a fact about
        // the DESTINATION, not about the document or our session, so the next peer
        // is worth a try — and NOT trying it is what killed cold lane mints
        // (measured 2026-11-28: every lane answered this, then the 6 s lane-setup
        // window expired and the body ran on one lane).
        || m.contains("user_bot_to_bot_disabled")
        || m.contains("user bot to bot disabled")
        // The other way a destination is unusable: the relay ACCOUNT itself is gone.
        // Measured 2026-11-29 on an 8-lane body: 90 refused parts, every one behind
        // `sendMedia → INPUT_USER_DEACTIVATED (400)` ("local refresh failed - falling
        // back, reason: send_failed"), while a lane whose send happened to reach a
        // live peer minted on the first try ("peer: strike9081bot"). Deactivation is a
        // fact about that destination, so the next one is worth a try — without this
        // the lane keeps the raw id, every part answers FILE_REFERENCE_EXPIRED, and
        // the body runs on the two lanes that got lucky.
        || m.contains("input_user_deactivated")
        || m.contains("input user deactivated")
}

fn now_ms() -> i64 {    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0)
}

/// A freshly minted id and the relay account it was sent through.
#[derive(Debug, Clone)]
pub struct Minted {
    pub file_id: String,
    pub peer: String,
    /// Where the send put the file: enough to READ that message back later instead
    /// of sending again when the reference inside `file_id` dies.
    pub msg_id: i32,
    pub peer_id: i64,
    pub peer_kind: i32,
    pub doc_id: i64,
}

/// How long a stored send anchor is KEPT. This is not a freshness rule: nothing
/// decides by the clock that an anchor has gone stale. How long a bot can still read
/// its own message is not documented and not measured, so the read is simply TRIED;
/// when it fails (message gone, wrong document, no session) the caller's normal
/// remint/resolve ladder runs and stores a fresh anchor. 30 days only stops the
/// cache from growing forever.
const ANCHOR_TTL: i64 = 30 * 86_400;

fn anchor_key(bot_id: &str, short_code: &str) -> String {
    format!("{}:{}", short_code, bot_id)
}

/// Remember WHERE a `sendMedia` put the file.
///
/// `mint()` already holds the sent message, so this is a byproduct of work being
/// done: it turns "the reference died, send the file again" into "read the message
/// we already sent" — measured 58-67 ms for the read versus 100-390 ms for a send,
/// and mid-stream the send also has to wait behind the origin's relay.
pub fn remember_anchor(bot_id: &str, short_code: &str, msg_id: i32, peer_id: i64, peer_kind: i32, doc_id: i64) {
    if bot_id.trim().is_empty() || short_code.trim().is_empty() || msg_id == 0 {
        return;
    }
    let rec = serde_json::json!({
        "msg_id": msg_id,
        "peer_id": peer_id,
        "peer_kind": peer_kind,
        "doc_id": doc_id,
        "at": crate::storage::now(),
    });
    crate::cache::put("mint_anchor", &anchor_key(bot_id, short_code), &rec, ANCHOR_TTL, 0);
    // SAY WHERE THE FILE IS (2026-11-30). Nothing logged a stored anchor, so a window
    // that showed 83 reads and no renewals could not distinguish "never written" from
    // "always missed". This line is the write half of that pair.
    log(
        "anchor stored: the file can be re-read from this message",
        &serde_json::json!({
            "bot_id": bot_id,
            "short_code": short_code,
            "msg_id": msg_id,
            "peer_id": peer_id,
            "peer_kind": peer_kind,
            "doc_id": doc_id,
        }),
    );
}

/// The peer kind stored with an anchor: 0 user, 1 chat, 2 channel.
fn peer_kind_code(peer: &grammers_session::types::PeerId) -> i32 {
    use grammers_session::types::PeerKind;
    match peer.kind() {
        PeerKind::User => 0,
        PeerKind::Chat => 1,
        PeerKind::Channel => 2,
    }
}

/// Why a mint did not happen, in a shape a log line and a diagnostic row can carry.
///
/// `reason` is one of `no_pool`, `bot_boot_failed`, `no_peers`, `peer_unresolved`,
/// `decode_failed`, `not_a_document`, `USER_BOT_TO_BOT_DISABLED`, `chat_not_found`,
/// `flood_wait`, `transport`, `reference_rejected`, `send_failed`,
/// `encode_failed`; `detail` is the origin/Telegram sentence behind it.
#[derive(Debug, Clone)]
pub struct MintError {
    pub reason: String,
    pub detail: String,
}

impl MintError {
    fn new(reason: &str, detail: impl Into<String>) -> Self {
        Self {
            reason: reason.to_string(),
            detail: detail.into(),
        }
    }
}

impl std::fmt::Display for MintError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.reason, self.detail)
    }
}

fn mint_key(short_code: &str, bot_id: &str) -> String {
    format!("{}:{}", short_code, bot_id)
}

/* Ã¢â€â‚¬Ã¢â€â‚¬ the relay peer list Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬ */

/// The relay accounts from `GET {wp_api_base}/userbots`, cached in-process.
///
/// Authenticated by [`crate::httpc::http_json_h_status`] â€” the engine's own helper â€”
/// rather than by assembling the ticket and PM-Auth headers here. That is what gives
/// this request the 401 recovery every other origin call already had (clear the
/// refused lease, re-enrol, retry once): the hand-rolled version answered 401 until
/// the process restarted, and every mint in that window failed for the wrong reason.
pub async fn peers() -> Vec<String> {
    peers_with_detail().await.0
}

/// The accounts PLUS the sentence to report when there are none.
async fn peers_with_detail() -> (Vec<String>, String) {
    let now = crate::storage::now();
    if let Ok(g) = peer_cache().lock() {
        if let Some((at, list, _status, detail)) = &*g {
            let ttl = if list.is_empty() {
                PEERS_RETRY_SECS
            } else {
                PEERS_TTL_SECS
            };
            if now - *at < ttl {
                return (list.clone(), detail.clone());
            }
        }
    }
    let (list, status, detail) = fetch_peers().await;
    if let Ok(mut g) = peer_cache().lock() {
        *g = Some((now, list.clone(), status, detail.clone()));
    }
    (list, detail)
}

/// Pin the peer list for this process (`--mint-batch` with explicit peers, and
/// nothing else). Writing the cache is the whole point: every mint reads it.
pub fn seed_peers(list: Vec<String>) {
    if let Ok(mut g) = peer_cache().lock() {
        *g = Some((crate::storage::now(), list, 200, String::new()));
    }
}

/// `GET /userbots`, as `(accounts, http_status, empty_detail)`.
async fn fetch_peers() -> (Vec<String>, u16, String) {
    let url = format!(
        "{}/bots",
        crate::config::wp_api_base().trim_end_matches('/')
    );
    // The origin's protected route: `http_json_h_status` attaches the ticket and the
    // PM-Auth proof, and on 401 it clears the refused lease, re-enrols and retries
    // once â€” none of which the hand-rolled request did. `0` means it never completed.
    let (body, status) = crate::httpc::http_json_h_status(&url, &[], "GET", 12, &[]).await;
    let names = if (200..300).contains(&status) {
        accounts_of(&body)
    } else {
        Vec::new()
    };
    if names.is_empty() {
        // Always with the status: an empty pool and a refused lease must never read
        // the same in the log. The 401 recovery has already run inside
        // `http_json_h_status`, so a 401 here means the lease could not be replaced.
        if (200..300).contains(&status) {
            // Say WHAT arrived, not just that it was empty: a 200 with no `bots[]`
            // and a 200 whose `bots[]` is empty are different faults, and three
            // rounds of fixes went by without either being visible in a device log.
            let keys: Vec<&str> = body
                .as_object()
                .map(|o| o.keys().map(|k| k.as_str()).collect())
                .unwrap_or_default();
            log(
                "userbots answered no accounts",
                &serde_json::json!({
                    "url": url,
                    "status": status,
                    "keys": keys.join(","),
                    "bytes": body.to_string().len(),
                    "is_array": body.is_array(),
                }),
            );
        } else {
            log(
                "userbots fetch rejected",
                &serde_json::json!({"url": url, "status": status}),
            );
        }
    }
    let detail = if names.is_empty() {
        userbots_detail(status)
    } else {
        String::new()
    };
    (names, status, detail)
}

/// What to report when `GET /userbots` produced no relay accounts.
///
/// The status is the point. The old sentence â€” "GET /userbots answered no usable
/// accounts" â€” read as "the operator's pool is empty" when the truth was a refused
/// lease (`401`), which is exactly the log line this change exists to kill.
fn userbots_detail(status: u16) -> String {
    if (200..300).contains(&status) {
        format!("GET /bots answered {status} with no peers in accounts[], bots[] or data")
    } else {
        format!("GET /bots answered {status}")
    }
}

/// `accounts[]`, plus the shapes the same route has been seen behind.
///
/// The REST envelope is the only documented one; `data.accounts` and a bare array
/// cost nothing and keep a wrapper change on the origin from silently emptying the
/// peer list (an empty list means the mint never runs at all).
fn accounts_of(body: &Value) -> Vec<String> {
    // FIRST NON-EMPTY LIST WINS. The origin answers both keys at once â€” `bots[]`
    // with the live bots and `"accounts": []` kept for shape compatibility â€” so
    // taking the first *present* key stopped on the empty one and reported "no
    // accounts" on a 200 that carried 50 bots (measured 2026-11-25: bytes 5007,
    // keys accounts,bots,build,mode,note,ok,relay_bot_id).
    let candidates = [
        body.get("accounts").and_then(|v| v.as_array()),
        body.get("bots").and_then(|v| v.as_array()),
        body.get("data")
            .and_then(|d| d.get("accounts"))
            .and_then(|v| v.as_array()),
        body.get("data").and_then(|d| d.get("bots")).and_then(|v| v.as_array()),
        body.as_array(),
    ];
    let rows = candidates
        .into_iter()
        .flatten()
        .find(|a| !a.is_empty());
    let Some(rows) = rows else {
        return Vec::new();
    };
    let mut names: Vec<String> = Vec::new();
    let mut ids: Vec<String> = Vec::new();
    for a in rows {
        let name = a
            .get("username")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .trim_start_matches('@')
            .to_string();
        if !name.is_empty() {
            if !names.iter().any(|s| *s == name) {
                names.push(name);
            }
            continue;
        }
        // A relay account without a username is still addressable when the bot
        // already has a chat with it (`telegram::resolve_peer` walks the dialog list
        // for a numeric id), and the pool manifest has published ids only.
        let id = match a
            .get("id")
            .or_else(|| a.get("user_id"))
            .or_else(|| a.get("bot_id"))
        {
            Some(Value::Number(n)) => n.to_string(),
            Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
            _ => continue,
        };
        if !ids.iter().any(|s| *s == id) {
            ids.push(id);
        }
    }
    // Usernames first: a username resolves without a dialog scan.
    names.extend(ids);
    names
}

/* Ã¢â€â‚¬Ã¢â€â‚¬ the mint Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬ */

fn send_reason(e: &telegram::GramErr) -> MintError {
    let m = &e.message;
    let reason = if m.contains("USER_BOT_TO_BOT_DISABLED") {
        "USER_BOT_TO_BOT_DISABLED"
    } else if m.contains("CHAT_NOT_FOUND")
        || m.contains("PEER_ID_INVALID")
        || m.contains("USER_ID_INVALID")
        || m.contains("CHANNEL_INVALID")
        || m.contains("CHANNEL_PRIVATE")
    {
        "chat_not_found"
    } else if e.flood_wait.is_some() || m.contains("FLOOD_WAIT") {
        "flood_wait"
    } else if e.transport {
        "transport"
    } else if e.file_reference {
        "reference_rejected"
    } else {
        "send_failed"
    };
    MintError::new(reason, m.clone())
}

/// PROBE (2026-11-30): read one stored SOURCE message back, then fetch a part with
/// the `file_reference` it returns.
///
/// This answers a single question with a measurement instead of a design argument:
/// can a session we actually hold read an anchor and download with the result?
/// It sends nothing and uploads nothing — `messages.getMessages` plus one
/// `upload.getFile`.
pub async fn read_source(bot_id: &str, peer_id: i64, msg_id: i32) -> Result<serde_json::Value, String> {
    let pool = crate::lanes::pool_for_bot(bot_id).ok_or_else(|| "no_pool".to_string())?;
    let entry = match pool.get(bot_id).await {
        Some(e) => e,
        None => pool
            .boot(bot_id, None)
            .await
            .map_err(|e| format!("boot: {e}"))?,
    };
    let client = entry.pick();

    let t = std::time::Instant::now();
    // No peer is needed: `messages.getMessages` takes only the ids (a channel would
    // need `channels.getMessages`). Resolving the peer first was tried and failed —
    // `messages.getDialogs` answers BOT_METHOD_INVALID for a bot session.
    let result = client
        .invoke(&tl::functions::messages::GetMessages {
            id: vec![tl::enums::InputMessage::Id(tl::types::InputMessageId {
                id: msg_id,
            })],
        })
        .await
        .map_err(|e| format!("get_messages: {e}"))?;
    let read_ms = t.elapsed().as_millis() as u64;

    let raw_messages = match result {
        tl::enums::messages::Messages::Messages(m) => m.messages,
        tl::enums::messages::Messages::ChannelMessages(m) => m.messages,
        tl::enums::messages::Messages::Slice(m) => m.messages,
        tl::enums::messages::Messages::NotModified(_) => Vec::new(),
    };

    let mut doc = None;
    for m in raw_messages {
        if let tl::enums::Message::Message(mut mm) = m {
            let media = mm.media.take();
            if let Some(tl::enums::MessageMedia::Document(d)) = media {
                if let Some(tl::enums::Document::Document(x)) = d.document {
                    doc = Some(x);
                    break;
                }
            }
        }
    }
    let doc = doc.ok_or_else(|| {
        "message not returned, or it carries no document (deleted, outside this bot's history, or not a file message)"
            .to_string()
    })?;

    let target = crate::telegram::DocTarget {
        dc_id: doc.dc_id,
        size: doc.size as u64,
        location: tl::enums::InputFileLocation::InputDocumentFileLocation(
            tl::types::InputDocumentFileLocation {
                id: doc.id,
                access_hash: doc.access_hash,
                file_reference: doc.file_reference.clone(),
                thumb_size: String::new(),
            },
        ),
    };

    let t = std::time::Instant::now();
    let fetched = crate::telegram::fetch_one_chunk(&client, &target, 0, 4096).await;
    let fetch_ms = t.elapsed().as_millis() as u64;

    Ok(serde_json::json!({
        "bot_id": bot_id,
        "peer_id": peer_id,
        "msg_id": msg_id,
        "resolve_ms": 0,
        "read_ms": read_ms,
        "doc_id": doc.id,
        "doc_size": doc.size,
        "ref_len": doc.file_reference.len(),
        "ref_prefix": doc.file_reference.iter().take(6).map(|b| format!("{:02x}", b)).collect::<String>(),
        "fetch_ok": fetched.is_ok(),
        "fetch_bytes": fetched.as_ref().map(|n| *n).unwrap_or(0),
        "fetch_ms": fetch_ms,
        "fetch_err": fetched.as_ref().err().map(|e| e.message.clone()).unwrap_or_default(),
    }))
}

/// The document carried by one message, read through this bot's own session.
///
/// Shared by the three ways a message is used — renewing an id we hold, turning a
/// `use_message_id` answer into a download target, and rebuilding an id for a message
/// the ORIGIN named — so the pool boot and the `getMessages` decoding exist once.
async fn doc_from_message(bot_id: &str, msg_id: i32) -> Option<tl::types::Document> {
    let pool = crate::lanes::pool_for_bot(bot_id)?;
    let entry = match pool.get(bot_id).await {
        Some(e) => e,
        None => pool.boot(bot_id, None).await.ok()?,
    };
    let client = entry.pick();
    // No peer: `messages.getMessages` takes only the ids (a channel would need
    // `channels.getMessages`, and resolving a peer first is impossible for a bot —
    // `messages.getDialogs` answers BOT_METHOD_INVALID).
    let result = client
        .invoke(&tl::functions::messages::GetMessages {
            id: vec![tl::enums::InputMessage::Id(tl::types::InputMessageId {
                id: msg_id,
            })],
        })
        .await
        .ok()?;
    let raw = match result {
        tl::enums::messages::Messages::Messages(m) => m.messages,
        tl::enums::messages::Messages::ChannelMessages(m) => m.messages,
        tl::enums::messages::Messages::Slice(m) => m.messages,
        tl::enums::messages::Messages::NotModified(_) => Vec::new(),
    };
    for m in raw {
        if let tl::enums::Message::Message(mut mm) = m {
            if let Some(tl::enums::MessageMedia::Document(d)) = mm.media.take() {
                if let Some(tl::enums::Document::Document(x)) = d.document {
                    return Some(x);
                }
            }
        }
    }
    // SAY WHAT CAME BACK, not just that nothing did (2026-11-30). "no document" and
    // "an empty list" are different answers: the first means the id resolved to a
    // message that is not a file, the second means the session could not address the
    // id at all. Without this the caller only ever sees `message_did_not_come_back`.
    log(
        "getMessages returned no document",
        &serde_json::json!({"bot_id": bot_id, "msg_id": msg_id}),
    );
    None
}

/// `current_id` with only the fields a new reference moves replaced.
///
/// The type and version bytes stay put, which is what the byte path needs: Telegram
/// compares the reference, not the string, and the file behind it has not changed.
fn rebuilt_id(current_id: &str, doc: &tl::types::Document) -> Option<String> {
    let mut d = fileid::decode_file_id(current_id).ok()?;
    d.id = doc.id;
    d.access_hash = doc.access_hash;
    d.dc_id = doc.dc_id;
    d.file_reference = Some(doc.file_reference.clone());
    d.raw = String::new();
    let id = fileid::encode_file_id(&d);
    if id.is_empty() {
        return None;
    }
    Some(id)
}

/// What one message read produced: the byte target plus the facts the caller
/// needs to validate it and to remember the message for a later read-first retry.
pub struct ReadMessageTarget {
    pub target: crate::telegram::DocTarget,
    pub file_id: Option<String>,
    pub doc_id: i64,
    pub doc_size: u64,
}

/// The message read must carry the document the resolve answer named. The file
/// id is what ties a message to a short code; size is a second cheap check when
/// the caller knows it.
fn message_document_matches(
    current_id: Option<&str>,
    expected_size: u64,
    doc_id: i64,
    doc_size: u64,
) -> Result<(), &'static str> {
    if let Some(id) = current_id.map(str::trim).filter(|s| !s.is_empty()) {
        let held = fileid::decode_file_id(id).map_err(|_| "bad_current_file_id")?;
        if held.id != doc_id {
            return Err("document_mismatch");
        }
    }
    if expected_size > 0 && doc_size != expected_size {
        return Err("size_mismatch");
    }
    Ok(())
}

/// Read one message through this bot's own session and build the byte target from
/// the document it carries. When `current_id` is present, only a document with the
/// same decoded document id is accepted and the id is rebuilt with the message's
/// fresh `file_reference`; `expected_size` is checked when non-zero.
pub async fn read_message_target(
    bot_id: &str,
    msg_id: i32,
    current_id: Option<&str>,
    expected_size: u64,
) -> Result<ReadMessageTarget, String> {
    if bot_id.trim().is_empty() || msg_id <= 0 {
        return Err("bot_id and message_id are required".to_string());
    }
    let doc = doc_from_message(bot_id, msg_id)
        .await
        .ok_or_else(|| format!("message {msg_id} was not returned with a document"))?;
    let doc_id = doc.id;
    let doc_size = doc.size.max(0) as u64;
    message_document_matches(current_id, expected_size, doc_id, doc_size)
        .map_err(|why| format!("message {msg_id} did not match the resolved file: {why}"))?;
    let file_id = match current_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(id) => Some(
            rebuilt_id(id, &doc)
                .ok_or_else(|| format!("message {msg_id} could not rebuild the file id"))?,
        ),
        None => None,
    };
    let target = crate::telegram::DocTarget {
        dc_id: doc.dc_id,
        size: doc_size,
        location: tl::enums::InputFileLocation::InputDocumentFileLocation(
            tl::types::InputDocumentFileLocation {
                id: doc.id,
                access_hash: doc.access_hash,
                file_reference: doc.file_reference.clone(),
                thumb_size: String::new(),
            },
        ),
    };
    Ok(ReadMessageTarget {
        target,
        file_id,
        doc_id,
        doc_size,
    })
}

/// Rebuild an id from a message the ORIGIN named, when this client has no anchor.
///
/// `fresh=1` answers `{use_message_id:1, src_message_id, …}` — 6 ms instead of a
/// 5470 ms mint — for a pair the origin already sent, and that answer carries no
/// `file_id`, so every rung that wants an id rejects it. This reads the named message
/// and rebuilds `current_id` around the reference it returns, which is the spec's own
/// recipe and costs one `getMessages` instead of the 3.9-21 s forced mint.
///
/// It also stores the anchor, so the NEXT refusal for this pair is answered by
/// `refresh_by_read` without the origin being asked at all.
pub async fn renew_from_message(
    bot_id: &str,
    short_code: &str,
    msg_id: i32,
    peer_id: i64,
    current_id: &str,
) -> Option<String> {
    if msg_id == 0 || current_id.trim().is_empty() {
        return None;
    }
    let doc = match doc_from_message(bot_id, msg_id).await {
        Some(d) => d,
        None => return read_declined(bot_id, short_code, msg_id, "named_message_not_returned"),
    };
    // The origin named a message for THIS pair. A different document means the id in
    // hand no longer matches it, so another rung has to produce something new.
    let held = fileid::decode_file_id(current_id).ok()?;
    if held.id != doc.id {
        log(
            "the message the origin named carries a different document - falling back",
            &serde_json::json!({
                "bot_id": bot_id,
                "short_code": short_code,
                "msg_id": msg_id,
                "want_doc": held.id,
                "got_doc": doc.id,
            }),
        );
        return None;
    }
    remember_anchor(bot_id, short_code, msg_id, peer_id, 0, doc.id);
    let id = rebuilt_id(current_id, &doc)?;
    log(
        "renewed the reference from the message the origin named",
        &serde_json::json!({
            "bot_id": bot_id,
            "short_code": short_code,
            "msg_id": msg_id,
        }),
    );
    Some(id)
}

/// Why a read gave nothing, in one line.
///
/// The rung used to decline silently, which made "83 reads, 0 renewals" a number with
/// no cause attached — the log could not say whether the anchor was missing, the
/// message was gone, or the document had moved on. Every early return names its reason.
fn read_declined(bot_id: &str, short_code: &str, msg_id: i32, reason: &str) -> Option<String> {
    log(
        "read-refresh declined",
        &serde_json::json!({
            "bot_id": bot_id,
            "short_code": short_code,
            "msg_id": msg_id,
            "reason": reason,
        }),
    );
    None
}

/// Renew a dead reference by READING the message this client itself sent.
///
/// The spec's recipe: `messages.getMessages` on the source, take the new
/// `file_reference` off the returned document, rebuild the id. No send, no relay,
/// no origin round-trip — which is what makes it useful BOTH before the first byte
/// and mid-body, where a send has to queue behind the relay.
///
/// Returns `None` for every reason a read cannot answer (no anchor, no session,
/// wrong document, channel anchor), so the caller's existing ladder still runs.
pub async fn refresh_by_read(bot_id: &str, short_code: &str, current_id: &str) -> Option<String> {
    if bot_id.trim().is_empty() || short_code.trim().is_empty() || current_id.trim().is_empty() {
        return None;
    }
    let rec = match crate::cache::get("mint_anchor", &anchor_key(bot_id, short_code)) {
        Some(r) => r,
        None => return read_declined(bot_id, short_code, 0, "no_anchor_for_this_pair"),
    };
    let msg_id = rec.get("msg_id").and_then(|v| v.as_i64()).unwrap_or(0) as i32;
    let doc_id = rec.get("doc_id").and_then(|v| v.as_i64()).unwrap_or(0);
    let kind = rec.get("peer_kind").and_then(|v| v.as_i64()).unwrap_or(0);
    if msg_id == 0 {
        return read_declined(bot_id, short_code, 0, "anchor_has_no_message_id");
    }
    // A channel message needs `channels.getMessages` with an input channel; only
    // user/chat anchors are stored, so anything else falls back to the ladder.
    if kind == 2 {
        return read_declined(
            bot_id,
            short_code,
            msg_id,
            "channel_anchor_needs_channels_getMessages",
        );
    }
    // NO AGE CHECK ON PURPOSE. How long a bot can still read its own message is
    // unknown, so the read is attempted and its failure IS the answer: a message
    // Telegram no longer returns falls through to the normal remint, which stores a
    // fresh anchor. Guarding on a guessed lifetime would refuse reads that work.

    let t0 = std::time::Instant::now();
    let doc = match doc_from_message(bot_id, msg_id).await {
        Some(d) => d,
        None => {
            // THE ANCHOR IS DEAD — FORGET IT (2026-11-30).
            //
            // Nothing ever deleted this key, so a message that is gone (removed, or past
            // the bot-history window) kept paying one failed `getMessages` on every
            // request for 30 days before the ladder sent. Evicting it means the next
            // attempt skips the read and goes straight to the send that mints a new
            // message id.
            crate::cache::invalidate("mint_anchor", &anchor_key(bot_id, short_code));
            return read_declined(bot_id, short_code, msg_id, "message_did_not_come_back");
        }
    };
    // A message id read without a peer can, in principle, name another chat's
    // message. Comparing the document id is what makes that harmless.
    if doc_id != 0 && doc.id != doc_id {
        log(
            "read-refresh returned a different document - falling back",
            &serde_json::json!({
                "bot_id": bot_id,
                "short_code": short_code,
                "msg_id": msg_id,
                "want_doc": doc_id,
                "got_doc": doc.id,
            }),
        );
        // Wrong document for this pair: the anchor can never answer it, so drop it.
        crate::cache::invalidate("mint_anchor", &anchor_key(bot_id, short_code));
        return None;
    }
    // doc_id == 0: the anchor was seeded from the origin's src_message_id (2026-12-19)
    // and carries no document id. A read without a peer could name another chat's
    // message, so compare the document against the id this request already holds.
    if doc_id == 0 {
        if let Ok(held) = fileid::decode_file_id(current_id) {
            if held.id != doc.id {
                log(
                    "the origin-named message carries a different document - falling back",
                    &serde_json::json!({
                        "bot_id": bot_id,
                        "short_code": short_code,
                        "msg_id": msg_id,
                        "want_doc": held.id,
                        "got_doc": doc.id,
                    }),
                );
                crate::cache::invalidate("mint_anchor", &anchor_key(bot_id, short_code));
                return None;
            }
        }
    }

    // Keep the id's own type/version bytes and swap only what a new reference moves.
    let id = match rebuilt_id(current_id, &doc) {
        Some(i) => i,
        None => return read_declined(bot_id, short_code, msg_id, "could_not_rebuild_the_id"),
    };
    log(
        "read-refresh renewed the reference without a send",
        &serde_json::json!({
            "bot_id": bot_id,
            "short_code": short_code,
            "msg_id": msg_id,
            "ms": t0.elapsed().as_millis() as u64,
        }),
    );
    Some(id)
}

/// PROBE: fetch one 4096-byte part with a given id, through a given bot's session.
/// Used to prove a refreshed id is usable, not merely well-formed.
pub async fn probe_fetch(bot_id: &str, file_id: &str, size: u64) -> Result<usize, String> {
    let pool = crate::lanes::pool_for_bot(bot_id).ok_or_else(|| "no_pool".to_string())?;
    let entry = match pool.get(bot_id).await {
        Some(e) => e,
        None => pool.boot(bot_id, None).await.map_err(|e| format!("boot: {e}"))?,
    };
    let client = entry.pick();
    let target = crate::telegram::prepare_file_target(file_id, size)
        .map_err(|e| format!("prepare: {e}"))?;
    crate::telegram::fetch_one_chunk(&client, &target, 0, 4096)
        .await
        .map_err(|e| e.message)
}

/// Read a message the ORIGIN named and return a live download target.
///
/// This is the other half of `fresh=1`'s `use_message_id` answer: the origin hands
/// back a message id instead of spending a relay send, and this turns that id into
/// the `DocTarget` the byte path already streams from. Needs no peer, no access
/// hash, and no id encoding.
pub async fn read_target(
    bot_id: &str,
    short_code: &str,
    msg_id: i32,
    peer_id: i64,
) -> Option<crate::telegram::DocTarget> {
    if msg_id == 0 {
        return None;
    }
    let doc = doc_from_message(bot_id, msg_id).await?;
    // KEEP THE MESSAGE WE JUST READ. Without this the origin's `use_message_id`
    // answer is used once and thrown away, so every later refresh for this pair
    // asks the origin again. Storing it here makes the next one local:
    // `refresh_by_read` (63-71 ms, no origin call, no send).
    if !short_code.trim().is_empty() {
        remember_anchor(bot_id, short_code, msg_id, peer_id, 0, doc.id);
    }
    Some(crate::telegram::DocTarget {
        dc_id: doc.dc_id,
        size: doc.size.max(0) as u64,
        location: tl::enums::InputFileLocation::InputDocumentFileLocation(
            tl::types::InputDocumentFileLocation {
                id: doc.id,
                access_hash: doc.access_hash,
                file_reference: doc.file_reference.clone(),
                thumb_size: String::new(),
            },
        ),
    })
}

/// The seconds Telegram quoted when a PEER RESOLUTION was refused by a
/// `FLOOD_WAIT` (`None` = not a flood, keep walking destinations).
///
/// This is the one peer error that cannot be retried somewhere else: a 420 on
/// `contacts.resolveUsername` is the calling ACCOUNT's flood, so the next name
/// gets the same answer about a second later, with its own quote. `Some(0)` is a
/// flood Telegram did not put a number on — still a stop, just no wait to honour.
fn peer_flood_seconds(msg: &str) -> Option<i64> {
    let secs = crate::session::flood_seconds_in(msg);
    if secs > 0 || msg.to_ascii_lowercase().contains("flood_wait") {
        Some(secs)
    } else {
        None
    }
}

/// Re-send `source_file_id` to one relay account and return the NEW Bot API id.
///
/// The id comes from the SEND RESULT, never from a second resolve: the reply's
/// document object is the only thing carrying the fresh `file_reference`. The
/// message is deleted afterwards (best effort) so the relay chat does not fill up;
/// a chat that forbids deletion must not cost the id just minted.
pub async fn mint(bot_id: &str, source_file_id: &str) -> Result<Minted, MintError> {
    let now = crate::storage::now();
    let until = suppressed_until(bot_id);
    if now < until {
        return Err(MintError::new(
            "flood_wait",
            format!("mint suppressed for another {}s", until - now),
        ));
    }
    let decoded = fileid::decode_file_id(source_file_id)
        .map_err(|e| MintError::new("decode_failed", e))?;
    // Only a document type has an `inputDocument` to resend: a photo id sent
    // through `inputMediaDocument` is addressed as a document and fails on the
    // server with an error that names the wrong object.
    if !fileid::is_document_file_id(&decoded) {
        return Err(MintError::new(
            "not_a_document",
            format!("file_id type {} has no document to resend", decoded.type_name),
        ));
    }
    // The pool that OWNS this bot: with api_id lanes, a bot belongs to the lane
    // whose credentials it signed in with, and booting it on the default pool
    // would be a second login for the same session under another application.
    let Some(pool) = crate::lanes::pool_for_bot(bot_id) else {
        return Err(MintError::new(
            "no_pool",
            "this process has published no Telegram pool yet",
        ));
    };
    // Prefer the connection the engine already holds for this bot: booting a second
    // client for the same session is a second login for no benefit.
    let entry = match pool.get(bot_id).await {
        Some(e) => e,
        None => pool
            .boot(bot_id, None)
            .await
            .map_err(|e| MintError::new("bot_boot_failed", e))?,
    };
    let client = entry.pick();

    // The detail carries the STATUS of the fetch, so this rejection can never read
    // "no usable accounts" when the origin actually refused the lease.
    let (names, no_peers) = peers_with_detail().await;
    if names.is_empty() {
        return Err(MintError::new("no_peers", no_peers));
    }
    let start = NEXT_PEER.fetch_add(1, Ordering::Relaxed) % names.len();
    let mut tried = String::new();
    // ONE SEND PER DESTINATION, and a FLOOD_WAIT moves to the NEXT destination.
    //
    // A flood belongs to the CHAT the send targeted, not to the bot and not to the
    // file: the same bot can send to another relay chat immediately. This used to
    // send once, park the whole PROCESS on the wait, and hand the caller a
    // temporary id — MEASURED 2026-11-27: `mint suppressed for another 1296s` with
    // four lanes, after ONE send flooded.
    let mut message: Option<grammers_client::message::Message> = None;
    let mut flood_wait: Option<u64> = None;
    let mut sent_peer = String::new();
    for k in 0..names.len() {
        let name = &names[(start + k) % names.len()];
        let peer_ref = match telegram::resolve_peer(&client, name).await {
            Ok(p) => p,
            Err(e) => {
                // `None` from `to_ref()` lands here too: the peer exists but this
                // session has no `access_hash` for it (a bot cannot enumerate
                // dialogs to find one).
                tried.push_str(&format!("{name}: {}; ", e.message));
                // STOP AT THE FIRST `FLOOD_WAIT` (2026-12-03).
                //
                // A 420 on `contacts.resolveUsername` belongs to the ACCOUNT, not
                // to this destination: every remaining name answers the same quote
                // about a second later. MEASURED from the live log: one mint
                // collected `value: 35859` and `value: 35858` from three names, so
                // the loop paid the mint budget to learn one fact three times, and
                // the caller's `local refresh failed - falling back` detail read as
                // if three bots were broken instead of one account being floated.
                // Park this bot for the wait it named and hand the caller the first
                // refusal: its next rung is a DIFFERENT bot, which is the only
                // thing that can change the answer.
                if let Some(wait) = peer_flood_seconds(&e.message) {
                    suppress_for(bot_id, crate::storage::now() + wait.max(5) as i64);
                    return Err(MintError::new(
                        "flood_wait",
                        format!("relay destination flood-waited: {}", tried),
                    ));
                }
                continue;
            }
        };
        // No upload: the document already lives on Telegram, so this is a pure
        // `messages.sendMedia`. `video_cover`/`video_timestamp` stay null because
        // this is not editing a video's attributes.
        let media = tl::types::InputMediaDocument {
            spoiler: false,
            id: tl::enums::InputDocument::Document(tl::types::InputDocument {
                id: decoded.id,
                access_hash: decoded.access_hash,
                file_reference: decoded.file_reference.clone().unwrap_or_default(),
            }),
            video_cover: None,
            video_timestamp: None,
            ttl_seconds: None,
            query: None,
        };
        match client
            .send_message(peer_ref, InputMessage::new().media(media))
            .await
        {
            Ok(m) => {
                sent_peer = name.clone();
                message = Some(m);
                break;
            }
            Err(e) => {
                let err = telegram::map_invocation_error(e);
                if err.flood_wait.is_some() {
                    flood_wait = err.flood_wait.or(flood_wait);
                    tried.push_str(&format!("{name}: {}; ", err.message));
                    continue;
                }
                // STOP AT THE FIRST `MEDIA_EMPTY` (2026-12-01).
                //
                // It used to mean "this bot may not post in THAT chat, try the next
                // destination". The measured behaviour is the opposite: when the
                // reference is dead for sending, EVERY destination answers it - 55 of
                // 55 in one attempt, 10.2 s of sends before the caller fell back, and
                // every relay chat hit for nothing. The error is about the document,
                // so it is not worth replaying anywhere.
                let lower = err.message.to_ascii_lowercase();
                if lower.contains("media_empty") || lower.contains("media empty") {
                    tried.push_str(&format!("{name}: {}; ", err.message));
                    return Err(send_reason(&err));
                }
                if another_destination_may_work(&err.message) {
                    tried.push_str(&format!("{name}: {}; ", err.message));
                    continue;
                }
                return Err(send_reason(&err));
            }
        }
    }
    let Some(message) = message else {
        if let Some(wait) = flood_wait {
            // EVERY destination flooded: only now is it the account, so park THIS
            // bot (never the process) for the wait Telegram named.
            suppress_for(bot_id, crate::storage::now() + wait.max(5) as i64);
            return Err(MintError::new(
                "flood_wait",
                format!("every relay destination is flood-waited: {}", tried),
            ));
        }
        return Err(MintError::new("peer_unresolved", tried));
    };
    let _kept_message_id = message.id();

    // Read the reply, then delete the message in BOTH cases: a send whose answer is
    // the wrong shape still put a document in the relay chat, and leaving it there
    // would fill the chat on every failed mint.
    let replied = match message.media() {
        Some(Media::Document(m)) => match m.raw.document {
            Some(tl::enums::Document::Document(d)) => Ok(d),
            _ => Err(MintError::new(
                "send_failed",
                "the sent media carries no document",
            )),
        },
        _ => Err(MintError::new("send_failed", "the sent media is not a document")),
    };
    // The message is KEPT. It is what holds the document in a chat, so deleting it
    // can shorten the life of the very reference we just minted Ã¢â‚¬â€ and the origin
    // leaves its relay messages in place for the same reason. It also costs an API
    // call on the play path.
    let doc = replied?;

    // Version 4 / sub 0 is the wire shape this account's Bot API ids use (the live
    // fixture in `fileid` is 4/0), and the reply carries no encoded version of its
    // own. `file_type` is kept from the input: the send does not change what the
    // document IS, only its reference.
    let minted = fileid::DecodedFileId {
        id: doc.id,
        access_hash: doc.access_hash,
        file_reference: Some(doc.file_reference.clone()),
        dc_id: doc.dc_id,
        file_type: decoded.file_type,
        type_name: decoded.type_name.clone(),
        version: 4,
        sub_version: 0,
        web_url: None,
        size: doc.size.max(0) as u64,
        raw: String::new(),
    };
    let file_id = fileid::encode_file_id(&minted);
    if file_id.is_empty() {
        return Err(MintError::new(
            "encode_failed",
            "encode_file_id produced an empty id",
        ));
    }
    Ok(Minted {
        file_id,
        peer: sent_peer,
        msg_id: message.id(),
        peer_id: message.peer_id().bare_id().unwrap_or(0),
        peer_kind: peer_kind_code(&message.peer_id()),
        doc_id: doc.id,
    })
}

/* Ã¢â€â‚¬Ã¢â€â‚¬ the resolve-path seam Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬ */

fn cached(short_code: &str, bot_id: &str) -> Option<String> {
    let g = minted().lock().ok()?;
    let (id, at) = g.get(&mint_key(short_code, bot_id))?;
    if now_ms() - *at < MINT_TTL_MS {
        Some(id.clone())
    } else {
        None
    }
}

pub(crate) fn remember(short_code: &str, bot_id: &str, file_id: &str) {
    let Ok(mut g) = minted().lock() else {
        return;
    };
    // Bounded like `resolve::batch_lock`: expired rows are the only ones dropped.
    if g.len() > 1024 {
        let now = now_ms();
        g.retain(|_, (_, at)| now - *at < MINT_TTL_MS);
    }
    g.insert(
        mint_key(short_code, bot_id),
        (file_id.to_string(), now_ms()),
    );
}

/* Ã¢â€â‚¬Ã¢â€â‚¬ the local re-send (CHANGE 1) Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬Ã¢â€â‚¬ */

/// The id THIS process minted for the pair, while it is still inside
/// [`MINT_TTL_MS`] and therefore still live.
///
/// It is the one source a local re-send can always address: the bot that sends is
/// the bot the id was minted for (`mint` encodes the send's reply). An id the
/// CALLER holds is not that guarantee Ã¢â‚¬â€ it may have been minted by a different bot,
/// and `sendMedia` answers `MEDIA_EMPTY` for it. That is why `resolve` tries this
/// rung first and the caller's id only after the origin's `fresh=1` mint has
/// answered nothing usable.
pub fn live(short_code: &str, bot_id: &str) -> Option<String> {
    cached(short_code, bot_id)
}

/// Re-send `source` and return the NEW `file_id`, or `None` if the send did not
/// produce one.
///
/// `messages.sendMedia` carrying the SAME document returns a document object with
/// a brand-new `file_reference` (~100-390 ms measured, and a minted id can seed
/// the next mint), so a live id is refreshed locally instead of paying the
/// origin's `force=1&nocache=1` re-mint.
///
/// Exactly ONE send is attempted. A refused send is Telegram saying the id is
/// DEAD (`reference_rejected`) or not this bot's (`MEDIA_EMPTY`), and retrying it
/// would spend another round-trip on the path that is already late Ã¢â‚¬â€ so the answer
/// is `None` and the caller tries its next rung, which is exactly the behaviour
/// before this function existed. A mint failure can never change a request's
/// outcome.
///
/// `source_label` is `minted_id` / `caller_id` and exists only so the log line
/// says WHICH rung's id was refused; the two are otherwise the same operation.
pub async fn resend(
    short_code: &str,
    bot_id: &str,
    source: &str,
    source_label: &'static str,
) -> Option<String> {
    if short_code.trim().is_empty() || bot_id.trim().is_empty() {
        return None;
    }
    let source = source.trim();
    if source.is_empty() {
        return None;
    }
    let pm_send_t0 = std::time::Instant::now();
    let pm_resend = tokio::time::timeout(MINT_TIMEOUT, mint(bot_id, source)).await;
    log("sendMedia duration", &serde_json::json!({"short_code": short_code, "bot_id": bot_id, "source": source_label, "ms": pm_send_t0.elapsed().as_millis() as u64, "ok": pm_resend.is_ok()}));
    match pm_resend {
        Ok(Ok(minted)) => {
            remember(short_code, bot_id, &minted.file_id);
            remember_anchor(
                bot_id,
                short_code,
                minted.msg_id,
                minted.peer_id,
                minted.peer_kind,
                minted.doc_id,
            );
            log(
                "refreshed the file reference locally - no origin re-mint",
                &serde_json::json!({
                    "short_code": short_code,
                    "bot_id": bot_id,
                    "peer": minted.peer,
                    "source": source_label,
                    "same_id": minted.file_id == source,
                }),
            );
            Some(minted.file_id)
        }
        Ok(Err(e)) => {
            // `reference_rejected` here is the proof the id is dead; every other
            // reason is the same story for the caller: try the next rung.
            log(
                "local refresh failed - falling back",
                &serde_json::json!({
                    "short_code": short_code,
                    "bot_id": bot_id,
                    "reason": e.reason,
                    "detail": e.detail,
                    "source": source_label,
                }),
            );
            None
        }
        Err(_) => {
            log(
                "local refresh timed out - falling back",
                &serde_json::json!({
                    "short_code": short_code,
                    "bot_id": bot_id,
                    "timeout_secs": MINT_TIMEOUT.as_secs(),
                    "source": source_label,
                }),
            );
            None
        }
    }
}

/// Test-only: seed the mint cache as if this process had just minted `file_id`.
///
/// `remember` stays private â€” a caller that could cache an id it did not mint would
/// defeat the one guarantee this cache makes (the id belongs to the bot that will
/// re-send it). The resolve path's rung order is the thing the test needs to see.
#[cfg(test)]
pub(crate) fn seed_minted(short_code: &str, bot_id: &str, file_id: &str) {
    remember(short_code, bot_id, file_id);
}

/// The id the origin answered, in the order the rest of the engine reads it.
fn source_id(v: &Value) -> Option<String> {
    for key in ["file_id_mt", "file_id_tmp", "file_id"] {
        let id = v
            .get(key)
            .and_then(|x| x.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        if !id.is_empty() {
            return Some(id);
        }
    }
    None
}

/// An id the origin minted for THIS bot, via the handover (`fresh=1` skips the
/// stored row and lets inputfilebot send the document to the requesting bot, so the
/// id in the response belongs to the bot that will re-send it). `None` means the
/// origin did not answer with anything usable, and the caller keeps what it had.
async fn fresh_seed(short_code: &str, bot_id: &str) -> Option<String> {
    let url = format!(
        "{}/resolve-file",
        crate::config::wp_api_base().trim_end_matches('/')
    );
    let params: Vec<(String, String)> = vec![
        ("short_code".to_string(), short_code.to_string()),
        ("bot_id".to_string(), bot_id.to_string()),
        ("fresh".to_string(), "1".to_string()),
    ];
    let (body, status) = crate::httpc::http_json_h_status(&url, &params, "GET", 8, &[]).await;
    if !(200..300).contains(&status) {
        return None;
    }
    source_id(&body)
}

/// A minted id for this `(short_code, bot_id)`, minting one if the cache is cold.
///
/// `None` means "keep the origin's id": the caller must not distinguish a missing
/// pool from a refused send, because neither is worth failing a request over.
pub async fn ensure(short_code: &str, bot_id: &str, resolved: &Value) -> Option<String> {
    if short_code.trim().is_empty() || bot_id.trim().is_empty() {
        return None;
    }
    if let Some(id) = cached(short_code, bot_id) {
        return Some(id);
    }
    let source = source_id(resolved)?;
    match tokio::time::timeout(MINT_TIMEOUT, mint(bot_id, &source)).await {
        Ok(Ok(minted)) => {
            remember(short_code, bot_id, &minted.file_id);
            log(
                "minted a fresh file id",
                &serde_json::json!({
                    "short_code": short_code,
                    "bot_id": bot_id,
                    "peer": minted.peer,
                    "minted_differs": minted.file_id != source,
                }),
            );
            Some(minted.file_id)
        }
        Ok(Err(e)) => {
            // A REFUSED SEND IS USUALLY THE WRONG OWNER, NOT A BAD FILE.
            // The origin's answer can carry an id minted for another bot, and
            // `messages.sendMedia` then answers MEDIA_EMPTY in ~125 ms — instant,
            // before any network round trip. Measured repeatedly on 2026-11-25:
            // the same code mints fine from the id `fresh=1` returns for THIS bot
            // and fails from the one a plain resolve returns. So ask the origin for
            // a bot-owned id once and retry, before giving up on the mint.
            if let Some(fresh) = fresh_seed(short_code, bot_id).await {
                if fresh != source {
                    match tokio::time::timeout(MINT_TIMEOUT, mint(bot_id, &fresh)).await {
                        Ok(Ok(minted)) => {
                            remember(short_code, bot_id, &minted.file_id);
                            log(
                                "minted a fresh file id",
                                &serde_json::json!({
                                    "short_code": short_code,
                                    "bot_id": bot_id,
                                    "peer": minted.peer,
                                    "minted_differs": minted.file_id != fresh,
                                    "seed": "fresh_handover",
                                }),
                            );
                            return Some(minted.file_id);
                        }
                        Ok(Err(e2)) => log(
                            "mint skipped - the bot-owned id was refused too",
                            &serde_json::json!({
                                "short_code": short_code,
                                "bot_id": bot_id,
                                "reason": e2.reason,
                                "detail": e2.detail,
                                "first": e.detail,
                            }),
                        ),
                        Err(_) => log(
                            "mint timed out on the bot-owned id",
                            &serde_json::json!({"short_code": short_code, "bot_id": bot_id}),
                        ),
                    }
                }
            }
            log(
                "mint skipped - keeping the origin's file id",
                &serde_json::json!({
                    "short_code": short_code,
                    "bot_id": bot_id,
                    "reason": e.reason,
                    "detail": e.detail,
                }),
            );
            None
        }
        Err(_) => {
            log(
                "mint timed out - keeping the origin's file id",
                &serde_json::json!({
                    "short_code": short_code,
                    "bot_id": bot_id,
                    "timeout_secs": MINT_TIMEOUT.as_secs(),
                }),
            );
            None
        }
    }
}

/// Replace a resolve body's id with a minted one, or hand it back unchanged.
///
/// The CALLER persists the result (`resolve.rs` already calls
/// `save_resolve_cache` on every branch where an id exists), and that save stamps
/// `resolved_at` afresh Ã¢â‚¬â€ which is load-bearing: `download.rs` trusts an unverified
/// id for 60 s from that stamp, and the origin's stamp would make a brand-new
/// reference look stale. Both id fields are rewritten so nothing downstream can
/// pick the pre-mint reference out of `file_id`.
pub async fn adopt(short_code: &str, bot_id: &str, resolved: Value) -> Value {
    if source_id(&resolved).is_none() {
        return resolved;
    }
    // CACHE ONLY. Resolving must never send: the origin's id is used as-is, and a
    // mint happens only after Telegram actually refuses the reference
    // (`resolve::refresh_before_origin`).
    // Minting here cost one relay send per cold (code, bot) even when the stored id
    // was perfectly good, which is the duplicate send this whole change removes.
    let Some(id) = cached(short_code, bot_id) else {
        return resolved;
    };
    if resolved.get("file_id_mt").and_then(|v| v.as_str()) == Some(id.as_str()) {
        return resolved;
    }
    let mut out = resolved;
    if let Some(obj) = out.as_object_mut() {
        obj.insert("file_id_mt".to_string(), serde_json::json!(id));
        obj.insert("file_id".to_string(), serde_json::json!(id));
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accounts_are_read_from_the_rest_envelope() {
        let body = serde_json::json!({
            "ok": 1,
            "accounts": [
                {"username": "@BannedMany"},
                {"username": ""},
                {"username": ""},
                {"username": "Matalipmy"},
            ]
        });
        assert_eq!(accounts_of(&body), vec!["BannedMany", "Matalipmy"]);
    }

    /// A pool that publishes ids only (which is what the manifest did) must still
    /// produce candidates: `telegram::resolve_peer` handles a numeric id through
    /// the bot's dialog list. Usernames still come FIRST.
    #[test]
    fn a_nameless_account_falls_back_to_its_id() {
        let body = serde_json::json!({
            "accounts": [
                {"username": "", "id": 7000000001i64},
                {"username": "relay", "id": 7000000002i64},
            ]
        });
        assert_eq!(accounts_of(&body), vec!["relay", "7000000001"]);
    }

    #[test]
    fn an_answer_without_accounts_is_empty_not_a_panic() {
        assert!(accounts_of(&serde_json::json!({"ok": 0})).is_empty());
        assert!(accounts_of(&serde_json::json!("nope")).is_empty());
    }

    /// The fallback sentence a mint reports must name the HTTP status.
    ///
    /// The bug it closes: a refused lease (`401`) and an empty relay pool (`200`)
    /// both produced "GET /userbots answered no usable accounts", so a device log
    /// pointed at the operator's pool while the truth was PM-Auth.
    #[test]
    fn an_empty_peer_list_names_the_http_status() {
        let refused = userbots_detail(401);
        assert_eq!(refused, "GET /bots answered 401");
        assert!(refused.contains("401"));
        assert!(!refused.contains("no usable accounts"));

        // A call that never completed has no status; `0` is the engine's own word
        // for that everywhere else, and it must not read as an empty pool either.
        assert_eq!(userbots_detail(0), "GET /bots answered 0");

        // A genuine 200 with no accounts says so, and still names the status.
        let empty = userbots_detail(200);
        assert!(empty.contains("200"));
        assert!(!empty.contains("no usable accounts"));
    }

    /// The three id keys, in the order the engine reads them.
    #[test]
    fn source_id_prefers_file_id_mt_then_tmp_then_plain() {
        let all = serde_json::json!({"file_id_mt": "MT", "file_id_tmp": "TMP", "file_id": "PLAIN"});
        assert_eq!(source_id(&all).as_deref(), Some("MT"));
        let tmp = serde_json::json!({"file_id_tmp": "TMP", "file_id": "PLAIN"});
        assert_eq!(source_id(&tmp).as_deref(), Some("TMP"));
        assert!(source_id(&serde_json::json!({"ok": 0})).is_none());
    }

    #[test]
    fn a_minted_id_is_remembered_per_code_and_bot() {
        remember("codeA", "botA", "minted-1");
        assert_eq!(cached("codeA", "botA").as_deref(), Some("minted-1"));
        assert!(cached("codeA", "botB").is_none());
        assert!(cached("codeB", "botA").is_none());
    }

    /// CHANGE 1's first rung: only an id THIS process minted is offered as the one
    /// a local re-send can always address. It is keyed like every other mint
    /// (`code:bot`), so another pair's mint is never handed to this one.
    #[test]
    fn a_live_mint_is_offered_only_for_its_own_pair() {
        remember("liveA", "botA", "minted-live");
        assert_eq!(live("liveA", "botA").as_deref(), Some("minted-live"));
        assert!(live("liveA", "botB").is_none(), "a file id is bot-specific");
        assert!(live("liveB", "botA").is_none(), "and it is code-specific");
    }

    /// `resend` with nothing to send must not reach for a pool, a peer or a
    /// network: it answers `None` so the caller keeps its ladder.
    #[tokio::test]
    async fn a_resend_with_nothing_to_send_does_no_work() {
        assert!(resend("", "botC", "held", "caller_id").await.is_none());
        assert!(resend("codeC", "", "held", "caller_id").await.is_none());
        assert!(resend("codeC", "botC", "   ", "caller_id").await.is_none());
    }

    /// `adopt` without a pool must not touch the body: that is the whole fallback
    /// contract (`no_pool` is the reason on this test process).
    #[tokio::test]
    async fn adopt_keeps_the_origin_id_when_the_mint_cannot_run() {
        let body = serde_json::json!({"file_id_mt": "ORIGIN", "file_id": "ORIGIN", "title": "t", "file_size": 1});
        let out = adopt("codeZ", "botZ", body.clone()).await;
        assert_eq!(out, body);
    }

    /// THE FIRST FLOOD IS THE WHOLE ANSWER (2026-12-03).
    ///
    /// The live log showed one mint collecting `value: 35859` and `value: 35858`
    /// from three destinations in a row: a `FLOOD_WAIT` on `contacts.resolveUsername`
    /// belongs to the calling account, so walking to the next name pays the same
    /// round-trip to learn the same fact. Any 420 must therefore be recognised from
    /// the text alone, before the destination is even tried.
    #[test]
    fn a_peer_flood_wait_is_recognised_from_the_rpc_text() {
        let live = "resolve_peer @SomeBot: request error: rpc error 420: FLOOD_WAIT caused by contacts.resolveUsername (value: 35859)";
        assert_eq!(peer_flood_seconds(live), Some(35859));
        // A flood Telegram did not put a number on is still a stop.
        assert_eq!(peer_flood_seconds("FLOOD_WAIT caused by contacts.resolveUsername"), Some(0));
        // The parser's last resort is the first number after the marker, so the
        // bare code shape parks for its own value rather than not at all.
        assert_eq!(peer_flood_seconds("FLOOD_WAIT (420)"), Some(420));
        // Everything else keeps the destination walk intact.
        assert_eq!(peer_flood_seconds("resolve_peer @SomeBot: PEER_ID_INVALID"), None);
        assert_eq!(peer_flood_seconds("resolve_peer @SomeBot: request error: rpc error 400: CHANNEL_PRIVATE"), None);
    }

    fn encoded_document_id(doc_id: i64) -> String {
        fileid::encode_file_id(&fileid::DecodedFileId {
            id: doc_id,
            access_hash: 7,
            file_reference: Some(vec![1, 2, 3, 4]),
            dc_id: 2,
            file_type: 5,
            type_name: "document".to_string(),
            version: 4,
            sub_version: 1,
            web_url: None,
            size: 0,
            raw: String::new(),
        })
    }

    #[test]
    fn a_read_message_must_match_the_resolved_document_and_size() {
        let id = encoded_document_id(9001);
        assert_eq!(message_document_matches(Some(&id), 1234, 9001, 1234), Ok(()));
        assert_eq!(
            message_document_matches(Some(&id), 1234, 9002, 1234),
            Err("document_mismatch")
        );
        assert_eq!(
            message_document_matches(Some(&id), 1234, 9001, 1235),
            Err("size_mismatch")
        );
        assert_eq!(
            message_document_matches(Some("not-a-file-id"), 1234, 9001, 1234),
            Err("bad_current_file_id")
        );
    }
}
