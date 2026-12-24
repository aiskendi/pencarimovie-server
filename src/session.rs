//! Port of the `telegram_session` group, backend.php:554-1075 and 6324-6459:
//! `fd_get_bot_id`, `fd_clear_bot_id`, `fd_get_bot_session_path`,
//! `fd_has_local_session`, `fd_load_session_meta`, `fd_save_session_meta`,
//! `fd_clear_session_meta`, `fd_get_bot_pool`, `fd_save_bot_pool`,
//! `fd_add_pool_bot`, `fd_remove_pool_bot`, `fd_pick_pool_bot`,
//! `fd_is_guest_provision_in_progress`, `fd_auto_provision_guest`,
//! `fd_find_orphan_session_bot_id`, `fd_clear_session_directory`,
//! `fd_clear_session`, `fd_measure_clock_offset`, `fd_clock_skew_message`,
//! `fd_friendly_login_error`.
//!
//! The bot is never copied from the PHP install: provisioning asks WordPress
//! for a guest token (`GET {WP_API_BASE}/provision-session` -> `{ok, bot_token,
//! api_secret}`) and this port logs that bot in with grammers, persisting its
//! own session under `storage/sessions/<bot_id>/session.rust.json`.
//!
//! Locking: the PHP uses `flock()`. Here the same semantics (exclusive,
//! non-blocking, 30s wait, 300s staleness reclaim, heartbeat file) are
//! reproduced with an `O_EXCL` lock file and a heartbeat stamp.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::time::Duration;

use rand::RngCore;
use serde_json::Value;

use crate::config::wp_api_base;
use crate::credentials::{save_api_secret, get_api_secret};
use base64::Engine;
use base64::engine::general_purpose::STANDARD;

use crate::httpc::{http_json, http_json_h, http_json_h_status_body};
use crate::log::log;
use crate::storage::{now, storage_path};

/* ── identity ────────────────────────────────────────────────────────────── */

pub fn session_meta_path() -> PathBuf {
    storage_path("session_meta.json")
}

pub fn bot_pool_path() -> PathBuf {
    storage_path("bot_pool.json")
}

pub fn bot_id_cache_path() -> PathBuf {
    storage_path("bot_id.txt")
}

/// Bots the ORIGIN has declared dead, keyed by bot id.
///
/// A `BOT_TOKENS` bot cannot be removed from a running process, so the verdict
/// needs somewhere to live that outlives the request: this file. It is the only
/// reason a token that still logs in is skipped, and it is cleared the moment
/// that token signs in again ([`clear_bot_dead()`], called from the login path).
pub fn dead_bots_path() -> PathBuf {
    storage_path("dead_bots.json")
}

pub fn dead_bots() -> serde_json::Map<String, Value> {
    fs::read_to_string(dead_bots_path())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_object().cloned())
        .unwrap_or_default()
}

/// Bot ids whose Telegram session this process RESUMED from an existing file.
///
/// A `file_reference` is bound to the auth key that minted it. A resume keeps that
/// key, so a reference minted by the PREVIOUS process stays readable; a fresh
/// sign-in replaces the key and kills it. `download` used to refuse every id
/// stamped before this process started, which threw away VERIFIED ids on every
/// restart and sent the next Play to the origin to re-mint — measured 2026-11-29:
/// `cached file_id refused as stale {verified_age_s:679}` for a code with 91
/// holders, followed by `ORIGIN_BUSY` because the origin had to answer instead.
///
/// Only the resumed bots are recorded, so a process that logged in fresh (new auth
/// key, ephemeral storage) keeps the old conservative behaviour.
fn continuous_sessions() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static SET: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    SET.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

pub fn mark_session_continuous(bot_id: &str) {
    let id = bot_id.trim();
    if id.is_empty() {
        return;
    }
    if let Ok(mut set) = continuous_sessions().lock() {
        set.insert(id.to_string());
    }
}

/// Did this bot's session survive a restart (resumed, same auth key)?
pub fn session_is_continuous(bot_id: &str) -> bool {
    let id = bot_id.trim();
    if id.is_empty() {
        return false;
    }
    continuous_sessions()
        .lock()
        .map(|set| set.contains(id))
        .unwrap_or(false)
}

/// Seed [`session_is_continuous`] from the session files on disk.
///
/// A bot whose session file already exists will be RESUMED at boot (same auth key),
/// so a `file_reference` minted by the previous process is still readable. The
/// marker must be in place BEFORE the first download decides whether its cached id
/// is stale: bots are booted LAZILY, and measured 2026-11-29 the decision ran first
/// — `cached file_id refused as stale {verified_age_s:53}` was printed *before*
/// `telegram session resumed` — so a 53-second-old verified id was thrown away and
/// the origin had to re-mint it (the `ORIGIN_BUSY` the operator sees as "it is not
/// using the already solved file_id").
pub fn prime_continuous_sessions() {
    let dir = storage_path("sessions");
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut bots = 0usize;
    for e in entries.flatten() {
        if !e.path().is_dir() {
            continue;
        }
        let Some(name) = e.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if !crate::telegram::has_session_file(&name) {
            continue;
        }
        mark_session_continuous(&name);
        bots += 1;
    }
    if bots > 0 {
        log(
            "continuous sessions primed",
            &serde_json::json!({"bots": bots}),
        );
    }
}

pub fn is_bot_dead(bot_id: &str) -> bool {
    let id = bot_id.trim();
    !id.is_empty() && dead_bots().contains_key(id)
}

/// Forget a dead verdict: the bot signed in again, so the operator's retry counts.
pub fn clear_bot_dead(bot_id: &str) {
    let id = bot_id.trim();
    if id.is_empty() {
        return;
    }
    let mut map = dead_bots();
    if map.remove(id).is_some() {
        let _ = fs::write(dead_bots_path(), Value::Object(map).to_string());
        log("dead bot mark cleared after a successful sign-in", &serde_json::json!({"bot_id": id}));
    }
}

pub fn load_session_meta() -> Value {
    fs::read_to_string(session_meta_path())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| serde_json::json!({}))
}

pub fn save_session_meta(bot_id: &str, bot_username: &str, bot_name: &str) {
    let body = serde_json::json!({
        "bot_id": bot_id,
        "bot_username": bot_username,
        "bot_name": bot_name,
    });
    let _ = fs::write(session_meta_path(), body.to_string());
    add_pool_bot(serde_json::json!({
        "bot_id": bot_id,
        "bot_username": bot_username,
        "bot_name": bot_name,
        "is_active": true,
        "status": "online",
        "updated_at": now(),
    }));
    clear_bot_id();
}

pub fn clear_session_meta() {
    let _ = fs::remove_file(session_meta_path());
}

/// Bot tokens supplied by the environment, in order.
///
/// `BOT_TOKENS` (plural) is a comma / semicolon / whitespace separated list;
/// `TG_BOT_TOKENS` is an alias, and the legacy single `BOT_TOKEN` /
/// `TG_BOT_TOKEN` counts as a one-element list.
///
/// Why this exists: the bot pool is per-process DISK state (`bot_pool.json`
/// plus `sessions/<bot_id>/session.rust.json`). On a PaaS with more than one
/// instance — Heroku `web.1..web.N`, Fly machines, a scaled Render service —
/// every instance has its own ephemeral disk, so a bot added through
/// `/api/bots/add` exists on exactly ONE instance. Measured on Heroku with 5
/// dynos: 14 `/api/bots` reads returned **5 distinct pools**, each holding only
/// its own auto-provisioned guest bot, and the bot the user added was visible
/// on one of them. An env list is the only bot state every instance shares.
/// Split a `BOT_TOKENS` value (comma / semicolon / any whitespace, so a
/// newline-separated `heroku config:set` paste works) and append each token not
/// already present.
fn parse_token_list(raw: &str, out: &mut Vec<String>) {
    for part in raw.split([',', ';', '\n', '\r', '\t', ' ']) {
        let token = part.trim();
        // A bot token is always `<digits>:<secret>`; requiring the colon keeps a
        // stray word in the list from being treated as a credential.
        if !token.is_empty() && token.contains(':') && !out.iter().any(|t| t == token) {
            out.push(token.to_string());
        }
    }
}

pub fn env_bot_tokens() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    // `std::env::var` directly (not the `env()` helper) so an EMPTY `BOT_TOKENS`
    // cannot shadow the singular fallbacks.
    for key in ["BOT_TOKENS", "TG_BOT_TOKENS"] {
        if let Ok(raw) = std::env::var(key) {
            parse_token_list(&raw, &mut out);
        }
    }
    for key in ["BOT_TOKEN", "TG_BOT_TOKEN"] {
        if let Ok(raw) = std::env::var(key) {
            parse_token_list(&raw, &mut out);
        }
    }
    out
}

/// The env token that owns `bot_id`, so a bot listed only in `BOT_TOKENS` can be
/// logged in on demand (it has no session file on a freshly booted instance).
pub fn env_token_for(bot_id: &str) -> Option<String> {
    let id = bot_id.trim();
    if id.is_empty() {
        return None;
    }
    env_bot_tokens()
        .into_iter()
        .find(|t| t.split(':').next().unwrap_or("").trim() == id)
}

pub fn get_bot_id() -> String {
    let meta = load_session_meta();
    let from_meta = meta
        .get("bot_id")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    if !from_meta.is_empty() {
        return from_meta;
    }
    if let Some(first) = env_bot_tokens().iter().find(|t| {
        let id = t.split(':').next().unwrap_or("").trim().to_string();
        !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()) && !is_bot_dead(&id)
    }) {
        let id = first.split(':').next().unwrap_or("").trim();
        if !id.is_empty() && id.chars().all(|c| c.is_ascii_digit()) {
            return id.to_string();
        }
    }
    let pool = read_pool_file();
    for b in &pool {
        let active = b.get("is_active").and_then(|v| v.as_bool()).unwrap_or(false);
        let id = b.get("bot_id").and_then(|v| v.as_str()).unwrap_or("");
        if active && !id.is_empty() && !is_bot_dead(id) {
            return id.to_string();
        }
    }
    if let Some(first) = pool
        .iter()
        .find(|b| !is_bot_dead(b.get("bot_id").and_then(|v| v.as_str()).unwrap_or("")))
    {
        let id = first.get("bot_id").and_then(|v| v.as_str()).unwrap_or("");
        if !id.is_empty() {
            return id.to_string();
        }
    }
    fs::read_to_string(bot_id_cache_path())
        .map(|s| s.trim().to_string())
        .unwrap_or_default()
}

pub fn clear_bot_id() {
    let _ = fs::remove_file(bot_id_cache_path());
}

pub fn has_local_session(bot_id: &str) -> bool {
    let id = bot_id.trim();
    if !id.is_empty() {
        return crate::telegram::has_session_file(id);
    }
    let active = get_bot_id();
    if !active.is_empty() && crate::telegram::has_session_file(&active) {
        return true;
    }
    for b in get_bot_pool() {
        let bid = b.get("bot_id").and_then(|v| v.as_str()).unwrap_or("");
        if !bid.is_empty() && !is_bot_dead(bid) && crate::telegram::has_session_file(bid) {
            return true;
        }
    }
    // A LANE bot is a session too. Without this the download pre-flight saw "no
    // session" on a lane-only install and started its own guest provision on every
    // request, competing with the lane leasing (Heroku: "Connecting guest bot in
    // progress" on every Play while the lanes were already signed in).
    if let Some(lane) = crate::lanes::registry().map(|r| r.default_lane()) {
        let bid = lane.bot_id();
        if !bid.is_empty() && !is_bot_dead(&bid) && crate::telegram::has_session_file(&bid) {
            return true;
        }
    }
    false
}

/* ── bot pool ────────────────────────────────────────────────────────────── */

fn read_pool_file() -> Vec<Value> {
    fs::read_to_string(bot_pool_path())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .and_then(|v| v.as_array().cloned())
        .unwrap_or_default()
}

/// The on-disk pool, repaired with the active bot when `session_meta.json`
/// proves it existed. Every MUTATION uses this (never the env-merged view), so a
/// bot supplied by `BOT_TOKENS` is never written into `bot_pool.json`.
fn file_pool() -> Vec<Value> {
    let mut pool = read_pool_file();
    let active = get_bot_id();
    // Only repair a genuinely missing entry (session_meta.json on disk), exactly
    // like the PHP: never resurrect a cleared session.
    if !active.is_empty()
        && !pool
            .iter()
            .any(|b| b.get("bot_id").and_then(|v| v.as_str()) == Some(active.as_str()))
        && session_meta_path().exists()
    {
        let meta = load_session_meta();
        pool.push(serde_json::json!({
            "bot_id": active,
            "bot_username": meta.get("bot_username").and_then(|v| v.as_str()).unwrap_or(""),
            "bot_name": meta.get("bot_name").and_then(|v| v.as_str()).unwrap_or(active.as_str()),
            "status": "online",
            "added_at": now(),
            "updated_at": now(),
            "is_active": true,
        }));
        save_bot_pool(&pool);
    }
    pool
}

/// The pool as every reader sees it: the on-disk entries plus every bot the
/// environment supplies. On a multi-instance deploy this is what makes all
/// instances agree on the pool — see [`env_bot_tokens()`]. Env entries carry
/// `"is_env": true` and are NOT persisted, so unsetting the variable removes
/// them again.
pub fn get_bot_pool() -> Vec<Value> {
    let mut pool = file_pool();
    for token in env_bot_tokens() {
        let id = token.split(':').next().unwrap_or("").trim().to_string();
        if id.is_empty() {
            continue;
        }
        if pool
            .iter()
            .any(|b| b.get("bot_id").and_then(|v| v.as_str()) == Some(id.as_str()))
        {
            continue;
        }
        pool.push(serde_json::json!({
            "bot_id": id,
            "bot_username": "",
            "bot_name": format!("Bot {}", id),
            "status": "online",
            "source": "env",
            "is_env": true,
            "added_at": now(),
            "updated_at": now(),
        }));
    }
    // A retired env token stays in the list (it cannot be deleted from the
    // environment), but its row must SAY so — otherwise `/api/bots` shows a bot
    // "online" that every resolve is skipping.
    let dead = dead_bots();
    if !dead.is_empty() {
        for b in pool.iter_mut() {
            let id = b.get("bot_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
            let Some(entry) = dead.get(&id) else { continue };
            if let Some(obj) = b.as_object_mut() {
                obj.insert("status".to_string(), serde_json::json!("dead"));
                obj.insert(
                    "dead_reason".to_string(),
                    entry.get("reason").cloned().unwrap_or(Value::Null),
                );
                obj.insert("is_active".to_string(), Value::Bool(false));
            }
        }
    }
    pool
}

/// The pool as WORK selection must see it: only bots this instance can actually
/// stream with.
///
/// [`get_bot_pool()`] is the display/administration view — a bot that is listed
/// but has never logged in HERE still belongs in it, or the dashboard could not
/// offer it and `remove_pool_bot()` could not find it. It must never be the
/// download view: a bot with no session file cannot fetch a byte, and while a
/// login `FLOOD_WAIT` is recorded it cannot even be logged in. Picking one
/// therefore guarantees a doomed `boot()` that RE-ARMS the wait — measured live:
/// `retry_after: 2421`, because the login attempt itself was the flood.
pub fn pool_ready() -> Vec<Value> {
    get_bot_pool()
        .into_iter()
        .filter(|b| {
            let id = b.get("bot_id").and_then(|v| v.as_str()).unwrap_or("");
            !id.is_empty() && !is_bot_dead(id) && crate::telegram::has_session_file(id)
        })
        .collect()
}

pub fn save_bot_pool(pool: &[Value]) {
    let body = serde_json::to_string_pretty(&Value::Array(pool.to_vec()))
        .unwrap_or_else(|_| "[]".to_string());
    let _ = fs::write(bot_pool_path(), body);
}

pub fn add_pool_bot(bot_data: Value) -> Vec<Value> {
    let bot_id = bot_data.get("bot_id").and_then(|v| v.as_str()).unwrap_or("").trim().to_string();
    if bot_id.is_empty() {
        return Vec::new();
    }
    let mut pool = file_pool();
    let mut found = false;
    for item in pool.iter_mut() {
        if item.get("bot_id").and_then(|v| v.as_str()) == Some(bot_id.as_str()) {
            if let (Some(dst), Some(src)) = (item.as_object_mut(), bot_data.as_object()) {
                for (k, v) in src {
                    dst.insert(k.clone(), v.clone());
                }
            }
            found = true;
            break;
        }
    }
    if !found {
        let mut entry = serde_json::json!({
            "bot_id": bot_id,
            "bot_username": "",
            "bot_name": "",
            "status": "online",
            "added_at": now(),
            "updated_at": now(),
        });
        if let (Some(dst), Some(src)) = (entry.as_object_mut(), bot_data.as_object()) {
            for (k, v) in src {
                dst.insert(k.clone(), v.clone());
            }
        }
        pool.push(entry);
    }
    save_bot_pool(&pool);
    pool
}

/// Record a successfully booted env-supplied bot's REAL identity, so the pool
/// list shows `@username` instead of the placeholder name derived from its id
/// ("Bot 8990816622"). `get_bot_pool()` only fills that placeholder for an env
/// bot that has no on-disk entry yet, and this is what creates one.
pub fn remember_env_identity(bot_id: &str, username: &str, name: &str) {
    let id = bot_id.trim();
    if id.is_empty() {
        return;
    }
    add_pool_bot(serde_json::json!({
        "bot_id": id,
        "bot_username": username,
        "bot_name": if name.is_empty() { username } else { name },
        "status": "online",
        "source": "env",
        "is_env": true,
        "updated_at": now(),
    }));
}

/// Which bot becomes primary after a removal: one that holds a session file can
/// serve requests immediately, a bare pool row cannot.
///
/// Kept separate from [`remove_pool_bot()`] so the choice is testable without a
/// storage directory.
fn pick_replacement<'a>(
    pool: &'a [Value],
    has_session: impl Fn(&str) -> bool,
) -> Option<&'a Value> {
    pool.iter()
        .find(|b| {
            b.get("bot_id")
                .and_then(|v| v.as_str())
                .map(&has_session)
                .unwrap_or(false)
        })
        .or_else(|| pool.first())
}

/// Make `bot_id` the only entry flagged `is_active` in `bot_pool.json`.
///
/// [`get_bot_id()`] falls back to the first `is_active` row and the dashboard
/// renders its "Primary" badge from it, so two rows claiming to be active made
/// the primary depend on file order.
fn mark_only_active(bot_id: &str) {
    let mut pool = file_pool();
    let mut changed = false;
    for b in pool.iter_mut() {
        let is_target = b.get("bot_id").and_then(|v| v.as_str()) == Some(bot_id);
        if let Some(obj) = b.as_object_mut() {
            let was = obj.get("is_active").and_then(|v| v.as_bool()).unwrap_or(false);
            if was != is_target {
                obj.insert("is_active".to_string(), Value::Bool(is_target));
                changed = true;
            }
        }
    }
    if changed {
        save_bot_pool(&pool);
    }
}

/// Remove a bot from the pool.
///
/// Removing the PRIMARY bot must hand the primary role to another bot that can
/// actually log in, and removing the LAST bot must leave the instance with no
/// session at all — the dashboard turns that into the "enter a bot token" gate.
///
/// It used to promote `next.first()` unconditionally. When that entry had no
/// session file (a row that was added but never logged in, or whose session
/// directory had already been cleaned) `/api/session` answered
/// `has_session: false` while the pool still listed a bot, so the dashboard
/// skipped the token gate and fell into guest provisioning — the endless
/// "Provisioning guest bot..." spinner. Preferring a bot with a session file and
/// clearing the identity files with the last bot keeps both paths honest.
pub fn remove_pool_bot(bot_id: &str) -> Vec<Value> {
    let id = bot_id.trim();
    if id.is_empty() {
        return get_bot_pool();
    }
    // File pool only: an env-supplied bot has no file entry, and filtering the
    // merged view would persist the env entries into `bot_pool.json`.
    let next: Vec<Value> = file_pool()
        .into_iter()
        .filter(|b| b.get("bot_id").and_then(|v| v.as_str()) != Some(id))
        .collect();
    save_bot_pool(&next);
    clear_session_directory(&crate::telegram::session_dir(id));
    if next.is_empty() {
        let _ = fs::remove_file(bot_pool_path());
    }
    let active = get_bot_id();
    if active == id || active.is_empty() {
        // A bot that holds a session file can be used immediately; a bare pool
        // row cannot. Only fall back to the first row when nothing can log in.
        let replacement = pick_replacement(&next, crate::telegram::has_session_file);
        match replacement {
            Some(bot) => {
                let promoted = bot
                    .get("bot_id")
                    .and_then(|v| v.as_str())
                    .unwrap_or("")
                    .trim()
                    .to_string();
                save_session_meta(
                    &promoted,
                    bot.get("bot_username").and_then(|v| v.as_str()).unwrap_or(""),
                    bot.get("bot_name").and_then(|v| v.as_str()).unwrap_or(""),
                );
                mark_only_active(&promoted);
            }
            None => {
                // With `BOT_TOKENS` set the machine still has bots, so promote the
                // first env bot instead of leaving the instance with no active
                // session. Otherwise drop every identity file, including the
                // legacy `bot_id.txt` cache — leaving it behind let `get_bot_id()`
                // report the removed bot as the active one.
                match env_bot_tokens().first() {
                    Some(token) => {
                        let env_id = token.split(':').next().unwrap_or("").trim().to_string();
                        save_session_meta(&env_id, "", "");
                    }
                    None => {
                        clear_session_meta();
                        clear_session();
                        clear_bot_id();
                    }
                }
            }
        }
    }
    get_bot_pool()
}

/// Retire a bot the ORIGIN has declared dead.
///
/// A deleted bot is indistinguishable from a healthy one at login time: Telegram
/// still accepts `auth.ImportBotAuthorization`, the session file is written, and
/// `boot()` answers `Ok`, so `has_session_file()` / `pick_pool_bot()` / the
/// auto-provision "existing session" shortcut all treat it as usable. The first
/// thing that can tell is the origin's relay (`relay destination bot no longer
/// exists`), which is why the retire happens from the resolve path.
///
/// Removing it is the WHOLE recovery. Nothing is leased here on purpose: a pool
/// that still holds a bot is the operator's, and quietly adding a guest bot next
/// to it is how one dead token turned into a three-bot pool in the 2026-11-20
/// test (`/api/provision` answered "success" twice without ever removing the
/// dead row). When the last bot goes, the identity files are cleared by
/// [`remove_pool_bot()`], `/api/session` reports `has_session: false`, and only
/// then may a guest bot be leased.
pub fn mark_bot_dead(bot_id: &str, reason: &str) -> Vec<Value> {
    let id = bot_id.trim().to_string();
    if id.is_empty() {
        return get_bot_pool();
    }
    // Recorded for EVERY bot, including a `BOT_TOKENS` one: that token cannot be
    // removed from a running process, but it must stop being used. Every reader
    // that picks a bot consults this (see `pool_ready`, `pick_pool_bot`,
    // `auto_provision_guest` and the download candidate filter).
    let mut dead = dead_bots();
    if !dead.contains_key(&id) {
        dead.insert(
            id.clone(),
            serde_json::json!({"reason": reason, "at": now()}),
        );
        let _ = fs::write(dead_bots_path(), Value::Object(dead).to_string());
    }
    let was_active = get_bot_id() == id;
    // Always-on: this is the line that explains why a pool shrank, and it is the
    // only trace an operator gets for an env-supplied token.
    crate::log::stderr_log(
        "dead bot retired",
        Some(&serde_json::json!({
            "bot_id": id,
            "reason": reason,
            "was_active": was_active,
            "source": if env_token_for(&id).is_some() { "BOT_TOKENS" } else { "pool" },
            "fix": if env_token_for(&id).is_some() {
                "remove this token from BOT_TOKENS (or BOT_TOKEN) and restart the server"
            } else {
                "add a working bot token"
            },
        })),
    );
    // An env bot has no file row to delete; deleting it here would only hide it
    // until the next request re-added it from the environment. Its identity still
    // has to stop being "the active bot", or `/api/session` keeps reporting a
    // signed-in corpse and the app never provisions.
    if env_token_for(&id).is_some() {
        if was_active {
            clear_session_meta();
            clear_bot_id();
        }
        return get_bot_pool();
    }
    remove_pool_bot(&id)
}

pub fn filter_and_pick_pool_bot<'a>(
    pool: &'a [Value],
    ts: i64,
    has_session: impl Fn(&str) -> bool,
    idx: usize,
) -> Option<(&'a Value, usize)> {
    let valid: Vec<&Value> = pool
        .iter()
        .filter(|b| {
            let id = b.get("bot_id").and_then(|v| v.as_str()).unwrap_or("");
            if id.is_empty() {
                return false;
            }
            let cooldown = b.get("cooldown_until").and_then(|v| v.as_i64()).unwrap_or(0);
            if cooldown > ts {
                return false;
            }
            has_session(id)
        })
        .collect();
    if valid.is_empty() {
        return None;
    }
    let picked_idx = idx % valid.len();
    let next_idx = (idx + 1) % valid.len();
    Some((valid[picked_idx], next_idx))
}

pub fn pick_pool_bot() -> Option<Value> {
    let pool = get_bot_pool();
    let active = get_bot_id();
    let ts = now();
    let rr = storage_path("rr_bot_index.txt");
    let idx: usize = fs::read_to_string(&rr)
        .ok()
        .and_then(|t| t.trim().parse::<usize>().ok())
        .unwrap_or(0);

    if let Some((picked, next)) = filter_and_pick_pool_bot(
        &pool,
        ts,
        |id| !is_bot_dead(id) && crate::telegram::has_session_file(id),
        idx,
    ) {
        let _ = fs::write(&rr, next.to_string());
        return Some(picked.clone());
    }

    // The fallback used to hand back the active bot unconditionally, i.e. a bot
    // that has never logged in on this instance was returned as if it could
    // stream — and every caller then paid a login attempt for it. `filter_and_pick`
    // above already requires a session file; the fallback has to agree, or it
    // silently undoes the filter whenever the pool is empty or fully gated.
    if !active.is_empty() && crate::telegram::has_session_file(&active) {
        let meta = load_session_meta();
        return Some(serde_json::json!({
            "bot_id": active,
            "bot_username": meta.get("bot_username").and_then(|v| v.as_str()).unwrap_or(""),
            "bot_name": meta.get("bot_name").and_then(|v| v.as_str()).unwrap_or(""),
        }));
    }
    None
}

/// What the pool can ACTUALLY stream right now, not what its rows claim.
///
/// A `bot_pool` row says `"status": "online"` because that is what was written the
/// day the bot was added; it survives restarts and flood waits untouched, so
/// counting it always reports a fully healthy pool while playback fails. The two
/// tests that decide whether a stream can go through a bot are the ones
/// [`pick_pool_bot()`] applies: a session file on THIS instance, and no cooldown
/// left. Bounded by the pool size (20 bots = 20 stats + 20 cache reads), so it is
/// safe to call on a dashboard poll.
pub fn pool_health() -> Value {
    summarise_pool(
        &get_bot_pool(),
        now(),
        |id| !is_bot_dead(id) && crate::telegram::has_session_file(id),
        flood_remaining_for,
    )
}

/// Is every row of the pool retired? The only state in which a guest bot may be
/// leased next to an existing pool: nothing there can serve, and a `BOT_TOKENS`
/// row cannot be deleted from a running process.
fn pool_is_all_dead(pool: &[Value]) -> bool {
    !pool.is_empty()
        && pool.iter().all(|b| {
            let id = b.get("bot_id").and_then(|v| v.as_str()).unwrap_or("");
            !id.is_empty() && is_bot_dead(id)
        })
}

/// Pure core of [`pool_health`]: `has_session` and `flood_for` are injected so the
/// rules can be tested without a `storage/sessions/` tree or a cache.
pub fn summarise_pool(
    pool: &[Value],
    ts: i64,
    has_session: impl Fn(&str) -> bool,
    flood_for: impl Fn(&str) -> i64,
) -> Value {
    let active = get_bot_id();
    let mut total = 0usize;
    let mut ready = 0usize;
    let mut flooded = 0usize;
    let mut no_session = 0usize;
    let mut flood_seconds = 0i64;
    let mut active_ready = false;
    for b in pool {
        let id = b.get("bot_id").and_then(|v| v.as_str()).unwrap_or("");
        if id.is_empty() {
            continue;
        }
        total += 1;
        let cooldown = b.get("cooldown_until").and_then(|v| v.as_i64()).unwrap_or(0);
        let wait = flood_for(id).max(cooldown - ts).max(0);
        if wait > 0 {
            flooded += 1;
            flood_seconds = flood_seconds.max(wait);
        }
        let has = has_session(id);
        if !has {
            no_session += 1;
        }
        if has && wait == 0 {
            ready += 1;
            if !active.is_empty() && id == active {
                active_ready = true;
            }
        }
    }
    serde_json::json!({
        "total": total,
        "ready": ready,
        "flooded": flooded,
        "no_session": no_session,
        "flood_seconds": flood_seconds,
        "active_ready": active_ready,
    })
}

#[cfg(test)]
mod pool_health_tests {
    use super::*;

    /// The pool is healthiest-looking exactly when it is least useful: every row
    /// says "online", while two of the four cannot stream. Only `ready` may count.
    #[test]
    fn ready_counts_only_bots_that_can_stream_now() {
        let ts = 1_000;
        let pool = vec![
            serde_json::json!({"bot_id": "a", "status": "online", "cooldown_until": 0}),
            serde_json::json!({"bot_id": "b", "status": "online", "cooldown_until": 2_000}),
            serde_json::json!({"bot_id": "c", "status": "online", "cooldown_until": 0}),
            // A flood that lives in the cache rather than in the row.
            serde_json::json!({"bot_id": "d", "status": "online", "cooldown_until": 0}),
            // No id: not a bot, must not pad the total either.
            serde_json::json!({"bot_id": "", "status": "online"}),
        ];
        let h = summarise_pool(
            &pool,
            ts,
            |id| id != "c", // "c" has no session file on this instance
            |id| if id == "d" { 300 } else { 0 },
        );
        assert_eq!(h["total"], 4);
        assert_eq!(h["ready"], 1, "only 'a' has a session and no wait");
        assert_eq!(h["flooded"], 2, "'b' by cooldown_until, 'd' by the cache");
        assert_eq!(h["no_session"], 1);
        assert_eq!(h["flood_seconds"], 1_000, "cooldown 2000 - now 1000 beats the 300");
    }

    /// An empty pool is all zeros, never a panic or a fabricated 1/1.
    #[test]
    fn an_empty_pool_reports_zeroes() {
        let h = summarise_pool(&[], 1_000, |_| true, |_| 0);
        assert_eq!(h["total"], 0);
        assert_eq!(h["ready"], 0);
        assert_eq!(h["active_ready"], false);
    }
}

/// Exactly ONE guest bot is leased per instance — no more, and there is **no
/// knob** to raise it.
///
/// Every guest bot is a lease from the origin's shared pool
/// (`provision-session`, `<20` provisions per bot, 300 candidates ≈ 6 000
/// leases total). A per-instance multiplier would therefore let anyone drain that
/// budget just by scaling out or by setting an environment variable, so the limit
/// is a constant rather than a setting.
///
/// A user who wants a bigger pool adds **their own bots** — `BOT_TOKENS` in the
/// environment, or the dashboard's Bot Pool UI — which costs the origin nothing.
/// Their bots count towards this same one-bot check, so adding one means no guest
/// is leased at all.
pub const GUEST_BOTS_PER_INSTANCE: usize = 1;

/* ── login flood guard ───────────────────────────────────────────────────── */

/// When Telegram rate-limited us, and until when — kept in the server's own cache
/// (`storage/cache.redb`, see [`crate::cache`]), not in a file of its own.
///
/// Telegram answers `auth.importBotAuthorization` with `420 FLOOD_WAIT` after too
/// many logins, and **every further attempt re-arms the wait**. A public addon is
/// the worst case for that: a client that retries (a player reopening a stream,
/// a dozen viewers at once) turns one throttle into a permanent lockout.
/// Measured on this deployment: 6 bots x 5 dynos logging in on one restart
/// produced `FLOOD_WAIT (value: 455..961)` and every subsequent
/// `/api/download` answered 403 for ~15 minutes.
///
/// The entry's TTL is the wait itself, so it expires by construction and nothing
/// has to clean it up.
const FLOOD_NS: &str = "telegram_flood";
const FLOOD_KEY: &str = "global";

/// The recorded wait for ONE bot token (0 = none / expired).
///
/// The wait is PER TOKEN, not per instance. Measured 2026-10-26 against the six
/// `BOT_TOKENS` bots, one `POST /api/botlogin` each:
///
/// ```text
/// 8990816622  FLOOD_WAIT (value: 1365)      8749344367  logged in, 376 ms
/// 8622165803  FLOOD_WAIT (value: 1369)      8469916399  logged in, 398 ms
/// 8848916386  FLOOD_WAIT (value: 1379)
/// 8773958156  FLOOD_WAIT (value: 1381)
/// ```
///
/// Four separate counters, each shortening on its own, while two bots signed in
/// immediately. A single global flag therefore took two healthy bots offline to
/// punish four, and — worse — refused logins that would have worked, turning a
/// partial outage into a total one.
pub fn flood_remaining_for(bot_id: &str) -> i64 {
    let id = bot_id.trim();
    if id.is_empty() {
        return flood_remaining();
    }
    crate::cache::get(FLOOD_NS, &format!("bot:{}", id))
        .and_then(|v| v.get("until").and_then(|u| u.as_i64()))
        .map(|until| (until - now()).max(0))
        .unwrap_or(0)
}

/// Record a `FLOOD_WAIT` against ONE bot token. Returns the seconds recorded.
pub fn note_flood_for(bot_id: &str, error: &str) -> i64 {
    let id = bot_id.trim();
    if id.is_empty() {
        return note_flood(error);
    }
    let secs = parse_flood_seconds(error);
    if secs <= 0 {
        return 0;
    }
    note_flood_seconds(id, secs, error)
}

/// Record a flood wait whose seconds are ALREADY KNOWN — a `GramErr.flood_wait`
/// — instead of parsing them back out of a message.
///
/// MEASURED 2026-11-09 from the live log: `upload.getFile` answered `FLOOD_WAIT
/// (420)` on bots whose LOGIN was perfectly healthy, and nothing recorded it —
/// only the sign-in path called `note_flood_for`. So `usable()` kept offering
/// those bots, every resolve picked them again, the payload bound them, and the
/// fleet answered `429 RATE_LIMITED` to BitChord, VLC, Chrome and libmpv alike
/// (21 refusals in 20 seconds) — which is what "the app will not play lossless"
/// looks like from the client side.
///
/// Recording it here makes the flood behave like the login flood it already is:
/// that bot is skipped for the duration, the next resolve picks a healthy one,
/// and the client's own retry lands somewhere that works.
pub fn note_flood_seconds(bot_id: &str, secs: i64, why: &str) -> i64 {
    let id = bot_id.trim();
    if id.is_empty() || secs <= 0 {
        return 0;
    }
    if secs <= flood_remaining_for(id) {
        return secs;
    }
    let body = serde_json::json!({
        "until": now() + secs,
        "seconds": secs,
        "recorded_at": now(),
        "bot_id": id,
        "error": why,
    });
    crate::cache::put(FLOOD_NS, &format!("bot:{}", id), &body, secs, secs);
    log("telegram flood wait recorded (per bot)", &body);
    secs
}

/// Seconds of a flood wait quoted inside an error string (0 = not a flood).
pub fn flood_seconds_in(text: &str) -> i64 {
    parse_flood_seconds(text)
}

/// Seconds left on the recorded ID-LESS wait (0 = nothing / expired).
///
/// This is the fallback record for a failure that carries NO bot identity to key
/// on ([`note_flood_for()`] with an empty id). Every known bot — including a
/// leased guest, whose token names its bot — uses [`flood_remaining_for()`]. The
/// guest lease deliberately does NOT read this record: a fresh lease is another
/// bot, so one bot's wait cannot gate it.
pub fn flood_remaining() -> i64 {
    crate::cache::get(FLOOD_NS, FLOOD_KEY)
        .and_then(|v| v.get("until").and_then(|u| u.as_i64()))
        .map(|until| (until - now()).max(0))
        .unwrap_or(0)
}

/// The Telegram error text that produced the recorded wait, verbatim.
///
/// Kept so a refused login can quote Telegram instead of inventing its own
/// wording — "FLOOD_WAIT ... (value: 460)" is what an operator can act on.
pub fn flood_last_error() -> String {
    crate::cache::get(FLOOD_NS, FLOOD_KEY)
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(|s| s.to_string()))
        .unwrap_or_default()
}

/// The Telegram error text recorded for ONE bot, verbatim (same record
/// [`flood_remaining_for()`] reads). Used when a refused login has to quote
/// Telegram instead of this code's own wording.
fn flood_last_error_for(bot_id: &str) -> String {
    let id = bot_id.trim();
    if id.is_empty() {
        return flood_last_error();
    }
    crate::cache::get(FLOOD_NS, &format!("bot:{}", id))
        .and_then(|v| v.get("error").and_then(|e| e.as_str()).map(|s| s.to_string()))
        .unwrap_or_default()
}

/// Record a `FLOOD_WAIT` seen in a boot error when NO bot identity is known.
/// Returns the seconds recorded (0 when the error was not a flood wait). Never
/// shortens an existing wait. Prefer [`note_flood_for()`], which keys the record
/// to the bot Telegram actually refused.
pub fn note_flood(error: &str) -> i64 {
    let secs = parse_flood_seconds(error);
    if secs <= 0 {
        return 0;
    }
    if secs <= flood_remaining() {
        return secs;
    }
    let body = serde_json::json!({
        "until": now() + secs,
        "seconds": secs,
        "recorded_at": now(),
        "error": error,
    });
    crate::cache::put(FLOOD_NS, FLOOD_KEY, &body, secs, secs);
    log("telegram login flood wait recorded", &body);
    secs
}

/// `(value: 460)`, `value: 460`, `FLOOD_WAIT_460` — grammers/Telegram render the
/// wait in all three shapes.
fn parse_flood_seconds(error: &str) -> i64 {
    let lower = error.to_ascii_lowercase();
    if !lower.contains("flood_wait") && !lower.contains("flood wait") {
        return 0;
    }
    let digits_after = |needle: &str| -> i64 {
        if let Some(pos) = lower.find(needle) {
            let rest = &lower[pos + needle.len()..];
            let mut num = String::new();
            for ch in rest.chars() {
                if ch.is_ascii_digit() {
                    num.push(ch);
                } else if !num.is_empty() {
                    break;
                } else if ch != '_' && ch != ' ' && ch != ':' && ch != '(' {
                    break;
                }
            }
            num.parse::<i64>().unwrap_or(0)
        } else {
            0
        }
    };
    let mut secs = digits_after("value:");
    if secs == 0 {
        secs = digits_after("flood_wait_");
    }
    if secs == 0 {
        // Last resort: the first number after the FLOOD_WAIT marker.
        if let Some(pos) = lower.find("flood_wait") {
            let rest = &lower[pos..];
            let num: String = rest
                .chars()
                .skip_while(|c| !c.is_ascii_digit())
                .take_while(|c| c.is_ascii_digit())
                .collect();
            secs = num.parse::<i64>().unwrap_or(0);
        }
    }
    if secs > 0 {
        secs.min(86_400)
    } else {
        0
    }
}

/* ── guest provisioning ──────────────────────────────────────────────────── */

fn provision_lock_path() -> PathBuf {
    storage_path("guest_provision.lock")
}

fn provision_heartbeat_path() -> PathBuf {
    storage_path("guest_provision.heartbeat")
}

/// Is `pid` a process that still exists?
///
/// The provision lock is a FILE, so a holder that is killed (Android restarts the
/// service, the watchdog fires, the user swipes the app away) can never remove it.
/// The recorded pid is the only durable proof of liveness on one machine, and it
/// is what separates "someone is provisioning right now" from "someone was
/// provisioning when the process died".
///
/// Linux and Android expose the process table at `/proc`. **macOS and the BSDs do
/// not**, and the old unconditional `/proc/<pid>` read answered `false` there for
/// every pid — so on a Mac a live provision always looked dead, and the macOS CI
/// legs failed `a live holder must be respected` while every other platform
/// passed. `kill -0` asks the kernel the same question portably.
pub(crate) fn pid_still_running(pid: i64) -> bool {
    // PID **1** is a legitimate holder in a container: the platform (Render,
    // Heroku, Docker) runs the server AS pid 1, so rejecting `<= 1` made every
    // lock written there permanently unreadable — see `lock_owner_pid`.
    if pid < 1 {
        return false;
    }
    #[cfg(windows)]
    {
        crate::tunnel::win_pid_alive(pid)
    }
    #[cfg(any(target_os = "linux", target_os = "android"))]
    {
        std::path::Path::new(&format!("/proc/{pid}")).exists()
    }
    #[cfg(all(unix, not(any(target_os = "linux", target_os = "android"))))]
    {
        // Exit status 0 = the pid exists and we may signal it. A pid owned by
        // another user answers EPERM, which reads as "gone"; the lock lives in our
        // own storage dir and is written by our own process, so that cannot happen
        // for a real holder.
        std::process::Command::new("kill")
            .arg("-0")
            .arg(pid.to_string())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .map(|s| s.success())
            .unwrap_or(false)
    }
    #[cfg(not(any(windows, unix)))]
    {
        true
    }
}

/// The pid recorded in the lock file, when it looks sane.
///
/// `>= 1`, not `> 1`. In a container the server IS pid 1, and the old filter
/// threw that pid away: `lock_owner_pid` answered `None`, `acquire()` read
/// `dead_owner = false`, and the only way out was the 300 s age fallback. That
/// is the Render report (2026-11-03) — `reclaimed guest_provision.lock
/// {"dead_owner":false,"pid":0,"too_old":true}` every five minutes, with
/// `/api/provision` answering "Connecting guest bot in progress" in between, so
/// the instance never provisioned.
fn lock_owner_pid(path: &Path) -> Option<i64> {
    let text = fs::read_to_string(path).ok()?;
    let first = text.split_whitespace().next()?;
    first.parse::<i64>().ok().filter(|p| *p >= 1)
}

/// `fd_is_guest_provision_in_progress()`: a dead holder or a >300s lock is reclaimed.
pub fn is_guest_provision_in_progress() -> bool {
    is_guest_provision_in_progress_at(&provision_lock_path())
}

/// The same check against an explicit lock file.
///
/// The path is a parameter because the real file lives under `storage/`, which the
/// rest of the test suite also touches — including any spawned provision, whose
/// `ProvisionLock::drop` DELETES it. A test asserting on the shared path is
/// therefore asserting on whatever the suite did a moment later.
fn is_guest_provision_in_progress_at(file: &Path) -> bool {
    if fs::metadata(file).is_err() {
        return false;
    }
    let age = crate::storage::mtime_secs(file).map(|m| now() - m).unwrap_or(0);
    // Measured on a CPH2581: the engine was restarted at 06:54:03 with a provision
    // in flight, so its lock file survived with nobody to drop it. Every play then
    // answered `NO_SESSION` for seven minutes, each attempt first waiting 30 s on
    // this lock, until the 300 s age fallback finally fired at 07:01:27. A dead
    // owner is reclaimed on the FIRST check instead.
    if let Some(owner) = lock_owner_pid(file) {
        if !pid_still_running(owner) {
            log(
                "reclaimed guest_provision.lock from a dead process",
                &serde_json::json!({"pid": owner, "age": age}),
            );
            let _ = fs::remove_file(file);
            return false;
        }
    }
    if age > 300 {
        log("reclaimed stale guest_provision.lock", &serde_json::json!({"age": age}));
        let _ = fs::remove_file(file);
        return false;
    }
    if let Ok(hb) = fs::read_to_string(file.with_file_name("guest_provision.heartbeat")) {
        if let Ok(v) = hb.trim().parse::<i64>() {
            if now() - v < 30 {
                return true;
            }
        }
    }
    age < 120
}

struct ProvisionLock;

impl ProvisionLock {
    async fn acquire(wait_ms: u64) -> Option<ProvisionLock> {
        let file = provision_lock_path();
        let start = std::time::Instant::now();
        loop {
            match fs::OpenOptions::new().write(true).create_new(true).open(&file) {
                Ok(mut f) => {
                    // Our own pid: the next process to look at this file can tell a
                    // live holder from a killed one.
                    let _ = f.write_all(std::process::id().to_string().as_bytes());
                    let _ = fs::write(provision_heartbeat_path(), now().to_string());
                    return Some(ProvisionLock);
                }
                Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                    let dead_owner = lock_owner_pid(&file)
                        .map(|p| !pid_still_running(p))
                        .unwrap_or(false);
                    let too_old = crate::storage::mtime_secs(&file)
                        .map(|m| now() - m > 300)
                        .unwrap_or(false);
                    if dead_owner || too_old {
                        let owner = lock_owner_pid(&file).unwrap_or(0);
                        log(
                            "reclaimed guest_provision.lock",
                            &serde_json::json!({"pid": owner, "dead_owner": dead_owner, "too_old": too_old}),
                        );
                        let _ = fs::remove_file(&file);
                        continue;
                    }
                    if start.elapsed().as_millis() as u64 > wait_ms {
                        // Recorded because "Connecting guest bot in progress"
                        // reached the user for five minutes at a time with no
                        // evidence of WHO held the lock (Render, 2026-11-03).
                        log(
                            "guest_provision.lock still held, giving up",
                            &serde_json::json!({
                                "waited_ms": start.elapsed().as_millis() as u64,
                                "owner_pid": lock_owner_pid(&file),
                                "age_secs": crate::storage::mtime_secs(&file)
                                    .map(|m| now() - m)
                                    .unwrap_or(-1),
                            }),
                        );
                        return None;
                    }
                    // Deliberately NO heartbeat write here. A waiter refreshing the
                    // holder's heartbeat is what kept a dead lock looking alive for
                    // the whole age window.
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                Err(_) => return None,
            }
        }
    }
}

impl Drop for ProvisionLock {
    fn drop(&mut self) {
        let _ = fs::remove_file(provision_lock_path());
        let _ = fs::remove_file(provision_heartbeat_path());
    }
}

pub struct ClockProbe {
    pub ok: bool,
    pub offset: i64,
    pub server_time: i64,
    pub local_time: i64,
    pub error: Option<String>,
}

fn parse_http_date(raw: &str) -> Option<i64> {
    // RFC 7231 IMF-fixdate: "Mon, 20 Oct 2026 00:32:39 GMT" — the FIRST token
    // is the weekday, so it must be skipped (reading parts[0] as the day made
    // every probe report "clock probe unreachable").
    let mut parts: Vec<&str> = raw.split_whitespace().collect();
    if parts.len() >= 6 && parts[0].ends_with(',') {
        parts.remove(0);
    }
    let parts = parts;
    if parts.len() < 5 {
        return None;
    }
    let day: i64 = parts[0].parse().ok()?;
    let month = match parts[1] {
        "Jan" => 1,
        "Feb" => 2,
        "Mar" => 3,
        "Apr" => 4,
        "May" => 5,
        "Jun" => 6,
        "Jul" => 7,
        "Aug" => 8,
        "Sep" => 9,
        "Oct" => 10,
        "Nov" => 11,
        "Dec" => 12,
        _ => return None,
    };
    let year: i64 = parts[2].parse().ok()?;
    let time: Vec<&str> = parts[3].split(':').collect();
    if time.len() != 3 {
        return None;
    }
    let hh: i64 = time[0].parse().ok()?;
    let mm: i64 = time[1].parse().ok()?;
    let ss: i64 = time[2].parse().ok()?;
    Some(days_from_civil(year, month, day) * 86400 + hh * 3600 + mm * 60 + ss)
}

fn days_from_civil(y: i64, m: i64, d: i64) -> i64 {
    let y = if m <= 2 { y - 1 } else { y };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = if m > 2 { m - 3 } else { m + 9 };
    let doy = (153 * mp + 2) / 5 + d - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    era * 146097 + doe - 719468
}

fn date_of(resp: &reqwest::Response) -> Option<i64> {
    let date = resp.headers().get(reqwest::header::DATE)?;
    parse_http_date(date.to_str().ok()?)
}

/// `fd_measure_clock_offset()`: `Date` header vs local time.
pub async fn measure_clock_offset() -> ClockProbe {
    let local = now();
    for url in ["https://pencarimovie.com/", "https://core.telegram.org/"] {
        // HEAD is cheap, but some edges answer it without a Date header, so a
        // GET is tried before giving up on the host.
        for use_head in [true, false] {
            let resp = {
                let c = crate::httpc::client();
                let req = if use_head { c.head(url) } else { c.get(url) };
                req.timeout(Duration::from_secs(4)).send().await
            };
            if let Ok(resp) = resp {
                if let Some(server) = date_of(&resp) {
                    return ClockProbe {
                        ok: true,
                        // PHP: `offset = $localTime - $serverTime` — POSITIVE
                        // means the local clock is AHEAD. Subtracting the other
                        // way round flips the "ahead of"/"behind" wording of
                        // clock_skew_message(), and a device 40 s BEHIND was
                        // told it was ahead — the one fact the user cannot
                        // check for themselves. Pinned by a unit test.
                        offset: now() - server,
                        server_time: server,
                        local_time: now(),
                        error: None,
                    };
                }
            }
        }
    }
    ClockProbe {
        ok: false,
        offset: 0,
        server_time: 0,
        local_time: local,
        error: Some("clock probe unreachable".to_string()),
    }
}

pub fn clock_skew_message(offset_seconds: i64) -> String {
    let off = offset_seconds.abs();
    let mins = off / 60;
    let secs = off % 60;
    let human = if mins > 0 {
        format!("{}m {}s", mins, secs)
    } else {
        format!("{}s", secs)
    };
    // offset is `local - server` (PHP), so positive = local is ahead.
    let dir = if offset_seconds > 0 { "ahead of" } else { "behind" };
    format!("Your clock is {} {} Telegram's server time.", human, dir)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The sign convention is PHP's (`local - server`) and it drives the only
    /// user-facing sentence here, so it is worth pinning: getting it backwards
    /// tells a fast clock it is slow.
    #[test]
    fn clock_skew_message_says_ahead_for_a_fast_clock() {
        assert!(clock_skew_message(40).contains("40s ahead of"));
        assert!(clock_skew_message(-40).contains("40s behind"));
        assert!(clock_skew_message(72).contains("1m 12s ahead of"));
        assert_eq!(
            clock_skew_message(-432),
            "Your clock is 7m 12s behind Telegram's server time."
        );
    }

    /// The guest-bot limit is a constant, not a setting: raising it must stay a
    /// code change, so nobody can farm the origin's provisioning from a config var.
    #[test]
    fn one_guest_bot_per_instance_is_a_constant() {
        assert_eq!(GUEST_BOTS_PER_INSTANCE, 1);
    }

    /// Eight parts of one body can carry the same `dest_dead` verdict, and only
    /// the first may lease a bot: a second lease is how one deactivated bot turns
    /// into a Telegram `FLOOD_WAIT`. The claim is per BOT id, and its guard
    /// releases it even when the re-enrol fails.
    #[test]
    fn only_one_heal_can_claim_a_deactivated_bot_at_a_time() {
        let bot = "heal-claim-test-a";
        let first = claim_lane_heal(bot).expect("the first verdict claims the heal");
        assert!(
            claim_lane_heal(bot).is_none(),
            "a second verdict for the same bot must not lease another one"
        );
        let other = claim_lane_heal("heal-claim-test-b")
            .expect("a different bot is a different heal, even mid-flight");
        drop(first);
        assert!(
            claim_lane_heal(bot).is_some(),
            "the claim is released with its guard"
        );
        drop(other);
    }

    /// A 500 is Telegram's internal error, not a verdict on the bot. Reporting it
    /// as a failed lease quarantines a HEALTHY bot for 24 h at the origin, which
    /// is how one broken method emptied the pool on 2026-11-24.
    #[test]
    fn a_telegram_500_never_retires_the_lease() {
        assert!(is_transient_login_error(
            "bot sign-in failed: request error: rpc error 500: RPC_CALL_FAIL caused by auth.importBotAuthorization"
        ));
        assert!(is_transient_login_error(
            "Telegram did not answer the session check within 20s: this host cannot reach a Telegram datacentre"
        ));
        assert!(is_transient_login_error("ecONNREFUSED connecting to 149.154.167.41:443"));
    }

    /// The documented 400s ARE verdicts on the token, so those still retire it:
    /// a dead token handed to every guest is the other half of the bug.
    #[test]
    fn a_refused_token_still_retires_the_lease() {
        assert!(!is_transient_login_error(
            "bot sign-in failed: request error: rpc error 400: ACCESS_TOKEN_INVALID caused by auth.importBotAuthorization"
        ));
        assert!(!is_transient_login_error(
            "bot sign-in failed: request error: rpc error 400: ACCESS_TOKEN_EXPIRED caused by auth.importBotAuthorization"
        ));
        assert!(!is_transient_login_error(""));
    }

    /// Removing the primary must hand the role to a bot that can log in.
    /// Picking the first row regardless is what sent the dashboard into the
    /// endless "Provisioning guest bot..." spinner: `/api/session` answered
    /// `has_session: false` while the pool still listed a bot, so the token gate
    /// was skipped and guest provisioning took over.
    #[test]
    fn removal_promotes_a_bot_that_can_actually_log_in() {
        let pool = vec![
            serde_json::json!({"bot_id": "333", "bot_name": "never logged in"}),
            serde_json::json!({"bot_id": "222", "bot_name": "ready"}),
        ];
        let picked = pick_replacement(&pool, |id| id == "222").expect("a replacement");
        assert_eq!(picked["bot_id"], "222");

        // Nothing can log in: fall back to the first row, and the UI gates.
        let picked = pick_replacement(&pool, |_| false).expect("a replacement");
        assert_eq!(picked["bot_id"], "333");

        // An empty pool has no replacement at all.
        assert!(pick_replacement(&[], |_| true).is_none());

        // A row without a bot_id is never picked as the primary.
        let junk = vec![
            serde_json::json!({"bot_name": "no id"}),
            serde_json::json!({"bot_id": "444"}),
        ];
        assert_eq!(pick_replacement(&junk, |_| true).unwrap()["bot_id"], "444");
    }

    /// Telegram renders the login wait in several shapes, and a missed parse means
    /// the guard does nothing while the addon keeps re-arming the throttle.
    #[test]
    fn flood_wait_is_parsed_from_every_shape() {
        assert_eq!(
            parse_flood_seconds(
                "bot sign-in failed: request error: rpc error 420: FLOOD_WAIT caused by \
                 auth.importBotAuthorization (value: 460)"
            ),
            460
        );
        assert_eq!(parse_flood_seconds("FLOOD_WAIT_120"), 120);
        assert_eq!(parse_flood_seconds("rpc error 420: FLOOD_WAIT 45"), 45);
        assert_eq!(parse_flood_seconds("bot sign-in failed: invalid token"), 0);
        assert_eq!(parse_flood_seconds(""), 0);
    }

    /// Both flood tests below read and write the ONE instance-wide key, and
    /// `cargo test` runs test functions on parallel threads of a single process.
    /// The 30 s wait that `a_recorded_flood_wait_blocks_the_next_login` records
    /// was therefore exactly what `flood_remaining()` returned while the test
    /// below asserted 0 (`left: 30, right: 0`) — a shared-state race, not a
    /// behaviour bug, because the cache is per-process global. Serialize the two
    /// and start each from a clean `telegram_flood` namespace.
    static FLOOD_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn flood_test_guard() -> std::sync::MutexGuard<'static, ()> {
        // A panicking sibling poisons the lock; the cache is disposable, so take
        // the inner guard rather than cascading one failure into both tests.
        let guard = FLOOD_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        crate::cache::clear(Some(FLOOD_NS));
        guard
    }

    /// The recorded wait must actually gate the next login — that is the whole
    /// point of the guard (a public addon otherwise retries itself into a lockout).
    /// The wait is PER TOKEN. Measured against the six `BOT_TOKENS` bots: four
    /// answered `FLOOD_WAIT (value: 1365/1369/1379/1381)` while two signed in in
    /// under 400 ms. Recording one bot's wait globally took the healthy bots
    /// offline with the sick ones and refused logins that would have worked.
    #[test]
    fn a_flood_wait_belongs_to_one_bot_only() {
        let _guard = flood_test_guard();
        let secs = note_flood_for(
            "bot_a",
            "bot sign-in failed: request error: rpc error 420: FLOOD_WAIT caused by \
             auth.importBotAuthorization (value: 1365)",
        );
        assert_eq!(secs, 1365);
        assert!(flood_remaining_for("bot_a") > 0, "the refused bot waits");
        assert_eq!(flood_remaining_for("bot_b"), 0, "another token is unaffected");
        assert_eq!(flood_remaining(), 0, "a named bot must not arm the guest gate");
    }

    #[test]
    fn a_recorded_flood_wait_blocks_the_next_login() {
        let _guard = flood_test_guard();
        assert_eq!(flood_remaining(), 0);
        let secs = note_flood(
            "rpc error 420: FLOOD_WAIT caused by auth.importBotAuthorization (value: 30)",
        );
        assert_eq!(secs, 30);
        assert!(flood_remaining() > 0, "a recorded wait must gate the next login");
        assert!(flood_remaining() <= 30);
    }

    /// A FLOOD_WAIT belongs to ONE bot and every guest lease is another bot, so a
    /// flooded attempt must not end the call — only the per-call budget stops it.
    /// This is the 2026-11-25 report: one bot waited while every guest attempt was
    /// refused before it started, even though the next lease would have signed in.
    #[test]
    fn a_flooded_attempt_does_not_stop_the_next_one() {
        assert!(
            should_try_next_attempt(1, GUEST_LOGIN_ATTEMPTS, true),
            "the second lease is a different bot and must be attempted"
        );
        assert!(should_try_next_attempt(2, 3, true));
        assert!(
            !should_try_next_attempt(3, 3, true),
            "the third attempt is the budget, not the wait"
        );
        assert!(
            !should_try_next_attempt(0, 3, false),
            "a non-flood failure is not retried by this decision"
        );
        assert_eq!(GUEST_LOGIN_ATTEMPTS, 3, "the retry budget is a constant");
    }

    /// A lease that comes back with the SAME token cannot be attempted again: the
    /// wait is per bot, so that login is refused before Telegram is reached.
    #[test]
    fn a_token_already_tried_is_not_reused() {
        let tried = vec!["8582733572:AAfirst".to_string()];
        assert!(token_already_tried(&tried, "8582733572:AAfirst"));
        assert!(
            !token_already_tried(&tried, "8990816622:AAsecond"),
            "a different bot is a fresh attempt"
        );
        assert!(!token_already_tried(&[], "8582733572:AAfirst"));
        assert!(
            !token_already_tried(&tried, ""),
            "an empty token is handled by the missing-token branch, not here"
        );
    }

    /// The refusal must quote Telegram, not this code's own wording, and it must
    /// read the record of the bot that refused — never the id-less one.
    #[test]
    fn the_flood_refusal_quotes_the_refused_bot() {
        let _guard = flood_test_guard();
        note_flood_for(
            "bot_quote_probe",
            "bot sign-in failed: request error: rpc error 420: FLOOD_WAIT caused by \
             auth.importBotAuthorization (value: 900)",
        );
        let said = flood_last_error_for("bot_quote_probe");
        assert!(said.contains("FLOOD_WAIT"), "quote Telegram, not our wording: {said}");
        assert!(said.contains("value: 900"));
        assert_eq!(
            flood_last_error_for("bot_not_refused"),
            "",
            "a different bot's record must not be quoted"
        );
    }

    /// Each lock test drives its OWN file under the temp dir.
    ///
    /// `storage/guest_provision.lock` is process-global: the runtime writes it, and
    /// any `ProvisionLock` a spawned provision holds DELETES it on drop, so a test
    /// asserting on the shared path races the whole suite. That is the 2026-10-31
    /// CI failure — `a live holder must be respected`, with the server's own log
    /// showing it had reclaimed pid 2147483646, a pid the live test never wrote.
    /// Serialising the two tests was not enough; the file has to be private.
    fn lock_test_path(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!(
            "pm-provision-lock-{name}-{}",
            std::process::id()
        ));
        let _ = fs::create_dir_all(&dir);
        dir.join("guest_provision.lock")
    }

    /// A lock left by a process that is GONE must be reclaimed on the first look.
    ///
    /// Measured on a CPH2581: the engine was restarted with a provision in flight,
    /// the lock file outlived the process that owned it, and every play answered
    /// `NO_SESSION` for seven minutes (each attempt waiting 30 s on the lock first)
    /// until the 300 s age fallback fired.
    #[test]
    fn a_lock_from_a_dead_process_is_reclaimed_at_once() {
        let path = lock_test_path("dead");
        let _ = fs::remove_file(&path);
        // A pid no process can have, so `pid_still_running` answers false on every OS.
        fs::write(&path, "2147483646").unwrap();
        assert!(
            !is_guest_provision_in_progress_at(&path),
            "a dead holder must not count as a provision in progress"
        );
        assert!(!path.exists(), "the dead lock must be removed");
    }

    /// The other half: a LIVE holder is still respected, or two logins would run.
    #[test]
    fn a_lock_from_a_live_process_counts_as_in_progress() {
        let path = lock_test_path("live");
        let _ = fs::remove_file(&path);
        fs::write(&path, std::process::id().to_string()).unwrap();
        assert!(
            is_guest_provision_in_progress_at(&path),
            "a live holder must be respected"
        );
        let _ = fs::remove_file(&path);
    }

    /// A container runs the server as PID 1, so a lock written there must be
    /// readable.
    ///
    /// The old `filter(|p| *p > 1)` threw that pid away, `acquire()` then read
    /// `dead_owner = false`, and the 300 s age fallback was the only escape —
    /// exactly the Render report (2026-11-03): `reclaimed guest_provision.lock
    /// {"dead_owner":false,"pid":0,"too_old":true}` every five minutes while
    /// every play answered "Connecting guest bot in progress".
    #[test]
    fn a_pid_of_one_is_a_readable_holder() {
        let path = lock_test_path("pid1");
        let _ = fs::remove_file(&path);
        fs::write(&path, "1").unwrap();
        assert_eq!(
            lock_owner_pid(&path),
            Some(1),
            "PID 1 (the container entrypoint) is a legitimate lock holder"
        );
        let _ = fs::remove_file(&path);
    }

    /// `BOT_TOKENS` is the only bot state every instance of a scaled-out deploy
    /// shares, so the parsing has to survive whatever an operator pastes into a
    /// PaaS config var: commas, spaces, newlines, duplicates, and the usual
    /// accidental junk.
    #[test]
    fn bot_token_list_parses_every_separator_and_dedupes() {
        let mut out = Vec::new();
        parse_token_list(
            "111:AAA, 222:BBB\n333:CCC\t111:AAA  ,\n  ;444:DDD",
            &mut out,
        );
        assert_eq!(out, vec!["111:AAA", "222:BBB", "333:CCC", "444:DDD"]);

        // A word without the `id:secret` colon is not a credential.
        let mut out = Vec::new();
        parse_token_list("BOT_TOKEN 555:EEE notatoken", &mut out);
        assert_eq!(out, vec!["555:EEE"]);

        let mut out = Vec::new();
        parse_token_list("", &mut out);
        assert!(out.is_empty());
    }

    #[test]
    fn round_robin_spreads_across_valid_pool_bots() {
        let pool = vec![
            serde_json::json!({"bot_id": "111", "cooldown_until": 0}),
            serde_json::json!({"bot_id": "222", "cooldown_until": 0}),
            serde_json::json!({"bot_id": "333", "cooldown_until": 0}),
        ];
        let has_session = |_id: &str| true;
        let ts = 1000;

        let (first, next1) = filter_and_pick_pool_bot(&pool, ts, has_session, 0).unwrap();
        assert_eq!(first["bot_id"], "111");
        assert_eq!(next1, 1);

        let (second, next2) = filter_and_pick_pool_bot(&pool, ts, has_session, next1).unwrap();
        assert_eq!(second["bot_id"], "222");
        assert_eq!(next2, 2);

        let (third, next3) = filter_and_pick_pool_bot(&pool, ts, has_session, next2).unwrap();
        assert_eq!(third["bot_id"], "333");
        assert_eq!(next3, 0);

        // Wraps back to first bot
        let (fourth, next4) = filter_and_pick_pool_bot(&pool, ts, has_session, next3).unwrap();
        assert_eq!(fourth["bot_id"], "111");
        assert_eq!(next4, 1);
    }

    #[test]
    fn round_robin_skips_cooldown_and_sessionless_bots() {
        let ts = 1000;
        let pool = vec![
            serde_json::json!({"bot_id": "111", "cooldown_until": 2000}), // on cooldown (2000 > 1000)
            serde_json::json!({"bot_id": "222", "cooldown_until": 0}),    // valid
            serde_json::json!({"bot_id": "333", "cooldown_until": 0}),    // has no session
            serde_json::json!({"bot_id": "444", "cooldown_until": 0}),    // valid
        ];
        let has_session = |id: &str| id != "333";

        let (first, next1) = filter_and_pick_pool_bot(&pool, ts, has_session, 0).unwrap();
        assert_eq!(first["bot_id"], "222");
        assert_eq!(next1, 1);

        let (second, next2) = filter_and_pick_pool_bot(&pool, ts, has_session, next1).unwrap();
        assert_eq!(second["bot_id"], "444");
        assert_eq!(next2, 0);

        // Wraps between 222 and 444 only
        let (third, next3) = filter_and_pick_pool_bot(&pool, ts, has_session, next2).unwrap();
        assert_eq!(third["bot_id"], "222");
        assert_eq!(next3, 1);
    }

}

pub fn is_clock_or_authkey_error(message: &str) -> bool {
    let s = message.to_ascii_lowercase();
    if s.is_empty() {
        return false;
    }
    if s.contains("session is busy") || s.contains("lock") || s.contains("econnrefused") {
        return false;
    }
    s.contains("auth_key")
        || s.contains("new_nonce_hash")
        || s.contains("msg_id too")
        || s.contains("message id")
        || s.contains("time delta")
        || s.contains("clock")
        || s.contains("sync your date")
}

/// Is this login failure TELEGRAM'S fault rather than this bot's?
///
/// `report_failed_lease` retires a bot at the origin for 24 h, so it may only be
/// sent when the answer was a verdict ON THE TOKEN. A 500 is not one: Telegram
/// defines `RPC_CALL_FAIL` as "an internal server error occurred", and
/// `auth.importBotAuthorization` documents exactly four possible errors, all 400
/// (`ACCESS_TOKEN_INVALID`, `ACCESS_TOKEN_EXPIRED`, `API_ID_INVALID`,
/// `API_ID_PUBLISHED_FLOOD`).
///
/// MEASURED 2026-11-24: a bot created in BotFather minutes earlier answered 500
/// for BOTH credential pairs, from two hosts, through two libraries, while every
/// established session kept authorizing normally. Each of those 500s was reported
/// as a failed lease, so a healthy bot was quarantined for a day per attempt and
/// the pool drained itself while Telegram was the broken part.
pub fn is_transient_login_error(error: &str) -> bool {
    let s = error.to_ascii_lowercase();
    if s.is_empty() {
        return false;
    }
    // A flood wait has its own branch; it is temporary too.
    s.contains("rpc error 500")
        || s.contains("rpc_call_fail")
        || s.contains("api_call_error")
        || s.contains("internal issues")
        || s.contains("did not answer")
        || s.contains("timed out")
        || s.contains("timeout")
        || s.contains("connection")
        || s.contains("connect ")
        || s.contains("econnrefused")
        || s.contains("network is unreachable")
        || s.contains("cannot reach")
}

pub fn friendly_login_error(message: &str) -> String {
    if is_clock_or_authkey_error(message) {
        return "Your device clock is out of sync with Telegram.\nEnable 'Set time automatically' (Automatic date and time / NTP) in your device Settings, then restart the PencariMovie Server.".to_string();
    }
    message.to_string()
}

pub fn find_orphan_session_bot_id() -> String {
    let dir = storage_path("sessions");
    if let Ok(entries) = fs::read_dir(&dir) {
        for e in entries.flatten() {
            let name = e.file_name().to_string_lossy().to_string();
            if crate::telegram::has_session_file(&name)
                && crate::lanes::registry()
                    .and_then(|r| r.lane_for_bot(&name))
                    .is_none()
            {
                return name;
            }
        }
    }
    String::new()
}

pub fn clear_session_directory(dir: &std::path::Path) {
    let _ = fs::remove_dir_all(dir);
}

pub fn clear_session() {
    let _ = fs::remove_dir_all(storage_path("sessions"));
    // Legacy PHP (MadelineProto) session directory, if this install ever had one.
    let _ = fs::remove_dir_all(storage_path("session.madeline"));
    crate::telegram::disconnect_all();
}

pub struct ProvisionResult {
    pub bot_id: String,
    pub bot_username: String,
    pub bot_name: String,
    pub error: Option<String>,
}

impl ProvisionResult {
    pub fn error(msg: impl Into<String>) -> Self {
        Self {
            bot_id: String::new(),
            bot_username: String::new(),
            bot_name: String::new(),
            error: Some(msg.into()),
        }
    }
}

/// PHP truthiness for a JSON scalar (`"ok": 1` counts as true).
pub fn truthy(v: Option<&Value>) -> bool {
    match v {
        Some(Value::Bool(b)) => *b,
        Some(Value::Number(n)) => n.as_i64().unwrap_or(0) != 0 || n.as_f64().unwrap_or(0.0) != 0.0,
        Some(Value::String(s)) => !s.is_empty() && s != "0" && s != "false",
        Some(Value::Array(a)) => !a.is_empty(),
        Some(Value::Object(o)) => !o.is_empty(),
        Some(Value::Null) | None => false,
    }
}

fn random_suffix() -> String {
    let mut buf = [0u8; 8];
    rand::rng().fill_bytes(&mut buf);
    hex::encode(buf)
}

/// `fd_auto_provision_guest()` (backend.php:976): same order of checks, same
/// error strings, same "try twice" loop — but the login is this stack's own.
pub async fn auto_provision_guest(
    tg: &crate::telegram::TelegramPool,
) -> Result<ProvisionResult, ProvisionResult> {
    // ── NO instance-wide login gate ───────────────────────────────────────
    // A `420 FLOOD_WAIT` on `auth.importBotAuthorization` belongs to ONE bot.
    // Measured live: a flooded bot sat in its wait while a DIFFERENT token signed
    // in immediately. Every guest attempt below leases a fresh token from the
    // origin, which is a different bot — so another bot's wait must never stop
    // this call, and the attempt runs.
    //
    // The wait is recorded where the identity is known (`lease_guest_bot()` ->
    // `note_flood_for()`), and `TelegramPool::boot()` still refuses to re-login
    // a bot that already has a wait, so nothing here re-arms a throttle. Only a
    // failure with no bot id at all falls back to the id-less record.
    //
    // The error shape that used to be returned here is now produced when every
    // attempt in one call was flooded (see `lease_guest_bot`), quoting Telegram.

    // ── clock pre-check ───────────────────────────────────────────────────
    let clock = measure_clock_offset().await;
    if clock.ok && clock.offset.abs() > 30 {
        log(
            "auto provision aborted: clock skew too large",
            &serde_json::json!({"offset_seconds": clock.offset}),
        );
        let human = clock_skew_message(clock.offset);
        return Err(ProvisionResult::error(format!(
            "Device clock out of sync!\n{}\n\nEnable 'Set time automatically' (Automatic date and time / NTP) in your device Settings, then restart the PencariMovie Server.",
            human
        )));
    }

    // ── existing session ──────────────────────────────────────────────────
    // An env-supplied BOT_TOKEN is the operator's fixed bot. Do not let a guest
    // session left on the dyno take precedence over it.
    let existing = if env_bot_tokens().is_empty() {
        get_bot_id()
    } else {
        String::new()
    };
    if !existing.is_empty() && !is_bot_dead(&existing) && crate::telegram::has_session_file(&existing) {
        let meta = load_session_meta();
        match tg.boot(&existing, None).await {
            Ok(_) => {
                return Ok(ProvisionResult {
                    bot_id: existing,
                    bot_username: meta.get("bot_username").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    bot_name: meta.get("bot_name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    error: None,
                })
            }
            Err(e) => {
                if is_clock_or_authkey_error(&e) {
                    return Err(ProvisionResult::error(friendly_login_error(&e)));
                }
                log(
                    "existing session boot failed",
                    &serde_json::json!({"bot_id": existing, "error": e}),
                );
            }
        }
    }

    // 3 s, not 30. A real provision takes seconds, and the old 30 s wait was paid by
    // EVERY play attempt while a stale lock existed: measured on a CPH2581, eight
    // attempts in seven minutes, each blocked for 30 s before the 503. A caller that
    // cannot get the lock in 3 s is told "in progress" and retries, which is cheap.
    let _lock = match ProvisionLock::acquire(3_000).await {
        Some(l) => l,
        None => {
            // A provision that finished while we waited is a SUCCESS: answer with the
            // session instead of "in progress".
            let done = get_bot_id();
            if !done.is_empty() && crate::telegram::has_session_file(&done) {
                let meta = load_session_meta();
                return Ok(ProvisionResult {
                    bot_id: done,
                    bot_username: meta.get("bot_username").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    bot_name: meta.get("bot_name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    error: None,
                });
            }
            log(
                "auto provision skipped: another provision is currently in progress",
                &serde_json::json!({}),
            );
            return Err(ProvisionResult::error(
                "Connecting guest bot in progress. Please refresh or try again in a few seconds.",
            ));
        }
    };

    // Re-check after acquiring the lock (another worker may have finished).
    let recheck = get_bot_id();
    if !recheck.is_empty() && !is_bot_dead(&recheck) && crate::telegram::has_session_file(&recheck) {
        let meta = load_session_meta();
        if tg.boot(&recheck, None).await.is_ok() {
            return Ok(ProvisionResult {
                bot_id: recheck,
                bot_username: meta.get("bot_username").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                bot_name: meta.get("bot_name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                error: None,
            });
        }
    }

    // Orphan session, INSIDE the lock and AFTER the re-check.
    //
    // A login writes `storage/sessions/<bot_id>/` and persists `bot_id` a moment
    // later, so the check must run while nothing else is provisioning. Holding the
    // lock first does that (the re-check above already serves the "another worker
    // just finished" case).
    //
    // This used to REFUSE service: "A previous login did not finish. Please restart
    // the PencariMovie Server and try again." A restart could never honour that,
    // because nothing on the boot path removes the directory. Measured on a
    // CPH2581: `sessions/8582733572` survived an engine restart and every provision
    // answered 500 for as long as it existed, which is the "auto provision not
    // working" report. A session file with no `bot_id` is a COMPLETED login whose
    // bookkeeping was lost, so ADOPT it first: it is a working bot and costs no
    // origin provision. Only a session that will not boot is discarded, and then a
    // fresh lease follows in the same call.
    if env_bot_tokens().is_empty() && existing.is_empty() && get_bot_id().is_empty() {
        let orphan = find_orphan_session_bot_id();
        if !orphan.is_empty() {
            match tg.boot(&orphan, None).await {
                Ok(entry) => {
                    save_session_meta(
                        &entry.identity.id,
                        &entry.identity.username,
                        &entry.identity.first_name,
                    );
                    log(
                        "adopted an orphan session instead of refusing to provision",
                        &serde_json::json!({"bot_id": entry.identity.id}),
                    );
                    return Ok(ProvisionResult {
                        bot_id: entry.identity.id.clone(),
                        bot_username: entry.identity.username.clone(),
                        bot_name: entry.identity.first_name.clone(),
                        error: None,
                    });
                }
                Err(e) => {
                    log(
                        "discarding an orphan session that will not boot",
                        &serde_json::json!({"bot_id": orphan, "error": e}),
                    );
                    clear_session_directory(&storage_path(&format!("sessions/{}", orphan)));
                }
            }
        }
    }

    // Env-supplied tokens win when present (container / multi-instance installs).
    // Every token is tried in order: on a PaaS each instance must be able to log
    // in pool bots it did not add itself, and one expired token must not take the
    // whole pool down.
    let mut env_err: Option<String> = None;
    // Every bot id this instance is configured with, so the block below can tell
    // "this token is bad" from "Telegram is rate-limiting the whole fleet".
    let mut env_ids: Vec<String> = Vec::new();
    for token in env_bot_tokens() {
        let id_part = token.split(':').next().unwrap_or("").trim().to_string();
        let target = if !id_part.is_empty() && id_part.chars().all(|c| c.is_ascii_digit()) {
            id_part
        } else {
            format!("env_{}", random_suffix())
        };
        env_ids.push(target.clone());
        // A retired env token is not retried: every attempt costs an
        // `auth.ImportBotAuthorization`, and on a deleted bot it can only fail.
        // `clear_bot_dead()` un-retires it the moment it signs in again.
        if is_bot_dead(&target) {
            log(
                "env bot token skipped - retired as dead",
                &serde_json::json!({"bot_id": target}),
            );
            env_err.get_or_insert_with(|| format!("bot {}: retired as dead by the origin", target));
            continue;
        }
        match tg.boot(&target, Some(&token)).await {
            Ok(entry) => {
                remember_env_identity(&entry.identity.id, &entry.identity.username, &entry.identity.first_name);
                save_session_meta(&entry.identity.id, &entry.identity.username, &entry.identity.first_name);
                let meta = load_session_meta();
                return Ok(ProvisionResult {
                    bot_id: meta.get("bot_id").and_then(|v| v.as_str()).unwrap_or(&entry.identity.id).to_string(),
                    bot_username: meta.get("bot_username").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    bot_name: meta.get("bot_name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                    error: None,
                });
            }
            Err(e) => {
                // Per token, and then KEEP GOING: the wait belongs to this token
                // alone (see `flood_remaining_for`), so the next token may sign in
                // fine — measured, 2 of 6 did while 4 were waiting. Stopping the
                // loop here is what turned a partial outage into a total one.
                let secs = note_flood_for(&target, &e);
                log(
                    "env bot token failed to boot",
                    &serde_json::json!({"bot_id": target, "error": e, "flood_secs": secs}),
                );
                env_err = Some(format!("bot {}: {}", target, e));
            }
        }
    }

    // An operator that supplies `BOT_TOKENS` has already said which bots this
    // instance may use; never lease a GUEST bot on top of that.
    //
    // On a PaaS this is not a nicety: `storage/` is per-instance and ephemeral, so
    // every restart/scale event would lease another guest bot, and each lease is a
    // fresh `auth.ImportBotAuthorization` — the measured shape of the 55-minute
    // lockout (10 dynos x 7 env bots logging in at boot). A deploy with tokens
    // either signs one of them in or reports why it could not.
    //
    // UNLESS THE REASON IS A RATE LIMIT.
    //
    // That refusal is right for a bad token and wrong for a flood wait, and the
    // difference is not academic — MEASURED 2026-11-09 on the live fleet, after a
    // deploy that restarted five dynos at once:
    //
    //   env bot token failed to boot {"bot_id":"8469916399","error":"bot sign-in
    //     paused: Telegram rate limit for this bot for another 684s (FLOOD_WAIT)"}
    //   guest bot lease skipped: BOT_TOKENS supplies the pool {"env_bots":6, ...}
    //
    // Six bots, all waiting on Telegram, no guest lease allowed: the instance had
    // ZERO usable bots and every stream stopped — music and video alike, because
    // both need a logged-in bot before a single byte moves. Refusing a *temporary*
    // condition with a permanent answer is the bug; the guest pool exists exactly
    // for this, and one lease is one call to the origin's own pool rather than six
    // logins, so it cannot repeat the storm it is there to survive.
    let all_rate_limited = !env_ids.is_empty()
        && env_ids.iter().all(|id| flood_remaining_for(id) > 0);
    // A token the ORIGIN has retired is the same kind of permanent-looking,
    // actually-operator-fixable state: the process cannot edit `BOT_TOKENS`, so
    // the only thing that keeps the install serving is a lease. `mark_bot_dead()`
    // records it in `dead_bots.json`, so this is not a guess.
    let all_env_dead = !env_ids.is_empty() && env_ids.iter().all(|id| is_bot_dead(id));
    if all_rate_limited {
        log(
            "every BOT_TOKENS bot is rate-limited - leasing a guest bot instead",
            &serde_json::json!({
                "bots": env_ids.len(),
                "wait_s": env_ids.iter().map(|id| flood_remaining_for(id)).max().unwrap_or(0),
            }),
        );
    }
    if all_env_dead {
        crate::log::stderr_log(
            "every BOT_TOKENS bot is dead - leasing a guest bot to stay up",
            Some(&serde_json::json!({
                "bots": env_ids.len(),
                "fix": "replace the BOT_TOKENS entries with live tokens and restart",
            })),
        );
    }
    if !env_bot_tokens().is_empty() && !all_rate_limited && !all_env_dead {
        let env_bots = env_bot_tokens().len();
        log(
            "guest bot lease skipped: BOT_TOKENS supplies the pool",
            &serde_json::json!({"env_bots": env_bots, "pool_error": env_err.clone()}),
        );
        return Err(ProvisionResult::error(match env_err {
            Some(env) => format!("Bot sign-in failed: {env}"),
            None => "No configured bot is signed in.".to_string(),
        }));
    }

    // The origin keeps its own pool of bots and hands out the least-used one on
    // every `provision-session` call, so leasing is also how a multi-instance
    // deploy builds a pool without anyone handling tokens — see
    // `ensure_pool_size()`.
    //
    // NOT while a bot that can actually serve is on file. A dead bot is removed
    // from the pool rather than replaced: leasing here is what appended a second
    // (and third) bot beside the dead one on 2026-11-20, all reported as "success".
    let pool = get_bot_pool();
    if let Some(bot) = pool_ready().first() {
        let id = bot.get("bot_id").and_then(|v| v.as_str()).unwrap_or("").to_string();
        if !id.is_empty() {
            save_session_meta(
                &id,
                bot.get("bot_username").and_then(|v| v.as_str()).unwrap_or(""),
                bot.get("bot_name").and_then(|v| v.as_str()).unwrap_or(""),
            );
            log(
                "provision satisfied from the existing pool - no guest lease",
                &serde_json::json!({"bot_id": id, "pool": pool.len()}),
            );
            let meta = load_session_meta();
            return Ok(ProvisionResult {
                bot_id: id,
                bot_username: meta.get("bot_username").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                bot_name: meta.get("bot_name").and_then(|v| v.as_str()).unwrap_or("").to_string(),
                error: None,
            });
        }
    }
    // Rows without a local session cannot serve. They used to block guest
    // provisioning here (and again in lease_guest_bot_with), leaving a node
    // stuck with "no signed-in bot" even though it had no usable session.
    // A usable row was already returned by pool_ready() above, so reaching
    // this point means any remaining rows are stale and may be shipped over
    // by a fresh lease.
    if !pool.is_empty() && !pool_is_all_dead(&pool) {
        log(
            "guest lease allowed - pool rows have no signed-in session",
            &serde_json::json!({"pool": pool.len()}),
        );
    }

    match lease_guest_bot(tg).await {
        Ok(res) => {
            save_session_meta(&res.bot_id, &res.bot_username, &res.bot_name);
            log(
                "guest bot provisioned",
                &serde_json::json!({"bot_id": res.bot_id, "username": res.bot_username}),
            );
            Ok(res)
        }
        Err(e) => Err(ProvisionResult::error(match env_err {
            // Report BOTH sides: the origin lease failure and why the pool bots
            // could not be used (usually a Telegram FLOOD_WAIT).
            Some(env) => format!("{} (pool bots: {})", e, env),
            None => e,
        })),
    }
}

/// Sign in ONE api_id lane's bot.
///
/// A lane's bot is deliberately NOT written to `bot_pool.json`: that file is the
/// candidate list for the DEFAULT lane, and a bot signed in on another api_id
/// cannot use the default lane's `file_reference` (it answers 410). The binding
/// lives in `api_ids.json` (`bot_id`), which also survives a restart.
///
/// Costs one origin lease when the lane has no usable session, which is why the
/// caller runs this detached and per lane.
fn lane_provision_gate() -> &'static tokio::sync::Semaphore {
    static GATE: std::sync::OnceLock<tokio::sync::Semaphore> = std::sync::OnceLock::new();
    GATE.get_or_init(|| tokio::sync::Semaphore::new(1))
}

static PROVISION_COOLDOWN_UNTIL: std::sync::atomic::AtomicI64 =
    std::sync::atomic::AtomicI64::new(0);

fn provision_cooldown_remaining() -> i64 {
    (PROVISION_COOLDOWN_UNTIL.load(std::sync::atomic::Ordering::Relaxed) - crate::storage::now())
        .max(0)
}

pub async fn provision_lane(
    lane: &std::sync::Arc<crate::lanes::Lane>,
) -> Result<ProvisionResult, String> {
    // Every lane lease is a `provision-session` request plus a Telegram login.
    // With 21 lanes on Windows, firing them in parallel hit the origin's rate
    // limit (HTTP 429) and left most lanes without a bot. Serialize them.
    let _permit = lane_provision_gate()
        .acquire()
        .await
        .map_err(|_| "lane provision gate closed".to_string())?;
    let cooldown = provision_cooldown_remaining();
    if cooldown > 0 {
        return Err(format!(
            "provision-session rate limited; retry in {}s",
            cooldown
        ));
    }
    let stored = lane.bot_id();
    if !stored.is_empty() && !is_bot_dead(&stored) && crate::telegram::has_session_file(&stored) {
        match lane.pool.boot(&stored, None).await {
            Ok(entry) => {
                let id = if entry.identity.id.is_empty() {
                    stored
                } else {
                    entry.identity.id.clone()
                };
                lane.set_bot_id(&id);
                crate::lanes::set_lane_bot_identity(
                    lane.api_id,
                    &id,
                    &entry.identity.username,
                    &entry.identity.first_name,
                );
                if let Some(reg) = crate::lanes::registry() {
                    reg.register_bot(&id, lane);
                }
                return Ok(ProvisionResult {
                    bot_id: id,
                    bot_username: entry.identity.username.clone(),
                    bot_name: entry.identity.first_name.clone(),
                    error: None,
                });
            }
            Err(e) => log(
                "lane bot could not resume its stored session",
                &serde_json::json!({"api_id": lane.api_id, "bot_id": stored, "error": e}),
            ),
        }
    }
    let res = lease_guest_bot_with(&lane.pool, true).await?;
    let id = res.bot_id.trim().to_string();
    if id.is_empty() {
        return Err("the origin leased a bot with no id".to_string());
    }
    // Two lanes sharing a bot is two clients on ONE session file and one
    // api_id — the exact shape lanes must not have.
    if id == get_bot_id() {
        return Err(format!(
            "the origin leased the default lane's bot ({}) to a second api_id",
            id
        ));
    }
    lane.set_bot_id(&id);
    crate::lanes::set_lane_bot_identity(
        lane.api_id,
        &id,
        &res.bot_username,
        &res.bot_name,
    );
    if let Some(reg) = crate::lanes::registry() {
        reg.register_bot(&id, lane);
    }
    log(
        "lane bot ready",
        &serde_json::json!({"api_id": lane.api_id, "bot_id": id}),
    );
    Ok(ProvisionResult {
        bot_id: id,
        ..res
    })
}

/* ── auto-heal: the origin deactivated a lane's bot ──────────────────────── */

/// One in-flight heal per BOT id.
///
/// Eight parts of one body can carry the same `dest_dead` verdict, and every one
/// of them reaches [`heal_lane_after_dead_bot`]. Without this claim the first
/// verdict would lease a bot and the other seven would lease seven more — the
/// exact provisioning storm that arms a Telegram `FLOOD_WAIT`. Keyed by bot id
/// (not api_id) so a lane that loses a SECOND bot while the first heal is still
/// running is still healed.
fn lane_heals_in_flight() -> &'static std::sync::Mutex<std::collections::HashSet<String>> {
    static SET: std::sync::OnceLock<std::sync::Mutex<std::collections::HashSet<String>>> =
        std::sync::OnceLock::new();
    SET.get_or_init(|| std::sync::Mutex::new(std::collections::HashSet::new()))
}

/// Holds one heal's claim. `Drop` releases it, including on a panic, so a failed
/// re-enrol can never wedge the bot id against every future attempt.
struct LaneHealClaim(String);

impl Drop for LaneHealClaim {
    fn drop(&mut self) {
        if let Ok(mut set) = lane_heals_in_flight().lock() {
            set.remove(&self.0);
        }
    }
}

fn claim_lane_heal(bot_id: &str) -> Option<LaneHealClaim> {
    let mut set = lane_heals_in_flight().lock().ok()?;
    if !set.insert(bot_id.to_string()) {
        return None;
    }
    Some(LaneHealClaim(bot_id.to_string()))
}

/// Per-api-id backoff for automatic lane re-enrolment. The origin can hand out
/// another bot that is also deactivated immediately; without this, every fresh
/// `dest_dead` verdict leases a new bot in a tight loop.
fn lane_heal_backoff() -> &'static std::sync::Mutex<std::collections::HashMap<i32, (u32, std::time::Instant)>> {
    static MAP: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<i32, (u32, std::time::Instant)>>,
    > = std::sync::OnceLock::new();
    MAP.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

fn lane_heal_wait(api_id: i32) -> Result<(), u64> {
    let now = std::time::Instant::now();
    let mut map = match lane_heal_backoff().lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let entry = map.entry(api_id).or_insert((0, now));
    if now < entry.1 {
        return Err((entry.1 - now).as_secs().max(1));
    }
    if now.duration_since(entry.1).as_secs() > 3600 {
        entry.0 = 0;
    }
    entry.0 = entry.0.saturating_add(1).min(6);
    let delay = (15u64 << (entry.0 - 1).min(4)).min(300);
    entry.1 = now + std::time::Duration::from_secs(delay);
    Ok(())
}

/// Periodic safety net for lanes that lost their session outside a traffic
/// verdict. The boot retry loop is bounded and a no_session lane never receives
/// a download failure, so without this watchdog it stays stranded until restart.
pub async fn reprovision_missing_lanes() {
    let Some(reg) = crate::lanes::registry() else {
        return;
    };
    let default = reg.default_lane();
    for lane in reg.lanes() {
        if !matches!(lane.state(), "no_session" | "no_bot") {
            continue;
        }
        if lane_heal_wait(lane.api_id).is_err() {
            continue;
        }
        let is_default = std::sync::Arc::ptr_eq(&lane, &default);
        tokio::spawn(async move {
            let result = if is_default {
                auto_provision_guest(&lane.pool)
                    .await
                    .map_err(|e| e.error.unwrap_or_else(|| "auto provision failed".to_string()))
            } else {
                provision_lane(&lane).await
            };
            match result {
                Ok(res) => {
                    if is_default && !res.bot_id.trim().is_empty() {
                        let id = res.bot_id.trim().to_string();
                        lane.set_bot_id(&id);
                        crate::lanes::set_lane_bot_identity(
                            lane.api_id,
                            &id,
                            &res.bot_username,
                            &res.bot_name,
                        );
                        if let Some(reg) = crate::lanes::registry() {
                            reg.register_bot(&id, &lane);
                        }
                    }
                    log(
                        "lane watchdog provisioned a bot",
                        &serde_json::json!({
                            "api_id": lane.api_id,
                            "bot_id": res.bot_id,
                            "username": res.bot_username,
                        }),
                    );
                }
                Err(e) => log(
                    "lane watchdog provision failed",
                    &serde_json::json!({"api_id": lane.api_id, "error": e}),
                ),
            }
        });
    }
}

/// AUTO-HEAL: an api_id lane is bound to a bot the origin just deactivated.
///
/// A lane's bot lives in `api_ids.json` (`bot_id`) and deliberately NOT in
/// `bot_pool.json`, so [`mark_bot_dead()`] alone left the lane PINNED to an id
/// whose session had just been deleted: `Lane::usable()` answered no, the lane was
/// dropped from every body, and nothing re-leased it until the process restarted.
/// The origin's own instruction is `"action":"reenroll"`, so the binding is reset
/// and the lane is re-enrolled here.
///
/// Detached on purpose: a re-enrol is an origin lease plus a Telegram login, and
/// this verdict arrives on a resolve the caller is waiting on.
///
/// Returns `true` when the bot belongs to a lane and the heal was scheduled (or
/// already running), `false` for anything else — a pool bot needs no help here,
/// because `mark_bot_dead()` removed its row and `auto_provision_guest()` leases a
/// replacement on the next request.
pub fn heal_lane_after_dead_bot(bot_id: &str, reason: &str) -> bool {
    // Owned: the heal is spawned, so nothing here may borrow the caller's string.
    let id = bot_id.trim().to_string();
    if id.is_empty() {
        return false;
    }
    let Some(reg) = crate::lanes::registry() else {
        return false;
    };
    let Some(lane) = reg.lane_for_bot(&id) else {
        return false;
    };
    // A heal that already installed a replacement must not be undone by a verdict
    // that names the bot it replaced.
    if lane.bot_id() != id {
        return false;
    }
    let Some(claim) = claim_lane_heal(&id) else {
        return true;
    };
    if let Err(wait_s) = lane_heal_wait(lane.api_id) {
        log(
            "lane auto-heal held back",
            &serde_json::json!({
                "api_id": lane.api_id,
                "bot_id": id,
                "retry_in_s": wait_s,
            }),
        );
        return true;
    }
    let is_default = std::sync::Arc::ptr_eq(&lane, &reg.default_lane());
    // Stop routing parts to it NOW, not when the lease lands: an empty lane is
    // already excluded by `has_bot()`. `cool_for(0)` is how the dashboard gets the
    // reason without also keeping the lane idle after it is healed.
    lane.set_bot_id("");
    lane.stats.cool_for(0, reason);
    let Ok(handle) = tokio::runtime::Handle::try_current() else {
        log(
            "lane auto-heal skipped: no async runtime",
            &serde_json::json!({"api_id": lane.api_id, "bot_id": id}),
        );
        return false;
    };
    log(
        "lane bot retired by the origin - re-enrolling on its api_id",
        &serde_json::json!({
            "api_id": lane.api_id,
            "bot_id": id,
            "reason": reason,
            "via": if is_default { "auto_provision_guest" } else { "provision_lane" },
        }),
    );
    handle.spawn(async move {
        let _claim = claim;
        // Drop the dead session too: `mark_bot_dead()` already removed a pool row's
        // directory, but a lane id was never on that path, and a leftover session
        // file would keep `has_session_file()` (and the continuous-session seed)
        // treating the corpse as usable.
        lane.pool.evict(&id).await;
        clear_session_directory(&crate::telegram::session_dir(&id));
        // A LANE leases its own bot. The INSTALL's own lane must go through
        // `auto_provision_guest()`, which prefers the operator's pool and refuses
        // to lease a guest bot beside one that can still serve — a lane lease
        // deliberately skips that guard, so using it here would add a guest bot
        // next to a healthy pool.
        let result = if is_default {
            auto_provision_guest(&lane.pool)
                .await
                .map_err(|e| e.error.unwrap_or_else(|| "auto provision failed".to_string()))
        } else {
            provision_lane(&lane).await
        };
        match result {
            Ok(res) => {
                // `provision_lane()` binds the lane itself; `auto_provision_guest()`
                // does not, so the rebind happens here for both.
                let new_id = res.bot_id.trim().to_string();
                if !new_id.is_empty() {
                    lane.set_bot_id(&new_id);
                    crate::lanes::set_lane_bot_identity(
                        lane.api_id,
                        &new_id,
                        &res.bot_username,
                        &res.bot_name,
                    );
                    if let Some(reg) = crate::lanes::registry() {
                        reg.register_bot(&new_id, &lane);
                    }
                }
                crate::log::stderr_log(
                    "lane auto-healed after the origin deactivated its bot",
                    Some(&serde_json::json!({
                        "api_id": lane.api_id,
                        "old_bot_id": id,
                        "bot_id": new_id,
                        "username": res.bot_username,
                    })),
                );
            }
            // No retry loop on purpose: each attempt is a lease plus a login, and
            // a failed one is usually a flood or an empty origin pool. The next
            // verdict, the next `/api/download`, or the next boot retries it.
            Err(e) => crate::log::stderr_log(
                "lane auto-heal could not re-enrol a bot",
                Some(&serde_json::json!({
                    "api_id": lane.api_id,
                    "dead_bot_id": id,
                    "error": e,
                })),
            ),
        }
    });
    true
}

/// How many guest logins ONE call may attempt.
///
/// A lease is one bot token, so a `FLOOD_WAIT` on it says nothing about the
/// next lease — the origin hands out a different bot each time. The budget is
/// per call on purpose: a background loop would be the very retry storm that
/// arms a longer wait.
const GUEST_LOGIN_ATTEMPTS: u32 = 3;

/// Keep trying after a flood while attempts remain. A non-flood failure has its
/// own branch (transient = stop and quote Telegram, refused token = retire at
/// the origin and lease another), so it never asks this.
fn should_try_next_attempt(attempts: u32, max: u32, flooded: bool) -> bool {
    flooded && attempts < max
}

/// A token the origin already handed out in THIS call is not attempted again:
/// a flood is per bot, so the same bot can only fail the same way, and
/// `boot()` would refuse it from its per-bot record before Telegram is reached.
fn token_already_tried(tried: &[String], token: &str) -> bool {
    !token.is_empty() && tried.iter().any(|t| t == token)
}

/// One lease from the origin's bot pool: `GET /provision-session`, then log that
/// bot in here. Never touches `session_meta.json` — the caller decides which bot
/// becomes the active one (provisioning takes the first, `ensure_pool_size()`
/// keeps the bot that is already active).
async fn lease_guest_bot(tg: &crate::telegram::TelegramPool) -> Result<ProvisionResult, String> {
    lease_guest_bot_with(tg, false).await
}

/// [`lease_guest_bot()`], with `beside_pool` for an API LANE.
///
/// A lane needs its own bot even though the install's default lane already has a
/// working one — that is the whole point of a lane (a bot on another api_id).
/// The pool guard below exists to stop an install growing a second guest bot
/// beside the one it already owns, which is not what a lane lease is.
async fn lease_guest_bot_with(
    tg: &crate::telegram::TelegramPool,
    beside_pool: bool,
) -> Result<ProvisionResult, String> {
    // A POOL IS THE OPERATOR'S. Never lease next to one that can still serve.
    //
    // `/api/provision` used to lease whenever the *active* bot could not be
    // proven healthy, which on a dead bot meant "success" was reported for the
    // corpse and a fresh guest bot was appended beside it (measured 2026-11-20:
    // pool went 1 → 2 → 3 across three provisions, and the dead row stayed
    // active). A dead bot is REMOVED by `mark_bot_dead()`; a token is only leased
    // once nothing on file can serve — which includes the case where every
    // `BOT_TOKENS` entry is retired (that variable cannot be edited at runtime).
    if !beside_pool && !pool_ready().is_empty() {
        return Err(
            "The bot pool still has a usable bot, so no guest bot was leased. Remove the dead ones and add a working token."
                .to_string(),
        );
    }
    let mut last_error: Option<String> = None;
    // Every token this call has already attempted. A fresh lease is normally a
    // different bot; if the origin hands the same one back, skip it instead of
    // spending an attempt on a login that cannot succeed.
    let mut tried_tokens: Vec<String> = Vec::new();
    // How many logins were attempted, and how many of those Telegram refused
    // with a flood — "all attempts flooded" returns the rate-limit shape below.
    let mut login_failures: u32 = 0;
    let mut flood_failures: u32 = 0;
    let mut last_flooded_bot: Option<String> = None;
    // One keypair per install: the origin seals the bot token to it, so a
    // captured response (proxy log, CDN, another install) cannot be reused.
    let (provision_pk, provision_sk) = crate::credentials::provision_keypair();
    // The install's Ed25519 key: the origin mints a token bound to its
    // thumbprint, so a captured token cannot be used off this machine.
    let (sign_pk, _sign_sk) = crate::credentials::sign_keypair();
    let device_id = crate::diagnostics::get_device_id();
    let lease_headers = vec![
        ("X-PM-Pub".to_string(), STANDARD.encode(provision_pk)),
        ("X-PM-Sign-Pub".to_string(), crate::credentials::b64u(sign_pk)),
        ("X-PM-Device".to_string(), device_id.clone()),
    ];

    // Up to GUEST_LOGIN_ATTEMPTS different bots. A flooded or refused token ends
    // only ITS attempt: the next lease is another bot, so it gets its own login.
    for attempt in 0..GUEST_LOGIN_ATTEMPTS {
        if attempt > 0 {
            // A failed login already cost the origin a lease; do not hammer it.
            tokio::time::sleep(std::time::Duration::from_millis(250 * attempt as u64)).await;
        }
        let url = format!(
            "{}/provision-session?_nocache={}_{}",
            wp_api_base(),
            now(),
            (rand::random::<u32>() % 9000) + 1000
        );
        // 20s, not 6: the origin measured 10s on the first request after a PHP
        // reload (cold opcache). Timing out there made the client re-lease and
        // burn a provision for a request that was going to succeed.
        let (resp, status) = http_json_h_status_body(&url, &[], "GET", 20, &lease_headers).await;
        if status == 429 {
            let wait = resp
                .get("retry_after")
                .and_then(|v| v.as_i64())
                .unwrap_or(60)
                .clamp(15, 900);
            PROVISION_COOLDOWN_UNTIL.store(
                crate::storage::now() + wait,
                std::sync::atomic::Ordering::Relaxed,
            );
            log(
                "provision-session rate limited",
                &serde_json::json!({"retry_after": wait}),
            );
            last_error = Some(format!(
                "provision-session rate limited; retry in {}s",
                wait
            ));
            break;
        }
        // WordPress answers `"ok": 1` (a NUMBER) here, not `true`; `as_bool()`
        // alone silently rejected every valid provision response.
        let ok = truthy(resp.get("ok"));
        // Prefer the sealed token: when the origin sealed the credential for our
        // key it does not send the plaintext one at all.
        let token = match resp.get("sealed_token").and_then(|v| v.as_str()) {
            Some(sealed) if !sealed.is_empty() => {
                let raw = STANDARD.decode(sealed).unwrap_or_default();
                match crate::credentials::open_sealed_token(&raw, &provision_pk, &provision_sk) {
                    Some(t) => t.trim().to_string(),
                    None => {
                        log(
                            "sealed token did not open",
                            &serde_json::json!({"bot_id": resp.get("bot_id")}),
                        );
                        String::new()
                    }
                }
            }
            _ => resp
                .get("bot_token")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .trim()
                .to_string(),
        };
        if !ok || token.is_empty() {
            // Surface what the origin actually said. This used to be logged only,
            // so every failure reached the player as the useless
            // "Could not obtain guest bot session from server." — including
            // "No eligible guest bot available (<10 subscribers, <20 provisions)"
            // and a Cloudflare/WP error page, which need completely different
            // reactions. `message` is the plugin's own error text.
            let detail = resp
                .get("message")
                .and_then(|m| m.as_str())
                .map(|m| m.trim().to_string())
                .unwrap_or_default();
            // An EMPTY body is a request that never completed — `http_json_h`
            // answers `{}` for a transport failure — and it is NOT an origin saying
            // `ok:0`. Exercised on a session-less install (2026-11-02) against an
            // unreachable origin: the player was shown "unreachable" followed by
            // "Last error: provision-session returned ok=0", which sends the reader
            // looking for a refused lease that never happened.
            let silent = resp.as_object().map(|o| o.is_empty()).unwrap_or(true);
            last_error = Some(if silent {
                "provision-session did not answer (transport failure or empty body)".to_string()
            } else if detail.is_empty() {
                format!(
                    "provision-session returned {}",
                    if ok { "no bot_token" } else { "ok=0" }
                )
            } else {
                format!("provision-session: {}", detail)
            });
            log(
                "provision endpoint returned error or incomplete payload",
                &serde_json::json!({"resp": resp, "attempt": attempt + 1}),
            );
            continue;
        }
        if token_already_tried(&tried_tokens, &token) {
            // The origin handed back a bot this call already tried. Attempting
            // it again cannot succeed — a flood is per bot — so ask for another
            // lease instead of spending the attempt.
            log(
                "guest lease returned a bot already tried in this call; leasing another",
                &serde_json::json!({"attempt": attempt + 1, "tried": tried_tokens.len()}),
            );
            continue;
        }
        tried_tokens.push(token.clone());
        if let Some(secret) = resp.get("api_secret").and_then(|v| v.as_str()) {
            save_api_secret(secret);
        }
        // Kept so a refused login can be reported back against THIS lease.
        let ticket = resp
            .get("ticket")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim()
            .to_string();
        let target = match resp.get("bot_id") {
            Some(Value::String(s)) if !s.trim().is_empty() => s.trim().to_string(),
            Some(Value::Number(n)) => n.to_string(),
            // A bot token IS `"<bot id>:<secret>"`, so the id is known even when
            // the origin omits `bot_id`. Keying the session and any FLOOD_WAIT on
            // that id keeps one bot's wait off every other bot; a random `prov_`
            // placeholder would make the record unreachable and gap the wait.
            _ => {
                let id_part = token.split(':').next().unwrap_or("").trim();
                if !id_part.is_empty() && id_part.chars().all(|c| c.is_ascii_digit()) {
                    id_part.to_string()
                } else {
                    format!("prov_{}", random_suffix())
                }
            }
        };

        // Keep the bot-scoped ticket: it is what authorises /resolve-file(s)
        // now, so the site-wide api_secret never has to be used.
        if let Some(t) = resp.get("ticket").and_then(|v| v.as_str()) {
            crate::credentials::save_provision_ticket(
                t,
                resp.get("expires_at").and_then(|v| v.as_i64()).unwrap_or(0),
                &target,
            );
        }
        // Option A: the install-scoped token (60 min) beats both the ticket and
        // the api_secret — it is bound to our key and revocable on its own.
        if let Some(tok) = resp.get("auth_token").and_then(|v| v.as_str()) {
            crate::credentials::save_auth_token(
                tok,
                resp.get("auth_expires_at").and_then(|v| v.as_i64()).unwrap_or(0),
            );
            log(
                "install token stored",
                &serde_json::json!({
                    "install_id": resp.get("install_id"),
                    "expires_at": resp.get("auth_expires_at"),
                }),
            );
        }

        match tg.boot(&target, Some(&token)).await {
            Ok(entry) => {
                PROVISION_COOLDOWN_UNTIL.store(0, std::sync::atomic::Ordering::Relaxed);
                let real_id = if entry.identity.id.is_empty() {
                    target.clone()
                } else {
                    entry.identity.id.clone()
                };
                return Ok(ProvisionResult {
                    bot_id: real_id,
                    bot_username: entry.identity.username.clone(),
                    bot_name: entry.identity.first_name.clone(),
                    error: None,
                });
            }
            Err(e) => {
                // PER TOKEN, and then straight on to the NEXT lease. A FLOOD_WAIT
                // belongs to the one bot Telegram refused, so it must never end the
                // provision — and it must never arm a wait for a different bot.
                login_failures += 1;
                let recorded = note_flood_for(&target, &e);
                // `boot()` refuses a bot that ALREADY has a wait with its own paused
                // sentence ("... for another 1365s (FLOOD_WAIT)"), whose number sits
                // before the marker and so does not parse as a `value:`. The per-bot
                // record is the authority then — the id-less record never is.
                let flood_secs = if recorded > 0 {
                    recorded
                } else {
                    flood_remaining_for(&target)
                };
                log(
                    "auto provision login failed",
                    &serde_json::json!({
                        "error": e,
                        "bot_id": target,
                        "attempt": attempt + 1,
                        "flood_secs": flood_secs,
                    }),
                );
                last_error = Some(e.clone());
                if flood_secs > 0 {
                    flood_failures += 1;
                    last_flooded_bot = Some(target.clone());
                    // Quote the RAW Telegram text from the record: our own paused
                    // sentence puts the seconds before `(FLOOD_WAIT)`, so the
                    // callers' flood parser (`flood_seconds_in`) cannot number it.
                    let said = flood_last_error_for(&target);
                    if !said.is_empty() {
                        last_error = Some(said);
                    }
                    // Do NOT report this bot as failed at the origin: the wait is
                    // temporary, and retiring it would permanently remove a healthy
                    // bot from every guest's pool. Just lease a different one.
                    log(
                        "leased guest bot is flood-waited; leasing the next bot",
                        &serde_json::json!({
                            "bot_id": target,
                            "remaining_secs": flood_secs,
                            "attempt": attempt + 1,
                        }),
                    );
                    if should_try_next_attempt(attempt + 1, GUEST_LOGIN_ATTEMPTS, true) {
                        continue;
                    }
                    // The last attempt of this call is flooded too: report the
                    // wait below, quoting Telegram.
                    break;
                }
                if is_transient_login_error(&e) {
                    // Telegram is failing the LOGIN, not refusing this token.
                    // Retiring the bot would quarantine a healthy one for 24 h at
                    // the origin, and leasing another only repeats the same
                    // server-side failure, so stop and quote what Telegram said.
                    log(
                        "guest login failed on Telegram's side; lease not retired",
                        &serde_json::json!({
                            "bot_id": target,
                            "attempt": attempt + 1,
                            "error": &e,
                        }),
                    );
                    break;
                }
                if is_clock_or_authkey_error(&e) {
                    return Err(friendly_login_error(&e));
                }
                // Telegram refused this bot's token. Retire it at the origin so
                // the round-robin stops handing it to every other guest, then
                // loop and lease a different bot.
                crate::credentials::clear_provision_ticket();
                // The install token names a bot too; a refused login must not
                // leave it behind, so the next lease mints a fresh one.
                crate::credentials::clear_auth_token();
                report_failed_lease(&target, &ticket, &device_id, &e).await;
                continue;
            }
        }
    }
    // An unreachable origin is not a refused lease.
    //
    // When the request never completed at all, `http_json_h` answers `{}`, so the
    // attempt above recorded `provision-session returned ok=0` — the guest was told
    // the origin had REJECTED it while the real fault was the network, and that
    // string sent every investigation looking for a bad lease. The gate armed by
    // that same call knows the difference, and the dashboard renders `error` verbatim.
    if crate::httpc::wp_origin_down_secs() > 0 {
        let detail = last_error.unwrap_or_default();
        let message = if detail.is_empty() {
            crate::httpc::ORIGIN_UNREACHABLE_MSG.to_string()
        } else {
            format!(
                "{} ({}) Last error: {}",
                crate::httpc::ORIGIN_UNREACHABLE_MSG,
                crate::httpc::ORIGIN_UNREACHABLE,
                detail
            )
        };
        return Err(message);
    }
    // Every login this call attempted was flooded. Answer with the same shape the
    // instance-wide gate used to, but quote the bot that refused: the per-bot
    // record keeps Telegram's own text ("rpc error 420: FLOOD_WAIT ... value: N").
    // The id-less record is NOT consulted — it may belong to a different bot.
    if login_failures > 0 && flood_failures == login_failures {
        if let Some(bot) = last_flooded_bot.as_deref() {
            let secs = flood_remaining_for(bot);
            if secs > 0 {
                let said = flood_last_error_for(bot);
                return Err(if said.is_empty() {
                    format!(
                        "Telegram rate limit: bot login paused for another {}s. Please retry shortly.",
                        secs
                    )
                } else {
                    format!(
                        "Telegram rate limit: bot login paused for another {}s.\nTelegram said: {}",
                        secs, said
                    )
                });
            }
        }
    }
    Err(last_error
        .unwrap_or_else(|| "Could not obtain guest bot session from server.".to_string()))
}

/// `POST /provision-failed`: quarantine a bot whose token Telegram refused.
///
/// Best effort on purpose — the guest must still get the `last_error` from the
/// caller, so a failure to report is logged and ignored.
async fn report_failed_lease(bot_id: &str, ticket: &str, device_id: &str, reason: &str) {
    if ticket.is_empty() || bot_id.is_empty() {
        // Older origins do not mint tickets; nothing to authenticate the report.
        return;
    }
    let url = format!("{}/provision-failed", wp_api_base());
    let payload = vec![
        ("bot_id".to_string(), bot_id.to_string()),
        ("ticket".to_string(), ticket.to_string()),
        ("device_id".to_string(), device_id.to_string()),
        ("reason".to_string(), reason.chars().take(200).collect::<String>()),
    ];
    let resp = http_json(&url, &payload, "POST", 8).await;
    log(
        "reported failed lease",
        &serde_json::json!({
            "bot_id": bot_id,
            "ok": resp.get("ok").cloned().unwrap_or(serde_json::Value::Null),
            "quarantined_for": resp.get("quarantined_for").cloned().unwrap_or(serde_json::Value::Null),
        }),
    );
}

/// Make sure this instance holds at least [`GUEST_BOTS_PER_INSTANCE`] bot with a
/// usable session, leasing ONE guest bot from the origin when it does not.
///
/// Why per instance and not shared: `bot_pool.json` and `sessions/<bot_id>/` are
/// per-instance disk state, and the download candidate filter skips a pool bot
/// whose session lives on another instance. A pooled fleet therefore aggregates
/// one bot per instance (measured on Heroku: 5 dynos, 14 `/api/bots` reads, 5
/// distinct pools of one bot each), and nobody can multiply that from a config
/// var — see [`GUEST_BOTS_PER_INSTANCE`].
///
/// Returns how many bots the pool holds with a usable session.
pub async fn ensure_guest_bot(tg: &crate::telegram::TelegramPool) -> usize {
    let count = || {
        get_bot_pool()
            .iter()
            .filter(|b| {
                let id = b.get("bot_id").and_then(|v| v.as_str()).unwrap_or("");
                !id.is_empty() && !is_bot_dead(id) && crate::telegram::has_session_file(id)
            })
            .count()
    };
    if !env_bot_tokens().is_empty() {
        return count();
    }
    if count() >= GUEST_BOTS_PER_INSTANCE {
        return count();
    }
    // The same lock provisioning uses, so a startup top-up and a
    // request-triggered provision can never log in bots concurrently.
    let _lock = match ProvisionLock::acquire(60_000).await {
        Some(l) => l,
        None => return count(),
    };
    // Re-check after the lock: a concurrent provision may have just satisfied it.
    if count() >= GUEST_BOTS_PER_INSTANCE {
        return count();
    }
    let had_active = !get_bot_id().is_empty();
    match lease_guest_bot(tg).await {
        Ok(res) => {
            add_pool_bot(serde_json::json!({
                "bot_id": res.bot_id,
                "bot_username": res.bot_username,
                "bot_name": res.bot_name,
                "status": "online",
                "is_active": !had_active,
                "updated_at": now(),
            }));
            if !had_active {
                save_session_meta(&res.bot_id, &res.bot_username, &res.bot_name);
            }
            log(
                "pool leased guest bot",
                &serde_json::json!({"bot_id": res.bot_id, "bots": count()}),
            );
        }
        Err(e) => {
            log("pool lease failed", &serde_json::json!({"error": e}));
            // Always-on, not `log()`: on a fresh container (ephemeral storage,
            // no debug pre-enabled, no session yet) this single line is the only
            // record of why the install has no bot. Without it the Render log
            // showed a healthy boot and then nothing at all.
            crate::log::stderr_log(
                "guest bot lease failed",
                Some(&serde_json::json!({"error": e})),
            );
        }
    }
    count()
}

/// Only used by `/api/provision` to echo the secret; kept here so the route has
/// one import.
pub fn api_secret_for_response() -> String {
    get_api_secret()
}
