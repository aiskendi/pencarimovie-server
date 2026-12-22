//! Port of the download path: backend.php:1884 (payload decode), 11107-11126
//! (payload-from-path) and 19699-20360 (the `/api/download` handler), with
//! `downloadToBrowser()` replaced by grammers' `iter_download()`.
//!
//! The RETRY LADDER is the PHP's, not a simplification:
//! * `$maxDownloadAttempts = ($shortCode !== '') ? 4 : 1`;
//! * every reference failure re-resolves the short_code with the cache bypassed
//!   (`force=1&nocache=1`);
//! * when the fresh resolve returns the SAME id, walk the pool and try an
//!   alternate bot (`file reference expired, trying alternate bot from pool`);
//! * any of it only happens before the response body starts. Unlike the PHP we
//!   go one step further and only commit headers after the FIRST chunk arrives,
//!   so a failed first fetch can still answer a JSON error instead of leaving
//!   the client waiting on a `Content-Length` that never completes.
//!
//! Range handling: a Range start is rounded DOWN to 4096 and the leading bytes
//! are discarded; the chunk size is the largest `4096 * 2^k` (<= 512 KB) that
//! divides that offset and does not cross a 1 MB boundary, so every
//! `upload.getFile` call satisfies Telegram's alignment rules.

use std::collections::HashMap;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{StatusCode, header};
use axum::response::Response;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use bytes::Bytes;
use futures_util::{FutureExt, StreamExt};
use serde_json::Value;
use tokio_stream::wrappers::ReceiverStream;

use crate::auth::{ReqCtx, is_authenticated};
use crate::log::log;
use crate::respond::json_response;
use crate::resolve::{
    invalidate_resolve_cache, resolve_shortcode, resolve_shortcode_cached,
    resolve_shortcode_concurrent, resolve_shortcode_fresh_from, resolve_shortcode_forced,
    save_resolve_cache,
};
use crate::session::{
    auto_provision_guest, get_bot_id, has_local_session, is_guest_provision_in_progress,
    pick_pool_bot,
};
use crate::storage::now;
use std::sync::{Mutex, OnceLock};

/// Live transfer counters, read by `/api/diagnostics` and used by the Android
/// app to drive its notification indicator and battery saver from real activity
/// (the TDLib app's `markActive()` / `ACTIVE_LOCK_TIMEOUT_MS` design) instead of
/// holding a wake lock forever.
static ACTIVE_STREAMS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static ACTIVE_PREFLIGHTS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
static REFUSED_429: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

/// Distinct short codes with a live body. The per-code count is why two bodies
/// of one film cost one title: a seek and a segmented download open the same code.
static ACTIVE_TITLES: OnceLock<Mutex<HashMap<String, u32>>> = OnceLock::new();

pub fn active_streams() -> usize {
    ACTIVE_STREAMS.load(std::sync::atomic::Ordering::Relaxed)
}
pub fn active_preflights() -> usize {
    ACTIVE_PREFLIGHTS.load(std::sync::atomic::Ordering::Relaxed)
}
pub fn refused_429() -> usize {
    REFUSED_429.load(std::sync::atomic::Ordering::Relaxed)
}
pub fn active_titles() -> usize {
    titles_map().len()
}

fn titles_map() -> std::sync::MutexGuard<'static, HashMap<String, u32>> {
    let map = ACTIVE_TITLES.get_or_init(|| Mutex::new(HashMap::new()));
    match map.lock() {
        Ok(g) => g,
        Err(p) => p.into_inner(),
    }
}

/// One live body for a short code. The entry disappears when the last body for
/// that code ends, so a cancelled stream cannot leave a title behind.
struct TitleGuard(String);

impl TitleGuard {
    fn new(short_code: &str) -> Self {
        if !short_code.is_empty() {
            *titles_map().entry(short_code.to_string()).or_insert(0) += 1;
        }
        TitleGuard(short_code.to_string())
    }
}

impl Drop for TitleGuard {
    fn drop(&mut self) {
        if self.0.is_empty() {
            return;
        }
        let mut map = titles_map();
        let last = match map.get_mut(&self.0) {
            Some(n) => {
                *n = n.saturating_sub(1);
                *n == 0
            }
            None => false,
        };
        if last {
            map.remove(&self.0);
        }
    }
}

/// Decrements its counter when dropped, including on every early `return`
/// (client gone, Telegram error, task cancelled).
struct ActivityGuard(&'static std::sync::atomic::AtomicUsize);
impl ActivityGuard {
    fn new(c: &'static std::sync::atomic::AtomicUsize) -> Self {
        c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        ActivityGuard(c)
    }
}
impl Drop for ActivityGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Cap on ONE pre-flight attempt chain (resolve + retries + priming chunk), in
/// seconds.
///
/// Nothing in this phase has been written to the client yet, so a player that
/// gives up leaves a request doing work for the whole retry chain: with the
/// backoff below that reached ~60 s per abandoned attempt, and a looping player
/// then had several of them running at once. An abandoned pre-flight is capped
/// so the work ends quickly; a real client is unaffected because a working
/// resolve finishes in ~1-3 s.
///
/// The budget REFRESHES when an attempt makes progress (a re-resolve returned a
/// new `file_id`, or an alternate bot was found) ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â see `hard_deadline` below.
#[allow(dead_code)]
const PREFLIGHT_BUDGET_SECS: u64 = 20;

/// How long ONE resolve may take inside the download pre-flight.
///
/// The origin answers a busy relay with `503 {"retry_after":5}`, and every
/// `resolve-file` call is allowed 15 s by the shared HTTP helper. Two of those
/// back to back is 30 s of a first byte the player has already given up on ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â
/// MEASURED 2026-11-09 on `R1kYa6` (TUIDE ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â· SUN KISS): two ranges answered `503`
/// after **36 s** and **24 s**, carrying `retry_after:5` in the answer they
/// eventually got, i.e. the client was told to retry in five seconds half a
/// minute late. A resolve that needs longer than this is the origin being busy,
/// and the honest, useful answer is then the retryable 503.
// 2026-11-28: 6 -> 13. The origin now serves resolve from a Node gate instead of
// php-fpm, and a COLD short_code (one this bot has never held) must make a real
// Telegram send before it can answer: measured 1.0-6.2 s, occasionally more when the
// holders chosen first are flood-limited. At 6 s those cold resolves were cut off,
// `wp_note_status(0)` saw a transport failure rather than an answer, and that armed the
// 45 s origin-down gate - so ONE slow code made every following code fail instantly
// with ORIGIN_BUSY. That is the "sometimes it works, sometimes it does not" report.
// 13 is the ceiling the PaaS router allows: PRIME_GATE_WAIT_SECS_PAAS*2 (16) + 13 = 29,
// which still fits inside the 30 s H12 limit pinned by
// `a_paas_first_byte_fits_inside_the_router_timeout`.
const PREFLIGHT_RESOLVE_SECS: u64 = 13;

/// Absolute ceiling on the whole pre-flight, across however many budget refreshes
/// it earns, so a pathological resolve chain cannot hold a worker for minutes.
///
/// 2026-11-28: 45 -> 25. 45 sits ABOVE the 30 s a PaaS router allows (Heroku answers
/// H12 to a request that has produced nothing by then), so the cap could never protect
/// the thing it was named for: a slow resolve chain ran to 50 s and the router killed
/// the connection with no body at all ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â a broken install that looks like a dead file.
/// Keeping the ceiling under 30 s means the handler always gets to answer with the
/// retryable 503 instead. The same bound is what
/// `a_paas_first_byte_fits_inside_the_router_timeout` pins for the ordinary path.
#[allow(dead_code)]
const PREFLIGHT_HARD_CAP_SECS: u64 = 16;    // 2026-11-30: 8 -> 16. A cold relay mint measured 12-20 s tonight, so an 8 s ceiling GUARANTEED `503 ORIGIN_BUSY` for exactly the codes the origin was still working on. 16 covers the common case and stays under the 30 s router limit.

// Desktop (no PaaS router in front) pre-flight budgets.
//
// MEASURED 2026-12-18 on the Windows client over a slow uplink: the cold 512 KB
// prime part needed 8-20 s, so the 12 s window + 3 s retry + 16 s hard cap
// answered `503 Telegram did not return the data in time` (UPSTREAM_STALL) for
// files the VPS client streamed at 3-20 MB/s. The same ladder, with room for a
// slow wire, is used only off-PaaS: the 30 s router bound above is unchanged.
const PREFLIGHT_BUDGET_SECS_DESKTOP: u64 = 60;
const PREFLIGHT_HARD_CAP_SECS_DESKTOP: u64 = 45;
const PRIME_GATE_WAIT_SECS_DESKTOP: u64 = 20;
const PRIME_GATE_RETRY_WAIT_SECS_DESKTOP: u64 = 15;

// UNIFIED (2026-12-19): the PaaS/desktop split is gone on this build. The
// desktop values apply even when a PaaS marker is set (PM_PAAS, PM_BIND_PUBLIC,
// DYNO, ...): the short caps only existed to fit a 30 s router in front of the
// install, and with them a slow origin was answered `503 origin busy` after
// 15 s while the same request would have resolved a few seconds later. One
// budget for every host.
fn preflight_budget_secs() -> u64 {
    PREFLIGHT_BUDGET_SECS_DESKTOP
}

fn preflight_hard_cap_secs() -> u64 {
    PREFLIGHT_HARD_CAP_SECS_DESKTOP
}

/// How long the first byte WAITS for a retryable origin condition instead of
/// answering the player with a hard 503.
///
/// A player does not retry: Stremio/Nuvio get one status and show "stream error".
/// The origin gate and a busy relay are transient by construction ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â one slow
/// resolve armed a 45 s gate, and the next Play for an unrelated code answered
/// `503 ORIGIN_BUSY` in 46 ms and broke the title. So the download path clears the
/// gate for a probe and waits out `retry_after` inside this budget, which still
/// fits under the 25 s pre-flight ceiling (and the PaaS router's 30 s).
const PREFLIGHT_PATIENT_SECS: u64 = 15;   // 2026-11-30: 8 -> 15, so the wait covers a 12-15 s relay instead of failing the player at the cap.

/// `file_id_mt` (preferred) or `file_id` from a resolve result, or `""`.
fn id_of(v: &Value) -> String {
    let a = jstr(v, "file_id_mt");
    if a.is_empty() {
        jstr(v, "file_id")
    } else {
        a
    }
}

/// The id a split-part window is already using, read from the resolve cache.
///
/// A split window holds a `DocTarget`, not a `file_id` string, so this is where the
/// "id the caller already holds" comes from when the reference-expired ladder
/// refreshes it (CHANGE 1: the local re-send gets this id as its LAST rung ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the
/// origin's `fresh=1` mint and its forced re-mint are issued only when no local rung
/// produced one). Empty when the cache has no usable row ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the local send is then
/// simply not attempted.
fn held_id(short_code: &str, bot_id: &str) -> String {
    resolve_shortcode_cached(short_code, bot_id)
        .map(|v| id_of(&v))
        .unwrap_or_default()
}

/// How many bytes the FIRST response writes before it starts streaming.
///
/// A whole 1 MB window means the player waits for a megabyte before byte one
/// (~2.5 s at the throughput a phone sees), which reads as buffering after a
/// seek. 512 KB halves that wait and still costs exactly the SAME two parts for
/// window 0 (512 KB prime + 512 KB remainder), so steady-state throughput is
/// untouched ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â 256 KB was one part more per window 0 for no extra benefit.
const PRIME_BYTES: u64 = 512 * 1024;

/// `(skip0, prime_want)` ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â how much to pull from `aligned` so a body that must
/// start at `start` can be produced.
///
/// `aligned` sits up to 1 MB BELOW `start`, so priming with just `prime` bytes
/// threw the WHOLE prime away as `skip` on any seek/tail request, and the
/// follow-on windows then over-ran EOF: the response promised a `Content-Length`
/// and delivered **0 bytes**. Measured on a real phone for a 3 229 198 462-byte
/// file:
///
/// ```text
/// -r 3229130462-   (68 KB to EOF) -> 206, content-length 68000, 0 bytes in 25 s
/// -r 3229198459-   (final 3 bytes) -> 206, content-length 3,    0 bytes in 25 s
/// -r 0-1048575                     -> 206, 1 048 576 bytes in 1.59 s
/// ```
///
/// Every player probes the tail before it starts (MP4 `moov`, Matroska `Cues`),
/// so that is what made playback stall right after the first request.
fn prime_window(start: u64, aligned: u64, total: u64, file_size: u64) -> (u64, u64) {
    let prime = total.min(PRIME_BYTES);
    let skip0 = start.saturating_sub(aligned);

    // Round the head up to a whole part (`MAX_CHUNK`, 512 KB ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the largest part
    // grammers' parser can accept), then never beyond one 1 MB block.
    //
    // This is not cosmetic. `plan_limit()` can only pick a big part when the
    // position DIVIDES by it, so a head that ends on an arbitrary offset leaves
    // the next window at an offset only 4 KB can divide ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â and that window is then
    // fetched as 128-256 tiny parts instead of one. Measured on a seek
    // (`start = aligned + 1`, 8 MB): **245 KB/s**, against 2.9 MB/s for the same
    // request one byte earlier. Rounding the head keeps every following window at
    // a part-friendly offset.
    //
    // The grain is 512 KB rather than a whole part so the FIRST bytes of the body
    // are not delayed by a full-megabyte fetch; a head that lands on a 512 KB
    // offset is completed to the next 1 MB boundary by one extra 512 KB window in
    // `handle_download()` (`p % mb != 0`).
    //
    // MadelineProto gets the same property for free: `downloadToCallable()` plans
    // `$x = $offset - $offset % $part_size` and steps by a whole `$part_size`
    // (1 MB), so only its FIRST and LAST parts are partial.
    let head_end = skip0.saturating_add(prime);
    // A SHORT RANGE GETS ONLY WHAT IT ASKED FOR.
    //
    // A player's first request is a container sniff ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â BitChord sends
    // `bytes=0-65535` ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â and rounding that up to a whole 512 KB part made it cost
    // eight times the data and hold a part permit eight times as long, on an
    // uplink where that is the difference between a first byte and a stall.
    // MadelineProto shrinks its part the same way for short ranges, in
    // `downloadToCallable()`:
    //   `while ($part_size > 4096 && ($part_size >> 1) >= $end - $offset) $part_size >>= 1;`
    // Only 4 KB alignment is needed here, and `plan_limit()` still picks a legal
    // part for that offset.
    let want = if prime < PRIME_BYTES {
        head_end
            .saturating_add(crate::telegram::MIN_CHUNK - 1)
            / crate::telegram::MIN_CHUNK
            * crate::telegram::MIN_CHUNK
    } else {
        let rounded = head_end
            .saturating_add(crate::telegram::MAX_CHUNK - 1)
            / crate::telegram::MAX_CHUNK
            * crate::telegram::MAX_CHUNK;
        rounded.min(crate::telegram::MB)
    };
    let want = want.min(file_size.saturating_sub(aligned));
    (skip0, want)
}

/* ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ learned per-bot part window ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ */

/// A LEARNED ceiling on concurrent `upload.getFile` parts for ONE bot.
///
/// WHY this exists (ported from MadelineProto 8.17.0, PR
/// danog/MadelineProto#1948, 2026-11-01): `--inflight` is a LOCAL budget, and it
/// was never the number the server measures. MEASURED 2026-11-25 on one bot
/// (`pool_size: 1`), with the gate COMPLETELY free:
///
/// ```text
/// download attempt failed {"error":"part stalled: no part in 12001ms with 12 of 12 permits free"}
/// pre-flight stalled - rotating the worker before the retry {gate_free:12, gate_parts:12, next_wait_s:12}
/// ```
///
/// Nothing was queueing for a permit, so the wait was not contention: the
/// session already had too many file requests outstanding and the DC had stopped
/// answering. The fix is the one MadelineProto shipped for the same bug ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â a
/// window per bot that starts at the two requests a media socket carries, HALVES
/// on every rejection (a stalled part, a dropped socket, a `FLOOD_WAIT`, a
/// `-429`) and GROWS by one per full window of answers while requests are
/// waiting, exactly like a TCP congestion window. No fixed number fits every
/// session, so the number is learned.
///
/// Deliberately pure and deterministic: the socket side (the per-bot map, the
/// queue and the clock) lives in [`file_window_slot()`], so this arithmetic is
/// testable without a bot and without a clock.
struct FileWindow {
    /// The learned ceiling, as MadelineProto keeps it: a FLOAT
    /// (`DataCenterConnection::$fileWindow`), not an integer.
    ///
    /// The type is load-bearing. Its growth is `window += 1/window` per window of
    /// answers, so the ceiling climbs 1.0 ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ 2.0 ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ 2.5 ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ 2.9 ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ 3.3 ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â¦ and only
    /// crosses an integer after several windows. With an integer `+= 1` (what
    /// this used to be) the window reached the DC's whole tolerance in ~20 s ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â
    /// measured in the operator's own logs, `2 ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ 20` in 17 s ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â and a streaming
    /// body then owned every part the DC would take, so a seek's first byte
    /// timed out on the wire with all local permits free.
    window: f32,
    in_flight: u32,
    answers_since_grow: u32,
    /// Answers since the window was last halved: MP's
    /// `$fileAnswersSinceDecrease`, its guard against one burst of rejections
    /// collapsing the window in a single tick.
    answers_since_decrease: f32,
    /// `min(FILE_WINDOW_MAX, --inflight)` for this process. A field and not a
    /// constant so `--inflight 1` is never exceeded even on paper.
    cap: u32,
    /// Last moment this window MOVED: a slot taken, a slot returned, an answer
    /// or a rejection. A full window that has not moved for
    /// [`FILE_WINDOW_STUCK_SECS`] is holding parts that are never coming back,
    /// and the only thing that can free it is [`FileWindow::reset_stuck`].
    last_progress: std::time::Instant,
    /// Bumped when a wedged window is reset. Slots acquired in an older epoch
    /// may still finish; their late answer, rejection and release must not
    /// change the accounting of the new epoch's requests.
    epoch: u64,
}

/// Where a bot's window starts: MadelineProto's `$fileWindow = 1.0`.
const FILE_WINDOW_START: f32 = 1.0;

/// The window's ceiling when this process has published no Telegram pool at all
/// (a unit test, a probe). A live process bounds it at `workers x inflight`
/// instead ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â see [`file_window_cap()`]; this is NOT a per-bot hard limit.
const FILE_WINDOW_MAX: u32 = 8;

impl FileWindow {
    fn new() -> Self {
        Self {
            window: FILE_WINDOW_START,
            in_flight: 0,
            answers_since_grow: 0,
            // INF, like MP: the FIRST rejection is always allowed to halve.
            answers_since_decrease: f32::INFINITY,
            cap: FILE_WINDOW_MAX,
            last_progress: std::time::Instant::now(),
            epoch: 0,
        }
    }

    fn with_cap(cap: u32) -> Self {
        // The CALLER'S cap is the ceiling: `workers x inflight` (32 at the
        // shipped 16 x 2).
        //
        // This used to clamp to `FILE_WINDOW_MAX` (8), which silently undid
        // c11be34: `file_window_cap()` was raised from `min(8, inflight)` to
        // `workers x inflight` so the window could reach the process' part
        // budget, and the clamp then pinned it at 8 anyway. MEASURED 2026-11-27:
        // 8 parts x 512 KB / ~0.7 s per part = 5.7 MB/s, which is exactly the
        // number a single response kept hitting and which was being read as
        // "Telegram's per-api_id ceiling". It is the window.
        let cap = cap.max(1);
        let mut w = Self::new();
        w.cap = cap;
        w.window = FILE_WINDOW_START.min(cap as f32);
        w
    }

    /// The integer ceiling the gates compare against.
    ///
    /// Truncating, not rounding, because that is what MP's `(int) $fileWindow`
    /// does: a window of 2.9 still admits 2 requests, so the fractional part is
    /// the headroom the next probe needs, not capacity handed out early.
    fn limit(&self) -> u32 {
        (self.window as u32).max(1)
    }

    /// Take one part slot. `false` means the learned ceiling is reached ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the
    /// caller QUEUES for the next slot, it does not fail the part.
    ///
    /// This is the FULL ceiling, and only a pre-flight may use it. A stream's
    /// read-ahead goes through [`Self::try_acquire_body`], which stops short.
    fn try_acquire(&mut self) -> bool {
        let ceiling = self.limit();
        self.acquire_within(ceiling)
    }

    /// Take one slot for a stream BODY: the learned window minus the reserve
    /// kept free for pre-flights.
    ///
    /// WHY the reserve exists. A seek is a new request that needs one part, and
    /// a read-ahead of twenty against a twenty-part window leaves it nothing to
    /// take ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â measured 2026-12-01 on a 1247 MB file: seeks into 40 % and 90 %
    /// answered `503 UPSTREAM_STALL` after 18 s with `12 of 12 permits free`,
    /// i.e. every local gate idle and the DC silent because the body already
    /// held everything it would take. Reserving the last slots is what makes a
    /// seek's first byte cost one part instead of a timeout, and it does it
    /// regardless of what `--stream-prefetch` is set to.
    fn try_acquire_body(&mut self) -> bool {
        let ceiling = self.body_limit();
        self.acquire_within(ceiling)
    }

    fn acquire_within(&mut self, ceiling: u32) -> bool {
        if self.in_flight >= ceiling {
            return false;
        }
        self.in_flight += 1;
        self.touch();
        true
    }

    /// The ceiling a stream body may fill: the window minus a reserve that grows
    /// with it, so a small learned window is not gutted (at 2 the reserve is
    /// nothing) while a large one always leaves room for the next request.
    fn body_limit(&self) -> u32 {
        let limit = self.limit();
        let reserve = (limit / 4).min(FILE_WINDOW_PREFLIGHT_RESERVE);
        limit.saturating_sub(reserve).max(1)
    }

    fn release(&mut self) {
        self.in_flight = self.in_flight.saturating_sub(1);
        self.touch();
    }

    /// Every change of state goes through here, so [`Self::stuck`] can tell a
    /// window that is merely FULL from one that is full and not moving.
    fn touch(&mut self) {
        self.last_progress = std::time::Instant::now();
    }

    /// Is this window full AND motionless for `secs`?
    ///
    /// The distinction matters because the two look identical from the outside.
    /// A healthy full window returns a part every few hundred ms, so `release`
    /// keeps `last_progress` current; a wedged one holds its slots in parts whose
    /// future was dropped before `Drop` could run, or that are parked on a lock
    /// outside every timeout, and then NOTHING moves it: not the 30 s part
    /// timeout (it drops the fetch future, which only RELEASES), not
    /// [`Self::on_reject`] (no part ever fails), not the pool (a `parts busy`
    /// answer is not a fault the lane is judged on).
    fn stuck(&self, secs: u64) -> bool {
        self.in_flight >= self.body_limit()
            && self.last_progress.elapsed() >= std::time::Duration::from_secs(secs)
    }

    /// Free a window that has stopped moving, and back it off the way a
    /// rejection does.
    ///
    /// Zeroing `in_flight` is honest here: nothing it counted can still finish,
    /// or `last_progress` would have moved. Halving keeps the freed capacity
    /// from being taken straight back by the same stuck body, which is what made
    /// the 2026-11-30 stall permanent ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â the only servable bot's whole window was
    /// owned by one wedged response, so every retry answered `503 PARTS_BUSY`
    /// and the player never got a first byte.
    fn reset_stuck(&mut self) {
        self.epoch = self.epoch.wrapping_add(1);
        self.window = (self.window / 2.0).max(1.0);
        self.in_flight = 0;
        self.answers_since_grow = 0;
        self.answers_since_decrease = 0.0;
        self.touch();
    }

    /// One part came back. Grow by `1/window` after a FULL window of answers,
    /// and only while every slot is taken: a fully used window is the evidence
    /// that demand exceeds the ceiling, which is the probe TCP makes once per
    /// RTT. An idle window must not creep upward, or a limit learned under load
    /// would never be tested again.
    ///
    /// `1/window`, not one: this is MadelineProto's curve
    /// (`$fileWindow += 1.0 / $fileWindow`), and the difference is the whole
    /// point ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â additive growth reached the DC's entire tolerance in ~20 s, so
    /// the first response to play owned every part and the next request (a seek)
    /// waited on silence. Sub-linear growth approaches the real tolerance from
    /// below and leaves headroom.
    ///
    /// Call this BEFORE [`Self::release`] (the guard in [`file_window_slot()`]
    /// does) so `in_flight` still counts the answer that just landed.
    fn on_answer(&mut self) {
        self.answers_since_decrease += 1.0;
        self.answers_since_grow = self.answers_since_grow.saturating_add(1);
        let limit = self.limit();
        // Full means the body ceiling, not the nominal window. From limit 4
        // upward bodies may not take the reserved pre-flight slot(s); testing
        // against `limit` let a single body stop growing at 4.0953 (limit 4,
        // body_limit 3) with a cap of 20, so read-ahead queued behind three
        // slots per bot for 10 s at a time.
        if self.answers_since_grow >= limit
            && self.in_flight >= self.body_limit()
            && (self.window as u32) < self.cap
        {
            let next = (self.window + 1.0 / self.window).min(self.cap as f32);
            if next > self.window {
                self.window = next;
                self.answers_since_grow = 0;
            }
        }
        self.touch();
    }

    /// The server rejected a part (a stall, a dropped socket, a `FLOOD_WAIT`).
    ///
    /// MP's `decreaseFileWindow()`: `max(1, min(window, in_flight) / 2)`, and
    /// **at most once per window of answers**. The rate limit matters ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â without
    /// it a burst of twenty rejections (one per part that was already out) drove
    /// the ceiling to 1 in a single tick and the stream crawled back up from
    /// there.
    fn on_reject(&mut self) {
        self.answers_since_grow = 0;
        if self.answers_since_decrease >= self.window {
            let held = self.in_flight as f32;
            self.window = (self.window.min(held) / 2.0).max(1.0);
            self.answers_since_decrease = 0.0;
        }
        self.touch();
    }
}

/// A window per bot id, process-wide.
///
/// Bounded on purpose: on a fleet every device boots its own bot, so the set of
/// ids is larger than the set that can be streaming at once. 64 is several times
/// any real pool; past it IDLE windows are dropped first (a window with parts in
/// flight is still counting) and the map is only cleared outright if every entry
/// is live, which cannot happen with more than 64 concurrent bots.
const FILE_WINDOW_BOTS: usize = 64;

fn file_windows() -> std::sync::MutexGuard<'static, HashMap<String, FileWindow>> {
    static WINDOWS: OnceLock<Mutex<HashMap<String, FileWindow>>> = OnceLock::new();
    let map = WINDOWS.get_or_init(|| Mutex::new(HashMap::new()));
    match map.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    }
}

/// The key a bot id is learned under. An empty id is a real case (a request that
/// has not settled on a bot yet), and one shared bucket is better than no
/// backpressure at all.
fn file_window_key(bot_id: &str) -> String {
    let id = bot_id.trim();
    if id.is_empty() {
        "*".to_string()
    } else {
        id.to_string()
    }
}

/// `min(FILE_WINDOW_MAX, --inflight)`: the window may never ask for more parts
/// than the process is configured to run. Read once per window; the pool is
/// published at boot and never resized.
fn file_window_cap() -> u32 {
    file_window_cap_for("")
}

/// [`file_window_cap()`] for the pool that OWNS `bot_id`.
///
/// With api_id lanes the process pool is only lane 1: each lane opens
/// `--lane-workers` connections, so a lane bot's ceiling is ITS pool's
/// `workers x inflight`, not the process pool's.
fn file_window_cap_for(bot_id: &str) -> u32 {
    // THE WINDOW IS PER BOT, NOT PER SOCKET.
    //
    // Every part this bot serves passes this one counter, across ALL of its
    // grammers connections, so the ceiling it may grow to is the process' whole
    // part budget: `--workers` sockets x `--inflight` parts each (32 at the
    // shipped 16 x 2). This used to be `min(FILE_WINDOW_MAX, --inflight)`, which
    // read a per-CONNECTION limit as a per-BOT one and pinned a bot at 2 parts in
    // flight. No read-ahead can exceed that, and 14 of the 16 sockets sat idle on
    // every stream while one response measured ~0.5 MB/s: the window, not the bot,
    // was the ceiling.
    //
    // The small START and the halving on a reject are untouched ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â they are what
    // keeps a bad DC from being overrun while the window learns.
    let Some(pool) = crate::lanes::pool_for_bot(bot_id) else {
        return FILE_WINDOW_MAX;
    };
    window_cap_from(pool.workers(), pool.inflight())
}

/// The per-bot ceiling for a process with `workers` sockets of `inflight` parts
/// each. Pure, so the arithmetic is testable without a published pool.
fn window_cap_from(workers: usize, inflight: usize) -> u32 {
    workers.saturating_mul(inflight).clamp(1, u32::MAX as usize) as u32
}

/// `body = true` takes a slot under the RESERVED ceiling (a stream's read-ahead);
/// `body = false` takes it under the full learned window (a pre-flight, which is
/// the one request that must never be starved by read-ahead).
fn file_window_try(key: &str, body: bool) -> bool {
    file_window_try_epoch(key, body).is_some()
}

/// Take one slot and return the window epoch that admitted it. Completion and
/// release must use the same epoch so a reset cannot mix old and new holders.
fn file_window_try_epoch(key: &str, body: bool) -> Option<u64> {
    let mut map = file_windows();
    if !map.contains_key(key) {
        if map.len() >= FILE_WINDOW_BOTS {
            map.retain(|_, w| w.in_flight > 0);
            if map.len() >= FILE_WINDOW_BOTS {
                map.clear();
            }
        }
        map.insert(key.to_string(), FileWindow::with_cap(file_window_cap_for(key)));
    }
    let w = map.get_mut(key)?;
    let acquired = if body {
        w.try_acquire_body()
    } else {
        w.try_acquire()
    };
    acquired.then_some(w.epoch)
}

// NEVER call `log()` while a `std::sync::Mutex` is held (2026-12-19).
//
// The whole server hung at 10:56:09: `file_window_reject()` logged from INSIDE
// the `file_windows()` guard; `log()` writes stderr synchronously, and on
// Windows a console window in selection mode (QuickEdit) BLOCKS that write. The
// worker thread then sat holding the window mutex, every other task calling
// `file_windows()` (every stream part) blocked its own runtime worker on that
// mutex, and all workers were stuck — `/` and `/api/version` timed out, CPU 0,
// the log stopped on that very line. Take the values under the guard, drop it,
// then log.
fn file_window_answer(bot_id: &str, epoch: u64) {
    let grown = {
        if let Some(w) = file_windows().get_mut(&file_window_key(bot_id)) {
            if w.epoch != epoch {
                return;
            }
            let before = w.limit();
            let in_flight = w.in_flight;
            w.on_answer();
            if w.limit() != before {
                Some((before, w.limit(), in_flight))
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some((before, to, in_flight)) = grown {
        log(
            "part window grew",
            &serde_json::json!({
                "bot_id": bot_id,
                "from": before,
                "to": to,
                "in_flight": in_flight,
            }),
        );
    }
}

fn file_window_reject(bot_id: &str, epoch: u64) {
    let halved = {
        if let Some(w) = file_windows().get_mut(&file_window_key(bot_id)) {
            if w.epoch != epoch {
                return;
            }
            let before = w.limit();
            w.on_reject();
            if w.limit() != before {
                Some((before, w.limit()))
            } else {
                None
            }
        } else {
            None
        }
    };
    if let Some((before, to)) = halved {
        log(
            "part window halved after a reject",
            &serde_json::json!({"bot_id": bot_id, "from": before, "to": to}),
        );
    }
}

fn file_window_release(bot_id: &str, epoch: u64) {
    if let Some(w) = file_windows().get_mut(&file_window_key(bot_id)) {
        if w.epoch == epoch {
            w.release();
        }
    }
}

/// `in_flight of limit`, for the refusal message: a report has to show whether
/// the bot's own window was the thing that was full.
fn file_window_state(bot_id: &str) -> String {
    match file_windows().get(&file_window_key(bot_id)) {
        Some(w) => format!("{} of {} in flight", w.in_flight, w.limit()),
        None => "no window".to_string(),
    }
}

/// How long a FULL window may sit without moving before it is declared wedged.
///
/// This must exceed the part fetch deadline. The old 10 s threshold reset a
/// healthy but slow window while its three parts were still within their 30 s
/// fetch budget; zeroing `in_flight` then let more parts in and every late
/// completion corrupted the new count. Give the real deadline and its caller
/// backstop time to fire first, then reset only a genuinely overdue window.
pub const FILE_WINDOW_STUCK_SECS: u64 = PART_FETCH_TIMEOUT_SECS + 5;

/// Slots at the top of the learned window that a stream BODY may not take, kept
/// for pre-flights.
///
/// A seek is a fresh request that needs exactly one part, and one response's
/// read-ahead will happily hold the entire window. MEASURED 2026-12-01 on a
/// 1247 MB file, body streaming at 4Ã¢â‚¬â€œ5 MB/s: seeking to 40 % and 90 % answered
/// `503 UPSTREAM_STALL` after 18 s with `12 of 12 permits free` Ã¢â‚¬â€ every local
/// gate idle, the DC silent because the body held everything it would take.
/// Two slots is enough for a prime (one part, or two when it splits) and costs a
/// large window 10 % of its capacity.
const FILE_WINDOW_PREFLIGHT_RESERVE: u32 = 2;

/// Free a wedged window. `Some((held, limit_from, limit_to))` when it reset.
///
/// Re-checks under the same lock that mutates, so two waiters that both saw the
/// window stuck cannot halve it twice: the first reset touches `last_progress`,
/// and the second finds a window that is no longer stuck.
fn file_window_reset_stuck(key: &str) -> Option<(u32, u32, u32)> {
    let mut map = file_windows();
    let w = map.get_mut(&file_window_key(key))?;
    if !w.stuck(FILE_WINDOW_STUCK_SECS) {
        return None;
    }
    let held = w.in_flight;
    let was = w.limit();
    w.reset_stuck();
    Some((held, was, w.limit()))
}

/// A held part slot. Releases on drop, INCLUDING when the fetch future is
/// dropped mid-flight (the pre-flight's 12 s timeout, a cancelled body): a slot
/// that leaked would shrink the window forever.
struct FileWindowSlot {
    key: String,
    epoch: u64,
}

impl FileWindowSlot {
    /// Record the answer BEFORE the slot is returned ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â see [`FileWindow::on_answer`].
    fn answered(&self) {
        file_window_answer(&self.key, self.epoch);
    }

    /// Record a rejection before the slot is returned.
    fn rejected(&self) {
        file_window_reject(&self.key, self.epoch);
    }
}

impl Drop for FileWindowSlot {
    fn drop(&mut self) {
        file_window_release(&self.key, self.epoch);
    }
}

/// Queue until this bot's learned window admits one more part.
///
/// Unbounded acquire, kept for callers that must wait rather than fail over.
///
/// No bound: this is the same contract as the `--inflight` gate ("requests
/// queue, they never fail"), and every holder releases through
/// [`FileWindowSlot`], including on cancellation.
#[allow(dead_code)]
async fn file_window_slot(bot_id: &str) -> FileWindowSlot {
    let key = file_window_key(bot_id);
    let epoch = file_window_queue(&key, None, true)
        .await
        .expect("an unbounded slot wait cannot time out");
    FileWindowSlot { key, epoch }
}

/// The same, bounded by `wait`, for the PRE-FLIGHT: a first byte has a router
/// deadline in front of it, so waiting for a slot past that deadline has to
/// become the pool-side "busy" answer instead of silence.
async fn file_window_slot_within(
    bot_id: &str,
    wait: std::time::Duration,
    body: bool,
) -> Option<FileWindowSlot> {
    let key = file_window_key(bot_id);
    file_window_queue(&key, Some(wait), body)
        .await
        .map(|epoch| FileWindowSlot { key, epoch })
}

async fn file_window_queue(
    key: &str,
    wait: Option<std::time::Duration>,
    body: bool,
) -> Option<u64> {
    let started = std::time::Instant::now();
    loop {
        if let Some(epoch) = file_window_try_epoch(key, body) {
            return Some(epoch);
        }
        // A window that is FULL and not moving is not slow, it is lost ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â and
        // nothing else in the engine can tell: a busy pool never returns an
        // error, so no rejection halves it; the 30 s part timeout drops the
        // fetch future, which only RELEASES; and `parts busy` is deliberately
        // not a fault the lane is judged on (`stall_needs_reconnect`). MEASURED
        // 2026-11-30: `20 of 20 in flight` for 15 minutes on the only servable
        // bot, every player retry answered `503 PARTS_BUSY`, and the process
        // could not recover without a restart. This is that recovery.
        if let Some((held, was, now)) = file_window_reset_stuck(key) {
            log(
                "part window was wedged - reset it",
                &serde_json::json!({
                    "bot_id": key,
                    "held": held,
                    "limit_from": was,
                    "limit_to": now,
                    "quiet_s": FILE_WINDOW_STUCK_SECS,
                }),
            );
            continue;
        }
        if let Some(wait) = wait {
            if started.elapsed() >= wait {
                return None;
            }
        }
        // Short poll: the window is a few integers under a mutex and the release
        // that frees a slot happens on another task. 20 ms is below a part
        // round-trip and keeps this from becoming a spin lock.
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
}

/// Does this part failure tell the window to BACK OFF?
///
/// A stall, a dropped socket and a rate limit are the server saying "too much".
/// A dead `file_reference`, a bad auth key, or our own synthesized "busy" are
/// not about rate at all, and must never shrink the window.
fn window_rejects(e: &crate::telegram::GramErr) -> bool {
    // OUR OWN QUEUE IS NOT A RATE SIGNAL. A part that could not get a slot is
    // evidence about this process's window, not about the DC Ã¢â‚¬â€ shrinking the
    // window for it is what kept a reset storm collapsing the window to one and
    // every read-ahead part queuing behind that one slot.
    if is_local_queue_error(&e.message) {
        return false;
    }
    e.transport
        || e.flood_wait.is_some()
        || e.message.starts_with(PART_STALL_PREFIX)
        || e.message.contains("(429)")
}

/// Fetch the preflight range in PARALLEL whenever it needs more than one part.
///
/// WHICH requests this affects: `prime_window()` hands back 512 KB only when
/// `start` sits exactly on a 1 MB boundary (byte 0, or a whole-MB offset). Every
/// other range, which is every seek and every partial read a player sends,
/// rounds the head up to 1 MB. `fetch_range_core()` holds ONE permit for the
/// whole call, so that head was two 512 KB parts fetched back to back and the
/// player waited for both before byte one. Measured here against a 406 MB 4K
/// source, 4 MB range windows at 1 MB-block offsets, median of 8 rounds: first
/// byte **954 ms serial, 723 ms split**. A byte-0 prefix still measures the same
/// on both builds, because it was never two parts to begin with
/// (`prefix_range_takes_no_skip`).
///
/// COST, stated because the part budget is shared by every viewer on the
/// connection: the split holds 2 permits at once instead of 1, for half as long.
/// Part-seconds are unchanged, so a neighbouring stream loses a slot for one RTT
/// rather than two. Under `--inflight 1` the two futures simply queue, and the
/// result is byte-identical to the serial fetch.
/// Fetch the pre-flight range, spending at most `wait` seconds on a part permit.
///
/// The caller passes [`PRIME_GATE_WAIT_SECS`] for a first attempt and
/// [`PRIME_GATE_RETRY_WAIT_SECS`] for the retry after a saturated one, so a
/// connection that is not answering costs one window plus a short window before
/// the refusal instead of two full ones.
async fn fetch_prime_gated(
    client: &grammers_client::Client,
    target: &DocTarget,
    pos: u64,
    want: u64,
    wait: u64,
    bot_id: &str,
) -> Result<Vec<u8>, crate::telegram::GramErr> {
    // BOUNDED, because this gate is shared with every other stream on the
    // connection and `fetch_range_core` waits for a permit FOREVER ("requests
    // queue, they never fail").
    //
    // MEASURED 2026-11-08 19:33ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€¦Ã¢â‚¬Å“19:34 UTC on v31: 31 of 100 `/api/download`
    // requests were killed by Heroku's router at 30 s (`H12`) and **8 of those
    // 31 were music** ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â `The.Weeknd.Out.of.Time.flac` (49 MB),
    // `04.BIRDS.OF.A.FEATHER.Explicit.flac` (41 MB), `PinkPantheress.Illegal.flac`
    // and others ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â while the dyno's 32 parts were all streaming something else.
    // A queued first byte has to become a fast, retryable answer instead of a
    // 30 s hang the router turns into a 503 the player cannot retry.
    let started = std::time::Instant::now();
    // THE BOT'S OWN WINDOW IS TAKEN BEFORE THE STALL WINDOW STARTS.
    //
    // A part queued behind our own learned limit has not touched the wire, so it
    // must not be reported as a stalled part: that would rotate a healthy socket
    // AND halve the window ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â feeding the stall it was mistaken for. Waiting for
    // a slot therefore has its own answer, `parts busy`, which the caller already
    // knows to wait out, and its own bounded window.
    let Some(window_slot) =
        file_window_slot_within(bot_id, std::time::Duration::from_secs(wait), false).await
    else {
        let waited = started.elapsed().as_millis();
        return Err(crate::telegram::GramErr {
            message: format!(
                "{GATE_BUSY_PREFIX}: waited {waited}ms for this bot's part window ({}); not a stalled part",
                file_window_state(bot_id)
            ),
            ..Default::default()
        });
    };
    // Measured separately from `started`: the wire window must not include the
    // time spent queueing behind our own limit.
    let fetch_started = std::time::Instant::now();
    let result = match tokio::time::timeout(
        std::time::Duration::from_secs(wait),
        prime_parts(client, prime_gate(), target, pos, want),
    )
    .await
    {
        Ok(r) => r,
        // WHICH FAULT? The permit count at the moment of failure is the only
        // discriminator, and it has to be read there, not guessed afterwards.
        //
        // `free == 0` is genuine contention: every permit is held, so the request
        // really did queue for one. `free > 0` is the opposite ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the pool was idle
        // and some PART never came back. The 2026-11-13 phone log finally showed
        // that directly: `gate_free: 12` printed next to `Connection reset by peer
        // (os error 104)` and `Timeout (-503)` on DC3, i.e. the wire, not the pool.
        //
        // They need opposite answers (wait, versus abandon this connection now) so
        // they get different names. Reporting both as "parts busy" is what kept a
        // dead socket looking like a saturated pool.
        Err(_) => {
            let waited = fetch_started.elapsed().as_millis();
            let free = prime_gate().available_permits();
            let message = if free > 0 {
                format!(
                    "{PART_STALL_PREFIX}: no part in {waited}ms with {free} of {PRIME_PARTS} permits free"
                )
            } else {
                format!(
                    "{GATE_BUSY_PREFIX}: waited {waited}ms of a {wait}s window for a part permit (0 free)"
                )
            };
            Err(crate::telegram::GramErr {
                message,
                // The part fetch failed on the wire, so the pre-flight and the
                // body retry treat it as retryable rather than as a dead file.
                transport: true,
                ..Default::default()
            })
        }
    };
    // Teach the learned window from the outcome. A SPLIT prime holds ONE slot
    // and counts as one answer although it landed two parts: the split exists
    // only to halve the first-byte wait, and growth is driven by body parts.
    match &result {
        Ok(_) => window_slot.answered(),
        Err(e) if window_rejects(e) => window_slot.rejected(),
        Err(_) => {}
    }
    result
}

/// The error a part's OWN deadline produces.
///
/// `transport: true` is what makes it retryable in the body ladder AND what makes
/// [`window_rejects`] halve the window and park the connection ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â the two learners
/// that used to be blind to a 30 s stall, because the deadline wrapped the call
/// and the dropped future only released its slot.
fn part_timeout_error() -> crate::telegram::GramErr {
    crate::telegram::GramErr {
        message: format!("part timed out after {PART_FETCH_TIMEOUT_SECS}s"),
        transport: true,
        ..Default::default()
    }
}

/// How long a BODY part waits for a window slot before it fails over.
///
/// The window is unbounded by design ("requests queue, they never fail"), but a
/// body part that queues while the window is collapsed is what a viewer sees as
/// a frozen picture: MEASURED 2026-12-01 on live traffic, 381 of the last 1500
/// log lines were `part never started Ã¢â‚¬Â¦ queued 35s for a part slot` while
/// `part fetch timed out` was ZERO Ã¢â‚¬â€ the stall was the queue, not the wire.
/// Ten seconds is longer than any healthy part round trip (p50 0.3Ã¢â‚¬â€œ1.5 s here)
/// and short enough that the ladder fails the part over to another lane before
/// the player's own buffer runs dry.
///
/// Live 100 MiB tests after the window-growth fix still saw a healthy learned
/// window take longer than 10 s to cycle a slot while warming from 2 to 8.
/// Waiting 30 s avoids treating that healthy queue as a failure and retrying it.
pub const FILE_WINDOW_QUEUE_WAIT_SECS: u64 = 30;

/// Prefix of the error that means THIS PROCESS made a part wait, so it must never
/// be counted against the DC: not as a window rejection, not as a lane failure.
pub const QUEUE_WAIT_PREFIX: &str = "part queued";

fn is_local_queue_error(message: &str) -> bool {
    message.starts_with(QUEUE_WAIT_PREFIX) || message.starts_with("part never started")
}

/// The error a part gets when its window slot never arrived.
fn queue_wait_error() -> crate::telegram::GramErr {
    crate::telegram::GramErr {
        // `transport: true` keeps the ladder retrying it on another lane; the
        // prefix is what stops it being read as a fault of the wire.
        message: format!("{QUEUE_WAIT_PREFIX} {FILE_WINDOW_QUEUE_WAIT_SECS}s for a part slot"),
        transport: true,
        ..Default::default()
    }
}

/// One part fetch under the bot's learned window.
///
/// This is the only way a body part is issued on the download paths below: the
/// `--inflight` gate still bounds parts per CONNECTION exactly as before, and the
/// window adds the per-BOT ceiling the DC actually measures. The result is
/// returned unchanged ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â every caller's retry ladder (file reference, transport,
/// busy) stays as it is; only the window learns from it.
///
/// The window slot is taken BEFORE the connection permit, so a part waiting on
/// the bot's ceiling cannot sit on a permit that another part could use. There is
/// no lock cycle: no path holds a connection permit while waiting for a window.
async fn fetch_part_windowed(
    entry: &crate::telegram::BotEntry,
    bot_id: &str,
    target: &DocTarget,
    pos: u64,
    want: u64,
) -> Result<Vec<u8>, crate::telegram::GramErr> {
    // Bounded, unlike the pre-flight's contract: a body part that cannot get a
    // slot must fail over to another lane rather than park the ordered stream
    // behind a collapsed window.
    let Some(window_slot) = file_window_slot_within(
        bot_id,
        std::time::Duration::from_secs(FILE_WINDOW_QUEUE_WAIT_SECS),
        true,
    )
    .await
    else {
        return Err(queue_wait_error());
    };
    let (slot, client, gate) = entry.pick_slot_indexed();
    let fetch = crate::telegram::fetch_range_gated(&client, gate.as_ref(), target, pos, want);
    // THE DEADLINE LIVES HERE, not around the call.
    //
    // A timeout applied from the caller DROPS this future, so the slot's owner
    // never sees a rejection: the window only runs `release`, and the connection
    // that stalled never gets the reset recorded. That is exactly how a DC that
    // stalls every part stayed un-parked (2026-12-01: 20 parts per body timing
    // out at 30 s, retried for minutes, with `part window grew` proving parts
    // were landing elsewhere). Bounding the FETCH instead keeps both the window
    // and the connection learning from the same event.
    let result = match tokio::time::timeout(
        std::time::Duration::from_secs(PART_FETCH_TIMEOUT_SECS),
        fetch,
    )
    .await
    {
        Ok(r) => r,
        Err(_) => {
            log(
                "part fetch timed out - failing it over",
                &serde_json::json!({
                    "bot_id": bot_id,
                    "pos": pos,
                    "secs": PART_FETCH_TIMEOUT_SECS,
                    "slot": slot,
                }),
            );
            Err(part_timeout_error())
        }
    };
    match &result {
        Ok(_) => {
            window_slot.answered();
            // The connection answered, so it is not the bad wire ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â clear its
            // reset streak and let a parked one come back at the next pick.
            entry.note_part_ok(slot);
        }
        Err(e) if window_rejects(e) => {
            window_slot.rejected();
            // ONLY the wire parks a connection. A `FLOOD_WAIT` is the ACCOUNT
            // being rate limited and a dead `file_reference` is the file, so
            // moving either away from this socket would leave the same fault on
            // another one.
            if e.transport {
                entry.note_transport_reset(slot);
            }
        }
        Err(_) => {}
    }
    result
}

/// The prime itself, with no timeout: two parts in parallel when the head spans
/// more than one Telegram part, one otherwise.
async fn prime_parts(
    client: &grammers_client::Client,
    gate: &tokio::sync::Semaphore,
    target: &DocTarget,
    pos: u64,
    want: u64,
) -> Result<Vec<u8>, crate::telegram::GramErr> {
    let (want, split) = prime_split(want);
    // A SPLIT COSTS TWO PERMITS AT ONCE, so under contention it is the wrong
    // trade.
    //
    // The split buys first-byte latency when the pool is idle (measured 954 ms
    // serial vs 723 ms split on a 406 MB 4K source). When the pool is nearly
    // empty it does the opposite: two pre-flights per request empty a 12-permit
    // pool, and every request behind them waits the full
    // [`PRIME_GATE_WAIT_SECS`] window and then answers `parts busy` ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the
    // 2026-11-13 phone log, three stalls 80 s apart on ONE 552 MB file with a
    // single bot. One permit, fetched serially by `fetch_range_core`, returns
    // byte-identical data and leaves the pool depth for the requests already
    // queued.
    let split = if prime_split_allowed(gate.available_permits()) {
        split
    } else {
        None
    };
    let Some((first_want, second_want)) = split else {
        return crate::telegram::fetch_range_gated(client, gate, target, pos, want).await;
    };
    // `pos` arrives 4096-aligned (it is `aligned`) and `MAX_CHUNK` is a whole
    // number of `MIN_CHUNK` units, so `second_pos` stays legal for `plan_limit()`.
    // Mis-align it and every following window collapses to 4 KB parts.
    let second_pos = pos.saturating_add(first_want);
    log(
        "preflight prime split across two parts",
        &serde_json::json!({"pos": pos, "first": first_want, "second": second_want}),
    );
    let (mut first, second) = tokio::try_join!(
        crate::telegram::fetch_range_gated(client, gate, target, pos, first_want),
        crate::telegram::fetch_range_gated(client, gate, target, second_pos, second_want),
    )?;
    first.extend_from_slice(&second);
    Ok(first)
}

/// `(clamped_want, Some((first, second)))`, or `(clamped_want, None)` when one
/// Telegram part already covers the head.
///
/// The 1 MB cap is applied HERE and not trusted from the caller. Without it, a
/// head above 1 MB would hand `fetch_range_core()` a `second` overrun, and it
/// answers an overrun by fetching the extra parts SERIALLY inside the same
/// permit: no error, no log, and the latency this function exists to remove is
/// back. `PRIME_BYTES` is the knob that would do it, so the guard sits next to
/// the arithmetic instead of riding on `prime_window()`'s `.min(MB)`.
/// How long a first byte may queue for a part permit before the request is
/// answered "busy, retry" ([`GATE_BUSY_PREFIX`]) instead of hanging into the
/// platform router's 30 s timeout.
///
/// A 1 MB part is fetched in well under a second at the measured rates, so a
/// wait this long means the connection is saturated ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â but waiting is still the
/// better answer than refusing: MEASURED 2026-11-09 at 6 s, the fleet turned 17
/// streams in 34 s into `parts busy` 503s (4 of 22 music files got nothing else),
/// and a player that does not retry reads that as "this song will not play".
/// 12 s halves that queue, and the router only kills the request at 30 s, which
/// still leaves room for the part fetch and the headers after the wait.
pub const PRIME_GATE_WAIT_SECS: u64 = 12;

/// The window the RETRY gets after one saturated attempt.
///
/// Paying a second full window was measurably useless: in the 2026-11-13 phone
/// log every stalled request spent 12 s, rotated the worker, spent another 12 s
/// and then answered `503` ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â 24 s of silence, after which the player starts
/// another body and queues behind its own abandoned request. The retry is worth
/// trying (a rotated worker is a different TCP connection and often answers at
/// once); it is not worth another twelve seconds.
pub const PRIME_GATE_RETRY_WAIT_SECS: u64 = 3;

/// Extra attempts granted when the fault was a STALLED PART (the wire) rather
/// than a busy pool (the permits).
///
/// MadelineProto's `downloadPart()` has no attempt counter at all: it retries
/// `upload.getFile` in place, `delay(1)` on `FLOOD_WAIT`, and exits only when the
/// client disconnects. A first byte that has not been sent yet is in the same
/// position ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â no bytes means nothing to corrupt ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â so instead of the pool's two
/// tries it keeps rotating workers until [`PREFLIGHT_HARD_CAP_SECS`] runs out.
/// Measured on the phone 2026-11-13: DC3 was reset continuously for ~60 s
/// (`dc candidate ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¦ step:` 8 ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â‚¬Å¾Ã‚Â¢ 21) while the 4-attempt engine gave up inside the
/// first blip and answered `503`.
const PRIME_STALL_EXTRA_ATTEMPTS: u32 = 8;

/// The attempt budget after a stall hit at `attempt`, given the current one.
///
/// Only ever GROWS. A saturated pool must not extend anything (two tries is the
/// whole point of [`GATE_BUSY_PREFIX`]), while a stalled part always leaves
/// [`PRIME_STALL_EXTRA_ATTEMPTS`] more tries on the table ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â which is the closest
/// a bounded engine can come to MadelineProto retrying a part forever.
fn stall_attempt_budget(attempt: u32, budget: u32) -> u32 {
    budget.max(attempt.saturating_add(PRIME_STALL_EXTRA_ATTEMPTS))
}

/// Is a stalled part on a pool this small beyond what rotation can fix?
///
/// [`BotEntry::pick_slot`] moves to the next WORKER, which is the whole recovery
/// for a stall ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â but a one-bot install has no second session, so the pick hands
/// back the same dead socket. MEASURED 2026-11-25 (`short_code 96wp5L`,
/// `download served by bot {"pool_size":1}`): nine attempts of 12 s each, every
/// one re-picking the connection that had stopped answering, and the player
/// never got a first byte. The second consecutive stall is where a retry has
/// proven it cannot recover by itself; the first still earns the ordinary
/// rotate-and-retry, because a single blip is not worth dropping the session.
fn stall_needs_reconnect(stalled_part: bool, consecutive_stalls: u32, pool_bots: usize) -> bool {
    stalled_part && consecutive_stalls >= 2 && pool_bots <= 1
}

/// Evict the bot from the shared pool and boot it again, so the retry gets new
/// sockets instead of the dead ones the cached entry keeps handing out.
///
/// A failed `evict` is a failure of the whole thing: `boot()` would find the
/// entry still cached and return it unchanged, which looks like a reconnect in
/// the log while the retry lands on the same dead session again.
async fn reboot_stalled_bot(bot_id: &str) -> Result<Arc<crate::telegram::BotEntry>, String> {
    let Some(pool) = crate::telegram::shared_pool() else {
        return Err("this process has published no Telegram pool".to_string());
    };
    if !pool.evict(bot_id).await {
        return Err(format!("{} was not cached in the pool", bot_id));
    }
    pool.boot(bot_id, None).await
}

/// The same wait, on a host with a request timeout in front of it.
///
/// Heroku's router kills a request that has produced nothing in **30 s** (`H12`),
/// and a first byte on a saturated connection has to fit inside that together
/// with the resolve ladder and the part fetch: 8 s + 8 s of waiting + a 6 s
/// bounded resolve is 22 s, which fits and is checked by
/// `a_paas_first_byte_fits_inside_the_router_timeout`. A desktop has no router and
/// waiting is still better than refusing there, so the wide value stands unless a
/// PaaS marker is present ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â see [`crate::paas_env_present`].
///
/// 8, not 6, after MEASURED 2026-11-09 on the fleet: with `PRIME_PARTS` at 12 and
/// the worker rotating on a stall, ~20 refusals per 40 s still had a part that
/// had not landed inside two 6 s windows while dozens of bodies shared the same
/// four connections. The part arrives; the window was simply shorter than a
/// contended fetch.
#[allow(dead_code)]
pub const PRIME_GATE_WAIT_SECS_PAAS: u64 = 8;

/// [`PRIME_GATE_WAIT_SECS`], unified to the desktop window (2026-12-19): no
/// PaaS narrowing on this build.
fn prime_gate_wait_secs() -> u64 {
    PRIME_GATE_WAIT_SECS_DESKTOP
}

/// The window a STALLED prime gets to retry with; unified to the desktop
/// window (2026-12-19).
fn prime_retry_wait_secs() -> u64 {
    PRIME_GATE_RETRY_WAIT_SECS_DESKTOP
}


/// Prefix of the error that means "the pre-flight POOL is empty": every permit
/// was held, so this request queued and never got one.
///
/// The pre-flight loop waits a saturated pool out once and refuses on the second
/// (four retries would spend four wait budgets on the same saturation); the
/// handler answers `503` + `Retry-After`, which a player can act on.
pub const GATE_BUSY_PREFIX: &str = "parts busy";

/// Prefix of the error that means "a PART never came back and the POOL was not
/// the reason" ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â permits were free while the fetch failed.
///
/// This is the wire: `Connection reset by peer`, `Timeout (-503)`, a connection
/// runner dropped mid-receive. Waiting cannot fix it, so the answer is to rotate
/// to another worker immediately instead of spending another window, and the
/// refusal says `UPSTREAM_STALL` rather than `PARTS_BUSY` so a report names the
/// right fault.
pub const PART_STALL_PREFIX: &str = "part stalled";

/// Is there room for the second permit a split prime needs while it runs?
///
/// Below two free permits the split would take the last one and then queue the
/// part it needs behind itself; the caller fetches the same bytes through a
/// single permit instead.
fn prime_split_allowed(free: usize) -> bool {
    free >= 2
}

/// How many parts the PRE-FLIGHT may hold, in its own pool, apart from the
/// streaming budget.
///
/// MEASURED 2026-11-09 ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â this was the whole of the "stuck on upgrading quality,
/// never plays" report. BitChord asks for ONE track with three ranges at once
/// (`bytes=0-65535` for its container sniff, then `65536-1048575`, then the
/// open-ended body). Every one of those primes first, and every live body holds
/// up to a whole read-ahead (`--stream-prefetch`, 16 windows in the build that
/// measured this) against a per-connection budget of
/// `--inflight` (8) parts. Once those are held, the pre-flight queued behind
/// them for the full [`PRIME_GATE_WAIT_SECS`] and answered `503 parts busy`; the
/// app then restarted the download from byte 0 and never reached audio.
///
/// Reproduced on an idle desktop server with one command ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â
/// `node tools/probe_music_ranges.mjs --bodies 10 --read-mb 12` ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â which answered
/// `head bytes=65536-1048575 -> HTTP 503 110B ttfb 12050ms` on every run.
///
/// A first byte is not negotiable against throughput: it is what the player is
/// waiting for before it can start at all, and it costs one or two parts, once
/// per request. So it draws from this pool instead of the streaming one. The
/// ceiling this raises is bounded and known: `inflight x workers` (32) body
/// parts plus at most `PRIME_PARTS` (12) pre-flights, each of which lives for one
/// part fetch.
///
/// 12, not 6, after MEASURED 2026-11-09 on the five-dyno fleet: `download
/// refused {"stage":"PARTS_BUSY"}` for four different players (libmpv, okhttp,
/// Chrome on a TV, BitChord) inside 25 s, every one at `attempt:1` ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the pool was
/// empty before the request arrived, and a cold dyno's part takes longer than the
/// 6 s window to come back.
pub const PRIME_PARTS: usize = 12;

fn prime_gate() -> &'static tokio::sync::Semaphore {
    static GATE: OnceLock<tokio::sync::Semaphore> = OnceLock::new();
    GATE.get_or_init(|| tokio::sync::Semaphore::new(PRIME_PARTS))
}

/// One in-flight prime per short code.
///
/// A player asks for ONE track with three ranges at once (`bytes=0-65535` for its
/// container sniff, `65536-1048575`, then the open-ended body), so every track
/// start used to fire three primes in the same instant ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â on top of the bodies
/// already streaming other tracks. MEASURED 2026-11-09 with the desktop server
/// and BitChord: with four tracks switching quickly, `TPHzRh`'s
/// `bytes=0-65535` waited the full [`PRIME_GATE_WAIT_SECS`] and answered
/// `503 parts busy`, and the app's answer to a 503 is to restart the download
/// from byte zero ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â which added another body and more primes. Serialising the
/// primes of one file is what breaks that cycle.
fn prime_lock(key: &str) -> Arc<tokio::sync::Mutex<()>> {
    static MAP: OnceLock<std::sync::Mutex<HashMap<String, Arc<tokio::sync::Mutex<()>>>>> =
        OnceLock::new();
    let map = MAP.get_or_init(|| std::sync::Mutex::new(HashMap::new()));
    let mut g = match map.lock() {
        Ok(g) => g,
        Err(poisoned) => poisoned.into_inner(),
    };
    if g.len() > 512 {
        g.clear();
    }
    g.entry(key.to_string())
        .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
        .clone()
}

/// One resolve, bounded ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â `None` when it outran the pre-flight's budget.
async fn resolve_bounded<F>(fut: F, what: &str) -> Option<Value>
where
    F: std::future::Future<Output = Value>,
{
    match tokio::time::timeout(
        std::time::Duration::from_secs(PREFLIGHT_RESOLVE_SECS),
        fut,
    )
    .await
    {
        Ok(v) => Some(v),
        Err(_) => {
            log(
                "resolve exceeded the pre-flight budget - treating the origin as busy",
                &serde_json::json!({"what": what, "secs": PREFLIGHT_RESOLVE_SECS}),
            );
            None
        }
    }
}

/// Records that `file_id` served real bytes, so the next Range trusts it.
///
/// `verified_at` used to be written only when a whole body finished, and that is
/// a trap for any player that opens several ranges and abandons them. MEASURED
/// 2026-11-09 with BitChord on a 50 MB FLAC:
///
/// ```text
/// cached file_id refused as stale {resolved_age_s:73, verified_age_s:-1}
/// download served by bot           ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¦ only the prime arrived
/// download attempt failed          FILE_REFERENCE_EXPIRED (400)
/// ```
///
/// No body ever completed, so no id ever became verified, so every id stayed on
/// the 60 s window, so the next range 61 s later dropped it and asked the origin
/// for a NEW `file_reference` ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â which invalidates the one the body still
/// streaming is using. Recoding the proof at the PRIME breaks that loop at the
/// first byte instead of at the last. The write is skipped when the entry is
/// already verified for this exact id: every request primes, and a cache write
/// per request is not free.
fn mark_reference_verified(
    short_code: &str,
    bot_id: &str,
    file_id: &str,
    file_size: u64,
    file_name: &str,
) {
    if short_code.is_empty() || bot_id.is_empty() || file_id.is_empty() {
        return;
    }
    let mut merged = resolve_shortcode_cached(short_code, bot_id)
        .unwrap_or_else(|| Value::Object(serde_json::Map::new()));
    if !merged.is_object() {
        merged = Value::Object(serde_json::Map::new());
    }
    let already = merged.get("verified_at").and_then(|v| v.as_i64()).unwrap_or(0) > 0
        && merged.get("file_id_mt").and_then(|v| v.as_str()) == Some(file_id);
    if already {
        return;
    }
    merged["file_id_mt"] = Value::String(file_id.to_string());
    if file_size > 0 {
        merged["file_size"] = serde_json::json!(file_size);
    }
    // An expired reference invalidates the cached row before the refresh.
    // The refreshed origin answer carries an id and size only, while
    // `save_resolve_cache` refuses to persist metadata-less rows. Carry the
    // already-known name into the row, otherwise the proven id is dropped and
    // the next Range repeats the expired-fetch cycle forever.
    let has_name = !jstr(&merged, "title").is_empty() || !jstr(&merged, "file_name").is_empty();
    if !has_name && !file_name.trim().is_empty() {
        merged["file_name"] = Value::String(file_name.trim().to_string());
    }
    merged["verified_at"] = serde_json::json!(now());
    save_resolve_cache(short_code, bot_id, &merged);
}

/// Record a mid-body refresh under the bot that owns the new reference.
/// Each bot's cache row must only ever receive ids minted for that bot.
fn remember_refreshed_id(
    refreshed: &std::sync::Mutex<HashMap<String, String>>,
    bot: &str,
    new_id: &str,
) {
    if bot.is_empty() || new_id.is_empty() {
        return;
    }
    if let Ok(mut current) = refreshed.lock() {
        current.insert(bot.to_string(), new_id.to_string());
    }
}

fn prime_split(want: u64) -> (u64, Option<(u64, u64)>) {
    let want = want.min(crate::telegram::MB);
    if want <= crate::telegram::MAX_CHUNK {
        return (want, None);
    }
    (want, Some((crate::telegram::MAX_CHUNK, want - crate::telegram::MAX_CHUNK)))
}

/// One fetch window, clamped so it never asks past the last byte. A window that
/// over-runs EOF makes Telegram error and the body dies short of the
/// `Content-Length` already sent.
///
/// How many times one window inside a LIVE BODY is retried before the body is
/// given up. Small on purpose: this covers a blip, not a dead file.
pub const BODY_WINDOW_ATTEMPTS: u32 = 3;

/// How long ONE part may hang before the lane fails it over.
///
/// Applied INSIDE [`fetch_part_windowed`], around the fetch itself, so the
/// deadline is owned by the same code that knows which connection it belongs to:
/// a timeout wrapped around the call drops the future, and a dropped future only
/// releases its window slot ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â it never records a rejection against the
/// connection, which is why a DC that stalled every part could not be parked.
pub const PART_FETCH_TIMEOUT_SECS: u64 = 30;

/// Default no-byte guard for a whole response body.
///
/// The body's inner fetch has a 30 s part deadline, then a retry can wait for a
/// part slot before its next attempt. Aborting at 20 s killed the future before
/// that deadline could report, release its slot and fail over to another lane,
/// leaving the player with a truncated HTTP body. Keep the outer guard longer
/// than one fetch deadline plus one queue window so the recovery ladder gets to
/// run; `RR_STREAM_STALL_MS` remains an explicit operator override.
pub const STREAM_STALL_TIMEOUT_SECS: u64 = PART_FETCH_TIMEOUT_SECS + FILE_WINDOW_QUEUE_WAIT_SECS + 5;

/// Does this error mean the bot's SESSION is broken rather than its network?
///
/// MEASURED 2026-11-09 from the live log, `web.3`: `download stream aborted
/// mid-body {"error":"AUTH_BYTES_INVALID (400)","short_code":"XPkhD3"}` twice for
/// the same track. Telegram is saying the auth key itself is bad ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â a retry, a
/// reconnect and a worker rotation all change nothing, and the bot then poisons
/// every stream it is picked for.
fn is_auth_failure(message: &str) -> bool {
    const NEEDLES: [&str; 5] = [
        "AUTH_BYTES_INVALID",
        "AUTH_KEY_UNREGISTERED",
        "AUTH_KEY_INVALID",
        "SESSION_REVOKED",
        "USER_DEACTIVATED",
    ];
    NEEDLES.iter().any(|n| message.contains(n))
}

/// Is this bot's session known to be broken? (`bad_session` cache, 30 min.)
fn session_is_bad(bot: &str) -> bool {
    !bot.is_empty() && crate::cache::get("bad_session", bot).is_some()
}

/// Quarantine a bot whose auth key Telegram rejected.
///
/// The window is long because a bad key only heals by logging in again, and
/// 30 minutes is the same order as the resolve cache: a stream that lands on it
/// meanwhile would fail for no reason the user can see.
fn mark_session_bad(bot: &str, why: &str) {
    if bot.is_empty() {
        return;
    }
    crate::cache::put(
        "bad_session",
        bot,
        &serde_json::json!({"at": now(), "why": why}),
        1800,
        0,
    );
    log(
        "bot session marked bad - it will not be picked again for 30 min",
        &serde_json::json!({"bot_id": bot, "why": why}),
    );
}

/// The answer for a pre-flight that ran out of attempts: `(status, reason,
/// Retry-After)`.
///
/// A DEAD REFERENCE IS NOT A DEAD FILE. `file_reference` values are minted per
/// send and expire; when every attempt in the ladder still ends in
/// `FILE_REFERENCE_EXPIRED (400)` the ROW IS FINE and a resolve seconds later
/// returns a working reference. MEASURED 2026-11-09 from the live log, after the
/// part-budget work landed: two music files (`Bring Me The Horizon LosT.flac`,
/// `02.Jangan.Pernah.Berubah.flac`) reached the client as **410** in one window ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â
/// and a player treats 410 as "deleted" and never asks again, which is the last
/// way a healthy lossless row still looked unplayable.
///
/// So a dead reference answers `503` + `Retry-After: 2`: retryable, and short
/// enough that the player's own retry lands inside the resolve's wake-up. A bare
/// transport/unknown failure stays `500` with no `Retry-After` ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â that one is not
/// a promise that a retry will help.
fn giveup_status(err: &crate::telegram::GramErr) -> (u16, &'static str, Option<u64>) {
    if err.file_reference {
        (503, "FILE_REFERENCE_EXPIRED", Some(2))
    } else if err.message.starts_with(PART_STALL_PREFIX)
        || err.message.contains("SenderPoolRunner was dropped")
    {
        // The wire dropped the part, the FILE is fine, and the next attempt lands
        // on a different DC connection: retryable, with its own stage so a report
        // does not read "deleted" or "busy" for a transport fault.
        //
        // The second clause is grammers' other shape for the same event: a
        // sender-pool runner torn down mid-retry, phrased with none of the TCP
        // words `is_transport_reset()` looks for, so it fell through to the
        // fatal 500 ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the one status a player never retries.
        (503, "UPSTREAM_STALL", Some(2))
    } else {
        (500, "DOWNLOAD_FAILED", None)
    }
}

fn window(p: u64, want: u64, file_size: u64) -> Option<(u64, u64)> {
    let avail = file_size.saturating_sub(p);
    let w = want.min(avail);
    (w > 0).then_some((p, w))
}

/// How many Telegram parts one response keeps in flight: `--stream-prefetch` /
/// `PM_STREAM_PREFETCH`, clamped to 1..=[`MAX_STREAM_PREFETCH`].
///
/// WHY a read-ahead exists at all, and WHY it is a PART count: a part is capped at
/// [`crate::telegram::MAX_CHUNK`] (512 KB) by grammers' parser, so at ~1 s per
/// round trip a response that fetches one part at a time moves ~0.5 MB/s however
/// fast the bot's pipe is ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â measured here on a 2160p ZIP entry, 4 MB range:
/// **0.31 MB/s** sequentially, against 3.74 MB/s aggregate for FOUR concurrent
/// streams on the same single bot. The bot was never the ceiling. So several parts
/// of the SAME response stay in flight and are emitted in file order.
///
/// 20 is MadelineProto's number, not a guess: `Settings/Files.php` sets
/// `downloadParallelChunks = 20`, spread over `maxMediaSocketCount = 10` sockets at
/// `MAX_FILE_REQUESTS_PER_SOCKET = 2` each. Our equivalent budget is
/// `--workers x --inflight` (16 x 2 = 32 at the defaults), enforced by the
/// per-connection gate and the bot's learned window: this is only how much ONE
/// response ASKS for, and those gates decide how much it gets.
///
/// **The part size is not tunable.** grammers' parser asserts
/// `len < MessageContainer::MAXIMUM_SIZE`
/// ([`grammers-mtproto-0.11.0/src/manual_tl.rs:75`](C:/Users/ewangtlex/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/grammers-mtproto-0.11.0/src/manual_tl.rs:75)),
/// where that limit is `1_044_456 - SIZE_OVERHEAD`, so a FULL 1 MB
/// `upload::GetFile` reply aborts the connection's runner
/// (`SenderPoolRunner was dropped during retry at send`) and 512 KB
/// (`telegram::MAX_CHUNK`) is a hard ceiling. MadelineProto's 1 MB parts ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the
/// reason the PHP build felt faster ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â are out of reach without a custom MTProto
/// client, so concurrency is the only lever here.
///
/// Measured on a phone (OnePlus CPH2581, 32 MB range mid-file, same 4K MKV):
/// `1 x 8` (the old defaults) **0.81 MB/s**; `4 x 8` 1.44; `8 x 8` 1.56;
/// `1 x 32` 1.40-1.62; `8 x 32` 1.46-1.82; `16 x 32` 1.40 (over-subscribed).
/// **Depth is not a reliable knob on its own**: measured on a phone (OnePlus
/// CPH2581, 32 MB range, same 4K MKV) `1 x 8` gave **0.81 MB/s**, `8 x 8` 1.56,
/// `8 x 32` 1.46-1.82, and one deeper-pipeline run measured 1.93 MB/s while the
/// next measured 0.52 ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â the phone's Telegram path varies far more than the depth
/// helps. What a depth CAN fix is the latency-bound single response measured
/// above; what it must not do is overrun the sockets, which is why `1` stays a
/// supported setting and the gates still decide the real concurrency.
/// `PM_PIPELINE` remains as the pre-2026-11-26 name for this knob (see
/// [`stream_prefetch()`]).
///
/// **12, not MadelineProto's 20** (MEASURED 2026-12-01, this box, 1247 MB file,
/// three 60 s reads per cell). A response asking for 20 against a 20-part window
/// owns the DC's whole tolerance, so a seek has to wait for silence to end:
///
/// | ask | sequential | seek TTFB | seek failures |
/// |---|---|---|---|
/// | 20 | 5.41 MB/s | 3.3Ã¢â‚¬â€œ6.8 s | 2 Ãƒâ€” 503 in an earlier run |
/// | **12** | **4.62 MB/s** | **1.0Ã¢â‚¬â€œ2.9 s** | 0 |
/// | 8 | 3.25 MB/s | 1.4Ã¢â‚¬â€œ1.9 s | 0 |
///
/// 12 keeps 86 % of the sequential rate and gives seeks a slot to land in; the
/// reserve in [`FILE_WINDOW_PREFLIGHT_RESERVE`] protects the rest.
pub const DEFAULT_STREAM_PREFETCH: usize = 12;

/// Upper clamp for [`stream_prefetch()`]. Past the process part budget
/// (`workers x inflight`) a larger ask only queues inside the same gates, so the
/// knob stops here instead of pretending to buy concurrency the sockets lack.
pub const MAX_STREAM_PREFETCH: usize = 32;

static STREAM_PREFETCH: OnceLock<usize> = OnceLock::new();

/// The one place the accepted range is applied, so the flag, the environment and
/// the tests cannot disagree about it.
fn clamp_prefetch(parts: usize) -> usize {
    parts.clamp(1, prefetch_ceiling())
}

/// How many parts one response may ask for.
///
/// One lane owns `workers x inflight` parts (32 at the defaults), and a response
/// may ask for as many as the lanes it can use. Clamping every install at 32 was
/// why a four-lane body stalled: `buffered(32)` spread over four lanes is 8 parts
/// each ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â exactly where each lane's learned window stopped growing, because that
/// window only grows while it is FULL. MEASURED 2026-11-27: at prefetch 32 the
/// four lanes sat at windows of 8-18 and one response did 21-23 MB/s; the depth
/// was capping the lanes, not Telegram.
fn prefetch_ceiling() -> usize {
    let lanes = crate::lanes::registry()
        .map(|r| r.lanes().len())
        .unwrap_or(1)
        .max(1);
    MAX_STREAM_PREFETCH.saturating_mul(lanes)
}

/// Publish `--stream-prefetch` from `main`, which parses the flag and
/// `PM_STREAM_PREFETCH` once at boot (the banner prints what was accepted).
///
/// The value is stored UNCLAMPED: the ceiling depends on how many api_id lanes
/// the process publishes, which happens after this call.
pub fn set_stream_prefetch(parts: usize) {
    let _ = STREAM_PREFETCH.set(parts.max(1));
}

/// The read-ahead depth in PARTS. Read per body, so a `--stream-prefetch 1` run
/// and a default run can be compared without a rebuild.
fn stream_prefetch() -> usize {
    let asked = match STREAM_PREFETCH.get() {
        Some(parts) => *parts,
        // No `main` (a unit test, a probe): the environment is the whole
        // contract, and `PM_PIPELINE` keeps working as this knob's older name.
        None => crate::storage::env("PM_STREAM_PREFETCH")
            .or_else(|| crate::storage::env("PM_PIPELINE"))
            .and_then(|v| v.trim().parse::<usize>().ok())
            .unwrap_or(DEFAULT_STREAM_PREFETCH),
    };
    asked.clamp(1, prefetch_ceiling())
}
use crate::telegram::{DocTarget, prepare_file_target};
use crate::AppState;

/* ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ payload ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ */

pub fn decode_download_payload(payload: &str) -> Value {
    let mut s = payload.replace('-', "+").replace('_', "/");
    while s.len() % 4 != 0 {
        s.push('=');
    }
    match STANDARD.decode(s) {
        Ok(bytes) => serde_json::from_slice::<Value>(&bytes)
            .ok()
            .filter(|v| v.is_object())
            .unwrap_or_else(|| Value::Object(serde_json::Map::new())),
        Err(_) => Value::Object(serde_json::Map::new()),
    }
}

/// `fd_extract_download_payload_from_path()`: skip a segment that is a media name.
pub fn extract_payload_from_path(path: &str) -> String {
    let rest = match path.strip_prefix("/api/download/") {
        Some(r) => r,
        None => return String::new(),
    };
    let segment = rest.split('/').next().unwrap_or("");
    if segment.is_empty() {
        return String::new();
    }
    let decoded = percent_decode(segment);
    let ext = decoded
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    if is_media_extension(&ext) {
        return String::new();
    }
    decoded
}

/// Known media extensions.
pub const MEDIA_EXTS: [&str; 19] = [
    "mp4", "m4v", "mkv", "webm", "avi", "mov", "ts", "m2ts", "flv", "wmv", "3gp", "mpg", "mpeg",
    "mp3", "m4a", "flac", "wav", "ogg", "opus",
];

/// Known non-media extensions (software, installers, archives, documents).
/// Downloads matching these extensions are legitimate non-media files and MUST NEVER
/// be flagged as disguised binaries.
pub const NON_MEDIA_EXTS: [&str; 27] = [
    "exe", "msi", "bat", "cmd", "bin", "apk", "xapk", "apks", "zip", "rar", "7z", "tar",
    "gz", "bz2", "xz", "iso", "dmg", "pkg", "deb", "rpm", "pdf", "epub", "txt", "doc", "docx",
    "srt", "vtt",
];

pub fn is_media_extension(ext: &str) -> bool {
    let lower = ext.to_ascii_lowercase();
    MEDIA_EXTS.contains(&lower.as_str())
}

/// Check if a download target claims to be video or audio media.
pub fn is_media_target(file_name: &str, mime: &str) -> bool {
    let ext = file_name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();

    if NON_MEDIA_EXTS.contains(&ext.as_str()) {
        return false;
    }

    is_media_extension(&ext)
        || mime.starts_with("video/")
        || mime.starts_with("audio/")
        || mime == "application/x-matroska"
}

/// Detect if a file claiming to be video/audio is actually an executable binary (Windows PE, Linux ELF, Mach-O).
/// Returns true ONLY when the file claims to be media AND the header bytes prove it is an executable binary.
pub fn is_disguised_executable(buf: &[u8], file_name: &str, mime: &str) -> bool {
    if buf.len() < 4 {
        return false;
    }

    if !is_media_target(file_name, mime) {
        return false;
    }

    // 1. Windows PE / DOS binary: starts with 'M','Z'
    if buf[0] == b'M' && buf[1] == b'Z' {
        if buf.len() >= 0x40 {
            let pe_offset = u32::from_le_bytes([buf[0x3C], buf[0x3D], buf[0x3E], buf[0x3F]]) as usize;
            if pe_offset + 4 <= buf.len() && &buf[pe_offset..pe_offset + 4] == b"PE\0\0" {
                return true;
            }
        }
        let haystack = &buf[..buf.len().min(512)];
        if haystack.windows(12).any(|w| w == b"This program") {
            return true;
        }
        // Claimed video file starting with MZ header is a disguised binary
        return true;
    }

    // 2. Linux ELF binary: \x7fELF
    if buf.len() >= 4 && &buf[0..4] == b"\x7fELF" {
        return true;
    }

    // 3. macOS Mach-O binary
    if buf.len() >= 4 {
        let magic = u32::from_be_bytes([buf[0], buf[1], buf[2], buf[3]]);
        if matches!(magic, 0xFEEDFACE | 0xFEEDFACF | 0xCEFAEDFE | 0xCFFAEDFE | 0xCAFEBABE) {
            return true;
        }
    }

    false
}

/// Asynchronously report a flagged/malicious file to WordPress REST API for soft-deletion from the index.
pub fn report_and_delete_flagged_file(short_code: &str, file_name: &str, reason: &str, bot_id: &str) {
    if short_code.trim().is_empty() {
        return;
    }
    let sc = short_code.trim().to_string();
    let fn_ = file_name.to_string();
    let r = reason.to_string();
    let b = bot_id.to_string();
    tokio::spawn(async move {
        let url = format!("{}/delete-file", crate::config::wp_api_base());
        let params = vec![
            ("short_code".to_string(), sc.clone()),
            ("file_name".to_string(), fn_),
            ("reason".to_string(), r),
            ("bot_id".to_string(), b),
        ];
        let res = crate::httpc::http_json(&url, &params, "POST", 10).await;
        log(
            "flagged file deletion reported to origin",
            &serde_json::json!({
                "short_code": sc,
                "response": res,
            }),
        );
    });
}

pub fn is_public_download_path(path: &str) -> bool {
    path == "/api/download" || path.starts_with("/api/download/")
}

pub fn percent_decode(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hexval(bytes[i + 1]), hexval(bytes[i + 2])) {
                out.push(h * 16 + l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).to_string()
}

fn hexval(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

fn percent_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

/* ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ Range ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ */

#[derive(Debug, Clone, Copy)]
pub struct ByteRange {
    pub start: u64,
    pub end: u64,
}

pub fn parse_range_header(header: &str, size: u64) -> Option<ByteRange> {
    if size == 0 {
        return None;
    }
    let spec = header.trim().strip_prefix("bytes=")?;
    let (raw_start, raw_end) = spec.split_once('-')?;
    let raw_start = raw_start.trim();
    let raw_end = raw_end.trim();
    if raw_start.is_empty() && raw_end.is_empty() {
        return None;
    }
    if raw_start.is_empty() {
        let n: u64 = raw_end.parse().ok()?;
        if n == 0 {
            return None;
        }
        let start = size.saturating_sub(n);
        return Some(ByteRange {
            start,
            end: size - 1,
        });
    }
    let start: u64 = raw_start.parse().ok()?;
    if start >= size {
        return None;
    }
    let mut end: u64 = if raw_end.is_empty() {
        size - 1
    } else {
        raw_end.parse().unwrap_or(size - 1)
    };
    if end >= size {
        end = size - 1;
    }
    if end < start {
        return None;
    }
    Some(ByteRange { start, end })
}

/* ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ mime / filename helpers ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ */

pub fn mime_by_ext(ext: &str) -> Option<&'static str> {
    Some(match ext {
        "mp4" | "m4v" => "video/mp4",
        "mkv" => "video/x-matroska",
        "webm" => "video/webm",
        "avi" => "video/x-msvideo",
        "mov" => "video/quicktime",
        "ts" | "m2ts" => "video/mp2t",
        "flv" => "video/x-flv",
        "wmv" => "video/x-ms-wmv",
        "3gp" => "video/3gpp",
        "mpg" | "mpeg" => "video/mpeg",
        "mp3" => "audio/mpeg",
        "m4a" => "audio/mp4",
        "flac" => "audio/flac",
        "wav" => "audio/wav",
        "ogg" => "audio/ogg",
        "opus" => "audio/opus",
        _ => return None,
    })
}

pub fn ext_by_mime(mime: &str) -> &'static str {
    match mime {
        "video/mp4" => "mp4",
        "video/x-matroska" => "mkv",
        "video/webm" => "webm",
        "video/x-msvideo" => "avi",
        "video/quicktime" => "mov",
        "video/mp2t" => "ts",
        "video/x-flv" => "flv",
        "video/mpeg" => "mpg",
        "audio/mpeg" => "mp3",
        "audio/mp4" => "m4a",
        "audio/flac" => "flac",
        "audio/ogg" => "ogg",
        _ => "mp4",
    }
}

fn ext_of(name: &str) -> String {
    name.rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default()
}

/// `fd_guess_video_mime()`.
pub fn guess_video_mime(file_name: &str, mime: &str) -> String {
    let m = mime.trim().to_ascii_lowercase();
    if !m.is_empty() && m.contains('/') && !m.contains(' ') {
        if m == "application/octet-stream" {
            return mime_by_ext(&ext_of(file_name))
                .unwrap_or("application/octet-stream")
                .to_string();
        }
        return m;
    }
    mime_by_ext(&ext_of(file_name))
        .unwrap_or("application/octet-stream")
        .to_string()
}

/// `fd_stremio_stream_filename()`.
pub fn stream_filename(file_name: &str, mime: &str) -> String {
    let mut name: String = file_name
        .chars()
        .map(|c| match c {
            '\\' | '/' | ':' | '*' | '?' | '"' | '<' | '>' | '|' | '\r' | '\n' => '_',
            other => other,
        })
        .collect();
    name = name.trim().to_string();
    if name.is_empty() {
        name = "video".to_string();
    }
    let ext = ext_of(&name);
    if mime_by_ext(&ext).is_none() {
        let want = ext_by_mime(&guess_video_mime(&name, mime));
        return format!("{}.{}", name, want);
    }
    name
}

/* ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ handler ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ */

fn jstr(v: &Value, key: &str) -> String {
    v.get(key).and_then(|x| x.as_str()).unwrap_or("").trim().to_string()
}

fn jnum(v: &Value, key: &str) -> u64 {
    v.get(key)
        .and_then(|x| match x {
            Value::Number(n) => n.as_u64(),
            Value::String(s) => s.parse::<u64>().ok(),
            _ => None,
        })
        .unwrap_or(0)
}

/// The origin's file-reference SOURCE anchor for a resolve row:
/// `(peer_id, message_id, updated_at, bot_id)`.
///
/// This is the message the media lives in, so an expired `file_reference` can be
/// re-read instead of re-sent. All zero when this bot never received the file ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â
/// then no read is possible and only a send can mint a new reference.
fn src_anchor_of(v: &Value) -> (u64, u64, u64, u64) {
    (
        jnum(v, "src_peer_id"),
        jnum(v, "src_message_id"),
        jnum(v, "src_updated_at"),
        jnum(v, "src_bot_id"),
    )
}

/* ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ diagnostics ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ */

/// Record a request the client is about to see fail.
///
/// `http_status` is the number the PLAYER renders verbatim ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â Nuvio shows
/// `HTTP 400 Bad Request [ERROR_CODE_IO_BAD_HTTP_STATUS]` and nothing else ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â so
/// it is what turns a screenshot back into a request. It is also the field the
/// old incidents never carried: the two **400** payload refusals below left no
/// trace at all, which is why "the stream source is blocked or restricted" was
/// unanswerable. The token is never stored; `token_url` is only a bool.
fn record_refusal(
    ctx: &ReqCtx,
    started: std::time::Instant,
    status: u16,
    stage: &str,
    message: &str,
    short_code: &str,
    extra: Value,
) {
    let mut info = serde_json::json!({
        "http_status": status,
        "stage": stage,
        "range": ctx.hdr("range"),
        "user_agent": ctx.hdr("user-agent"),
        "client_platform": ctx.hdr("x-client-platform"),
        "token_url": !crate::auth::auth_token_from_request(ctx).is_empty(),
        "tunneled": !ctx.hdr("cf-ray").is_empty(),
        "elapsed_ms": started.elapsed().as_millis() as u64,
    });
    if let (Some(dst), Some(src)) = (info.as_object_mut(), extra.as_object()) {
        for (k, v) in src {
            dst.insert(k.clone(), v.clone());
        }
    }
    crate::diagnostics::record_throttled(
        "playback_incident",
        &format!("download refused (HTTP {status})"),
        message,
        stage,
        short_code,
        info,
    );
    log(
        "download refused",
        &serde_json::json!({
            "http_status": status,
            "stage": stage,
            "short_code": short_code,
            "range": ctx.hdr("range"),
            "user_agent": ctx.hdr("user-agent"),
        }),
    );
}

/// Answer a per-client abuse refusal (`ratelimit`).
///
/// Always `429` + `Retry-After`: a player reads `5xx` and `404` as fatal and never
/// retries, while `403` reads as "your account is gone" ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â AGENTS.md is explicit that
/// a rate limit must answer 429. `Retry-After` is what makes a well-behaved client
/// back off instead of hammering, which would keep its own budget spent.
fn refuse_limit(
    ctx: &ReqCtx,
    started: std::time::Instant,
    refusal: crate::ratelimit::Refusal,
    short_code: &str,
) -> Response {
    REFUSED_429.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let retry = refusal.retry_after.max(1);
    record_refusal(
        ctx,
        started,
        429,
        refusal.error,
        refusal.message,
        short_code,
        serde_json::json!({"retry_after": retry}),
    );
    let body = serde_json::json!({
        "ok": 0,
        "error": refusal.error,
        "message": refusal.message,
        "retry_after": retry,
    });
    Response::builder()
        .status(StatusCode::TOO_MANY_REQUESTS)
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::RETRY_AFTER, retry.to_string())
        .body(Body::from(serde_json::to_vec(&body).unwrap_or_default()))
        .unwrap_or_else(|_| json_response(429, &body))
}

/// What an empty resolve MEANS.
///
/// A short_code that resolved to nothing is the client's fault only when the origin
/// ANSWERED. When it never answered ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â DNS, TCP, timeout ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the fault is upstream, and
/// saying so is the whole difference between a recoverable stream and a dead one:
/// ExoPlayer retries a `5xx` on its own, while it renders a `400` verbatim as
/// `HTTP 400 Bad Request [ERROR_CODE_IO_BAD_HTTP_STATUS]` and gives up. Measured on a
/// phone (2026-11-02) where the origin timed out: every play showed exactly that 400.
///
/// ponytail: reads the 20 s origin gate, so a genuine miss arriving right after an
/// outage also answers 503 for at most those 20 s ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the retry gets the real 400/404.
fn resolve_busy_wait(v: &Value) -> Option<i64> {
    let retry = jnum(v, "retry_after");
    if retry > 0 {
        return Some(retry.clamp(2, 30) as i64);
    }
    let text = v.get("message").and_then(|x| x.as_str()).unwrap_or("").to_ascii_lowercase();
    if text.contains("busy")
        || text.contains("flood")
        || text.contains("rate limit")
        || text.contains("rate cap")
        || text.contains("retry")
    {
        return Some(5);
    }
    None
}

fn empty_resolve_refusal(_origin_down_secs: i64) -> (u16, &'static str, &'static str) {
    (
        503,
        "ORIGIN_BUSY",
        "The origin could not resolve this file. Retry shortly.",
    )
}

pub fn plan_download_candidates(
    bot_id: &str,
    short_code: &str,
    active_bot: &str,
    picked_bot_id: Option<&str>,
    pool_bot_ids: &[String],
    usable: impl Fn(&str) -> bool,
) -> (String, Vec<String>) {
    let bot_bound = !bot_id.is_empty();
    let mut candidates: Vec<String> = Vec::new();
    if !bot_bound && !short_code.is_empty() {
        if let Some(id) = picked_bot_id {
            // Enforced here and not only in `pick_pool_bot()`: a suggestion that
            // cannot serve must never become candidate #1, because `chosen_bot`
            // takes the head of this list.
            if !id.is_empty() && usable(id) {
                candidates.push(id.to_string());
            }
        }
    }
    if !active_bot.is_empty() && !candidates.contains(&active_bot.to_string()) && usable(active_bot) {
        candidates.push(active_bot.to_string());
    }
    if !bot_id.is_empty() && !candidates.contains(&bot_id.to_string()) && usable(bot_id) {
        candidates.push(bot_id.to_string());
    }
    // Pool bots are only useful when the payload does not name one; with a
    // bound bot they would download with a foreign file_id and 410.
    if !bot_bound {
        for id in pool_bot_ids {
            if !id.is_empty() && !candidates.contains(id) && usable(id) {
                candidates.push(id.clone());
            }
        }
    }
    if candidates.is_empty() {
        let fallback = if active_bot.is_empty() { bot_id.to_string() } else { active_bot.to_string() };
        candidates.push(fallback);
    }
    let chosen_bot = if bot_id.is_empty() || !usable(bot_id) {
        candidates.first().cloned().unwrap_or_default()
    } else {
        bot_id.to_string()
    };
    (chosen_bot, candidates)
}

/// Wall-clock second this process started.
///
/// A Telegram `file_reference` is bound to the session that minted it, so an id
/// stamped before this instant cannot be used by this process at all ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the
/// session that owned it is gone. Lazily fixed at the first download, which is
/// also the first moment the value matters.
fn boot_at() -> i64 {
    static BOOT: std::sync::OnceLock<i64> = std::sync::OnceLock::new();
    *BOOT.get_or_init(now)
}

/// Public mode opens the whole addon surface; a node can open just downloads.
/// The rest of the server stays behind its normal private-mode gate.
fn download_allowed(addon_open: bool, authenticated: bool, node_public: bool) -> bool {
    addon_open || authenticated || node_public
}

/* ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ split (byte-concatenated) streams ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ */

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Container {
    Matroska,
    Mp4,
}

impl Container {
    fn mime(self) -> &'static str {
        match self {
            Container::Matroska => "video/x-matroska",
            Container::Mp4 => "video/mp4",
        }
    }

    fn ext(self) -> &'static str {
        match self {
            Container::Matroska => "mkv",
            Container::Mp4 => "mp4",
        }
    }
}

/// Sniff the container from the first bytes.
///
/// The origin's MIME cannot be trusted for split parts: the measured `.mkv.001`
/// row answers `application/zip`, and `stream_filename` then appends `.mp4`
/// because `ext_by_mime` has no ZIP arm. Four bytes decide it correctly.
fn sniff_container(head: &[u8]) -> Option<Container> {
    if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        return Some(Container::Matroska);
    }
    if head.len() >= 8 && &head[4..8] == b"ftyp" {
        return Some(Container::Mp4);
    }
    None
}

/// Give the name the extension its BYTES prove. Keeps the `.001`/`.part1`
/// marker: a part served alone is still only that part.
fn retype_media(file_name: &str, container: Container) -> (String, &'static str) {
    let lower = file_name.to_ascii_lowercase();
    if lower.ends_with(".webm") && container == Container::Matroska {
        return (file_name.to_string(), "video/webm");
    }
    let mime = container.mime();
    if lower.ends_with(&format!(".{}", container.ext())) {
        return (file_name.to_string(), mime);
    }
    let stem = file_name.rsplit_once('.').map(|(s, _)| s).unwrap_or(file_name);
    (format!("{}.{}", stem, container.ext()), mime)
}

#[derive(Debug, Clone)]
struct SplitPart {
    short_code: String,
    size: u64,
}

/// `parts: [{short_code, file_size}, ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¦]`, or `None` for an ordinary single file.
fn split_parts_from_payload(payload: &Value) -> Result<Option<Vec<SplitPart>>, String> {
    let Some(value) = payload.get("parts") else {
        return Ok(None);
    };
    let arr = value
        .as_array()
        .ok_or_else(|| "parts must be an array".to_string())?;
    if arr.len() < 2 {
        return Err("a joined stream needs at least two parts".to_string());
    }
    if arr.len() > 32 {
        return Err("too many parts for one joined stream".to_string());
    }
    let mut out = Vec::with_capacity(arr.len());
    for (i, p) in arr.iter().enumerate() {
        let code = p
            .get("short_code")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .trim();
        let size = p.get("file_size").and_then(|v| v.as_u64()).unwrap_or(0);
        if code.is_empty() {
            return Err(format!("part {} has no short_code", i + 1));
        }
        if size == 0 {
            return Err(format!("part {} has no file_size", i + 1));
        }
        // Telegram's own cap is 4 GB per document; 8 GiB leaves room for the
        // largest Premium upload without letting a crafted `?d=` payload drive
        // the window planner into a multi-terabyte plan.
        if size > 8 * 1024 * 1024 * 1024 {
            return Err(format!("part {} is larger than one Telegram document", i + 1));
        }
        out.push(SplitPart {
            short_code: code.to_string(),
            size,
        });
    }
    let total = out.iter().map(|p| p.size).sum::<u64>();
    if total > 512 * 1024 * 1024 * 1024 {
        return Err("joined stream is too large".to_string());
    }
    Ok(Some(out))
}

/// One Telegram read: `[skip, end)` of the returned buffer is the client's bytes,
/// and it starts at `pos` in part `part`.
#[derive(Debug, Clone, Copy)]
struct SplitWindow {
    part: usize,
    pos: u64,
    want: u64,
    skip: u64,
}

/// Map a byte range of the virtual file to part-local Telegram reads.
///
/// `pos` is rounded DOWN to 4096 because `fetch_range_gated` plans its chunk size
/// from `pos` and assumes it is aligned; the over-fetched prefix is carried in
/// `skip` and dropped when the window is written. Each window ends at the next
/// 1 MB boundary **in that part**, which is Telegram's `upload.getFile` rule.
fn split_windows(parts: &[SplitPart], start: u64, end: u64) -> Vec<SplitWindow> {
    const ALIGN: u64 = 4096;
    const MB: u64 = 1024 * 1024;
    let mut out = Vec::new();
    let mut cursor = start;
    let mut base = 0u64;
    for (i, part) in parts.iter().enumerate() {
        let part_start = base;
        let part_end = base + part.size - 1;
        base += part.size;
        if cursor > part_end {
            continue;
        }
        // The requested range ends before this part: every later part starts
        // after it too, so stop. Without this, `seg_end < part_start` underflows
        // and the loop walks to u64::MAX (caught by the guard below).
        if cursor > end {
            break;
        }
        let seg_start = cursor.max(part_start);
        let seg_end = end.min(part_end);
        if seg_start > seg_end {
            continue;
        }
        let mut s = seg_start - part_start;
        let e = seg_end - part_start;
        let mut guard = 0usize;
        while s <= e {
            guard += 1;
            let skip = s % ALIGN;
            let pos = s - skip;
            let to_boundary = MB - (pos % MB);
            let want = (e - pos + 1).min(to_boundary).min(MB);
            assert!(
                guard <= 1_000_000,
                "split window plan ran away: part={i} s={s} e={e} pos={pos} want={want} skip={skip}"
            );
            if want > skip {
                out.push(SplitWindow {
                    part: i,
                    pos,
                    want,
                    skip,
                });
            }
            s = pos + want;
        }
        cursor = part_end + 1;
    }
    out
}

/// Cut a single-file window plan into the PARTS `upload::getFile` will really be
/// asked for, so the read-ahead depth counts parts instead of 1 MB windows.
///
/// The cut uses [`crate::telegram::plan_limit`] ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â the same function
/// `fetch_range_core()` itself uses ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â so each entry here is exactly ONE
/// `upload::getFile`, and handing it to `fetch_part_windowed()` cannot silently
/// turn into several 4 KB chunks. The BYTES are unchanged: same ranges, same
/// order, only scheduled further ahead. `1 MB window -> at most two 512 KB parts`,
/// which is why a depth in parts and the old depth in windows differ by ~2x.
fn plan_parts(plan: Vec<(u64, u64)>) -> Vec<(u64, u64)> {
    let mut out = Vec::with_capacity(plan.len() * 2);
    for (pos, want) in plan {
        let limit = crate::telegram::plan_limit(pos, want);
        let mut at = pos;
        let mut left = want;
        while left > 0 {
            let take = limit.min(left);
            out.push((at, take));
            at += take;
            left -= take;
        }
    }
    out
}

/// [`plan_parts()`] for a split plan: one `SplitWindow` per Telegram part. `skip`
/// (the bytes a 4096-aligned over-read carries) belongs to the FIRST part only.
fn split_plan_parts(plan: Vec<SplitWindow>) -> Vec<SplitWindow> {
    let mut out = Vec::with_capacity(plan.len() * 2);
    for w in plan {
        let limit = crate::telegram::plan_limit(w.pos, w.want);
        let mut at = w.pos;
        let mut left = w.want;
        let mut skip = w.skip;
        while left > 0 {
            let take = limit.min(left);
            out.push(SplitWindow {
                part: w.part,
                pos: at,
                want: take,
                skip,
            });
            skip = 0;
            at += take;
            left -= take;
        }
    }
    out
}

/// Resolve one part to a live `DocTarget`, once. The mutex is what makes a
/// background prefetch and a window that needs the same part share one resolve.
async fn ensure_split_target(
    i: usize,
    parts: &[SplitPart],
    targets: &[tokio::sync::Mutex<Option<DocTarget>>],
    bot_id: &str,
) -> Result<DocTarget, String> {
    let mut slot = targets[i].lock().await;
    if let Some(t) = slot.as_ref() {
        return Ok(t.clone());
    }
    let code = &parts[i].short_code;
    let mut res = resolve_shortcode_cached(code, bot_id).unwrap_or(Value::Null);
    let mut id = id_of(&res);
    if id.is_empty() {
        // Cheap rung first: `/resolve-files` answers a stored row for THIS bot in
        // ~200 ms and never relays. The list prewarm warms the sibling parts, so a
        // tap should not need the ladder at all ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â and when the origin has the row
        // but this process does not, the ladder was pure waste (measured 12.5 s on
        // one part before this).
        let cheap = tokio::time::timeout(
            std::time::Duration::from_secs(3),
            crate::resolve::warmup_resolve_batch(std::slice::from_ref(code), bot_id),
        )
        .await;
        if let Ok(w) = cheap {
            if let Some(row) = w.results.get(code) {
                if !id_of(row).is_empty() {
                    res = row.clone();
                    id = id_of(&res);
                }
            }
        }
    }
    if id.is_empty() {
        res = resolve_shortcode(code, bot_id, false).await;
        id = id_of(&res);
    }
    if id.is_empty() {
        return Err(format!("could not resolve part {}", code));
    }
    let target = prepare_file_target(&id, parts[i].size)?;
    *slot = Some(target.clone());
    Ok(target)
}

fn zip_bad() -> &'static std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>> {
    static B: std::sync::OnceLock<
        std::sync::Mutex<std::collections::HashMap<String, std::time::Instant>>,
    > = std::sync::OnceLock::new();
    B.get_or_init(|| std::sync::Mutex::new(std::collections::HashMap::new()))
}

/// Remember a part set that answered 415, so the next /stream list hides it.
fn mark_zip_bad(parts: &[SplitPart]) {
    let now = std::time::Instant::now();
    if let Ok(mut m) = zip_bad().lock() {
        m.retain(|_, t| t.elapsed().as_secs() < 3600);
        if m.len() >= 4096 {
            m.clear();
        }
        for p in parts {
            m.insert(p.short_code.clone(), now);
        }
    }
}

pub fn zip_marked_bad(code: &str) -> bool {
    zip_bad()
        .lock()
        .ok()
        .and_then(|m| m.get(code).copied())
        .map(|t| t.elapsed().as_secs() < 3600)
        .unwrap_or(false)
}

/// True when a split `.zip` group resolves to one stored, seekable entry.
/// Used by the stream list to hide rows that can only answer 415.
pub async fn zip_probe_ok(
    parts_in: &[(String, u64)],
    entry: Arc<crate::telegram::BotEntry>,
    bot_id: &str,
) -> bool {
    let parts: Arc<Vec<SplitPart>> = Arc::new(
        parts_in
            .iter()
            .map(|(code, size)| SplitPart {
                short_code: code.clone(),
                size: *size,
            })
            .collect(),
    );
    let sizes: Vec<u64> = parts.iter().map(|p| p.size).collect();
    let targets: Arc<Vec<tokio::sync::Mutex<Option<DocTarget>>>> =
        Arc::new((0..parts.len()).map(|_| tokio::sync::Mutex::new(None)).collect());
    let fetcher: crate::split_remux::Fetcher = {
        let entry = entry.clone();
        let parts = parts.clone();
        let targets = targets.clone();
        let bot = bot_id.to_string();
        Arc::new(move |index, pos, want| {
            let entry = entry.clone();
            let parts = parts.clone();
            let targets = targets.clone();
            let bot = bot.clone();
            async move {
                let mut target = ensure_split_target(
                    index,
                    parts.as_ref().as_slice(),
                    targets.as_ref().as_slice(),
                    &bot,
                )
                .await?;
                let mut attempt = 0u32;
                loop {
                    match fetch_part_windowed(&entry, &bot, &target, pos, want).await {
                        Ok(v) => return Ok(v),
                        Err(e) if e.file_reference && attempt == 0 => {
                            attempt += 1;
                            target = refresh_split_target(
                                index,
                                parts.as_ref().as_slice(),
                                targets.as_ref().as_slice(),
                                &bot,
                            )
                            .await?;
                        }
                        Err(e) => return Err(e.message),
                    }
                }
            }
            .boxed()
        })
    };
    let key = parts
        .iter()
        .map(|p| format!("{}:{}", p.short_code, p.size))
        .collect::<Vec<_>>()
        .join(",");
    crate::zip_split::probe_cached(key, sizes, fetcher)
        .await
        .map(|z| z.method == 0 && z.uncomp_size > 0)
        .unwrap_or(false)
}

/// Stored-entry ZIP passthrough: one HTTP body for the movie inside a split
/// `.zip.001` archive. `Range` maps to `entry.data_start + range.start`; the
/// central directory is read only for the probe (tail + CD + local header).
async fn serve_zip_split(
    requested_name: &str,
    parts: Arc<Vec<SplitPart>>,
    targets: Arc<Vec<tokio::sync::Mutex<Option<DocTarget>>>>,
    entry: Arc<crate::telegram::BotEntry>,
    bot_id: String,
    total_size: u64,
    stream_permit: Option<tokio::sync::OwnedSemaphorePermit>,
    limit_guard: Option<crate::ratelimit::Guard>,
    started: std::time::Instant,
    range_header: String,
) -> Response {
    let part_count = parts.len();
    let first_code = parts[0].short_code.clone();
    let sizes: Vec<u64> = parts.iter().map(|p| p.size).collect();

    let fetcher: crate::split_remux::Fetcher = {
        let entry = entry.clone();
        let parts = parts.clone();
        let targets = targets.clone();
        let bot = bot_id.clone();
        Arc::new(move |index, pos, want| {
            let entry = entry.clone();
            let parts = parts.clone();
            let targets = targets.clone();
            let bot = bot.clone();
            async move {
                let mut target = ensure_split_target(
                    index,
                    parts.as_ref().as_slice(),
                    targets.as_ref().as_slice(),
                    &bot,
                )
                .await?;
                let mut attempt = 0u32;
                loop {
                    match fetch_part_windowed(&entry, &bot, &target, pos, want).await {
                        Ok(v) => return Ok(v),
                        Err(e) if e.file_reference && attempt == 0 => {
                            attempt += 1;
                            target = refresh_split_target(
                                index,
                                parts.as_ref().as_slice(),
                                targets.as_ref().as_slice(),
                                &bot,
                            )
                            .await?;
                        }
                        Err(e) => return Err(e.message),
                    }
                }
            }
            .boxed()
        })
    };

    let cache_key = parts
        .iter()
        .map(|p| format!("{}:{}", p.short_code, p.size))
        .collect::<Vec<_>>()
        .join(",");
    let zip = match crate::zip_split::probe_cached(cache_key, sizes, fetcher).await {
        Ok(z) => z,
        Err(e) => {
            mark_zip_bad(parts.as_ref().as_slice());
            log(
                "split download: ZIP probe failed",
                &serde_json::json!({"error": e, "short_code": first_code, "parts": part_count}),
            );
            return json_response(
                415,
                &serde_json::json!({
                    "ok": 0,
                    "error": "ZIP_UNREADABLE",
                    "message": e,
                }),
            );
        }
    };
    if zip.method != 0 {
        mark_zip_bad(parts.as_ref().as_slice());
        log(
            "split download: ZIP entry is deflated",
            &serde_json::json!({
                "short_code": first_code,
                "entry": zip.name,
                "method": zip.method,
                "comp": zip.comp_size,
                "uncomp": zip.uncomp_size,
            }),
        );
        return json_response(
            415,
            &serde_json::json!({
                "ok": 0,
                "error": "ZIP_DEFLATED",
                "message": "This ZIP entry is deflated; only stored ZIP entries can be seeked on the fly.",
            }),
        );
    }

    let total = zip.uncomp_size;
    let range = if range_header.is_empty() {
        None
    } else {
        parse_range_header(&range_header, total)
    };
    if !range_header.is_empty() && range.is_none() {
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{}", total))
            .body(Body::empty())
            .unwrap_or_else(|_| json_response(500, &serde_json::json!({"ok": 0})));
    }
    let (start, end) = match range {
        Some(r) => (r.start, r.end),
        None => (0, total.saturating_sub(1)),
    };
    let total_req = end.saturating_sub(start) + 1;

    let ext = zip
        .name
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    let mime = mime_by_ext(&ext).unwrap_or("application/octet-stream");
    let joined_name = stream_filename(&zip.name, mime);

    let plan = split_windows(parts.as_ref().as_slice(), zip.data_start + start, zip.data_start + end);
    if plan.is_empty() && total_req > 0 {
        return json_response(
            500,
            &serde_json::json!({"ok": 0, "message": "ZIP window plan is empty"}),
        );
    }

    log(
        "zip split served",
        &serde_json::json!({
            "short_code": first_code,
            "parts": part_count,
            "archive_size": total_size,
            "entry": zip.name,
            "entry_size": zip.uncomp_size,
            "data_start": zip.data_start,
            "range": range_header,
            "windows": plan.len(),
            "elapsed_ms": started.elapsed().as_millis(),
        }),
    );

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let entry_task = entry.clone();
    let parts_task = parts.clone();
    let targets_task = targets.clone();
    let bot_task = bot_id.clone();
    let code_for_task = first_code.clone();
    let prefetch = stream_prefetch();
    // Schedule PARTS, not 1 MB windows ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â see [`split_plan_parts()`].
    let plan = split_plan_parts(plan);
    tokio::spawn(async move {
        let _stream_permit = stream_permit;
        let _limit_guard = limit_guard;
        let _activity = ActivityGuard::new(&ACTIVE_STREAMS);
        let _titles = TitleGuard::new(&code_for_task);

        let stream = futures_util::stream::iter(plan.into_iter().map(|w| {
            let entry = entry_task.clone();
            let parts = parts_task.clone();
            let targets = targets_task.clone();
            let bot = bot_task.clone();
            async move {
                let mut attempt = 0u32;
                loop {
                    let target = match ensure_split_target(
                        w.part,
                        parts.as_ref().as_slice(),
                        targets.as_ref().as_slice(),
                        &bot,
                    )
                    .await
                    {
                        Ok(t) => t,
                        Err(e) => return Err(e),
                    };
                    match fetch_part_windowed(&entry, &bot, &target, w.pos, w.want).await {
                        Ok(v) => return Ok((w, v)),
                        Err(e) => {
                            if e.file_reference && attempt == 0 {
                                attempt += 1;
                                let code = parts[w.part].short_code.clone();
                                // CHANGE 1: re-send the id this window already
                                // holds; the origin's forced re-mint only when
                                // that mint returns None.
                                let held = held_id(&code, &bot);
                                invalidate_resolve_cache(&code, &bot);
                                if let Ok(mut slot) = targets[w.part].try_lock() {
                                    *slot = None;
                                }
                                let fresh = resolve_shortcode_fresh_from(
                                    &code,
                                    &bot,
                                    Some(held.as_str()),
                                )
                                .await;
                                let id = id_of(&fresh);
                                if !id.is_empty() {
                                    if let Ok(t) = prepare_file_target(&id, parts[w.part].size) {
                                        *targets[w.part].lock().await = Some(t);
                                        continue;
                                    }
                                }
                            }
                            return Err(format!("part {} at {}: {}", w.part + 1, w.pos, e.message));
                        }
                    }
                }
            }
        }))
        .buffered(prefetch);

        futures_util::pin_mut!(stream);
        while let Some(item) = stream.next().await {
            if tx.is_closed() {
                return;
            }
            match item {
                Ok((w, data)) => {
                    let skip = w.skip.min(data.len() as u64) as usize;
                    if skip >= data.len() {
                        continue;
                    }
                    let out = Bytes::copy_from_slice(&data[skip..]);
                    if tx.send(Ok(out)).await.is_err() {
                        return;
                    }
                }
                Err(e) => {
                    log(
                        "zip split aborted mid-body",
                        &serde_json::json!({"error": e, "short_code": code_for_task}),
                    );
                    return;
                }
            }
        }
    });

    let mut builder = Response::builder()
        .status(if range.is_some() {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, total_req.to_string())
        .header(header::ACCEPT_RANGES, "bytes")
        .header(
            header::CONTENT_DISPOSITION,
            format!("inline; filename*=UTF-8''{}", percent_encode(&joined_name)),
        )
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(
            "Access-Control-Expose-Headers",
            "Accept-Ranges, Content-Range, Content-Length, Content-Type",
        )
        .header("X-Accel-Buffering", "no")
        .header("X-PM-Parts", part_count.to_string())
        .header("X-PM-Zip", "stored")
        .header("X-PM-Zip-Entry", &zip.name);
    if range.is_some() {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{}", start, end, total),
        );
    }
    let stream = ReceiverStream::new(rx).map(|item| match item {
        Ok(b) => Ok::<Bytes, std::io::Error>(b),
        Err(e) => Err(e),
    });
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| json_response(500, &serde_json::json!({"ok": 0, "message": "response build failed"})))
}

/// Serve the indexed B+ remux: exact length, `Accept-Ranges`, and a body that
/// regenerates only the clusters a `Range` asks for.
async fn serve_indexed_remux(
    index: Arc<crate::split_index::Index>,
    fetcher: crate::split_remux::Fetcher,
    requested_name: &str,
    code: String,
    stream_permit: Option<tokio::sync::OwnedSemaphorePermit>,
    limit_guard: Option<crate::ratelimit::Guard>,
    started: std::time::Instant,
    range_header: String,
) -> Response {
    let total = index.total;
    let range = if range_header.is_empty() {
        None
    } else {
        parse_range_header(&range_header, total)
    };
    if !range_header.is_empty() && range.is_none() {
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{}", total))
            .body(Body::empty())
            .unwrap_or_else(|_| json_response(500, &serde_json::json!({"ok": 0})));
    }
    let (start, end) = range
        .as_ref()
        .map(|r| (r.start, r.end))
        .unwrap_or((0, total.saturating_sub(1)));
    let total_req = end.saturating_sub(start) + 1;

    log(
        "indexed remux served",
        &serde_json::json!({
            "short_code": code,
            "total": total,
            "range": range_header,
            "clusters": index.clusters.len(),
            "elapsed_ms": started.elapsed().as_millis(),
        }),
    );

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let code_task = code.clone();
    tokio::spawn(async move {
        let _stream_permit = stream_permit;
        let _limit_guard = limit_guard;
        let _activity = ActivityGuard::new(&ACTIVE_STREAMS);
        let _titles = TitleGuard::new(&code_task);

        let header_len = index.header.len() as u64;
        let base = header_len.saturating_sub(index.payload_len);
        let cluster_total: u64 = index.clusters.iter().map(|c| c.output_size).sum();
        let cues_start = header_len + cluster_total;

        // Header slice.
        if start < header_len {
            let s = start as usize;
            let e = (end.min(header_len - 1) + 1) as usize;
            if tx.send(Ok(Bytes::copy_from_slice(&index.header[s..e]))).await.is_err() {
                return;
            }
        }

        // Cluster spans.
        if end >= header_len && start < cues_start {
            for c in &index.clusters {
                let fpos = base + c.output_pos;
                if fpos + c.output_size <= start {
                    continue;
                }
                if fpos > end {
                    break;
                }
                let local_from = start.saturating_sub(fpos);
                let local_to = (end.min(fpos + c.output_size - 1) + 1 - fpos).min(c.output_size);
                if let Err(e) =
                    crate::split_index::stream_cluster_range(&fetcher, c, local_from, local_to, &tx)
                        .await
                {
                    log(
                        "indexed remux cluster failed",
                        &serde_json::json!({"error": e, "short_code": code_task}),
                    );
                    return;
                }
            }
        }

        // Cues slice.
        if end >= cues_start {
            let s = start.saturating_sub(cues_start) as usize;
            let e = ((end.min(cues_start + index.cues.len() as u64 - 1)) + 1 - cues_start) as usize;
            let e = e.min(index.cues.len());
            if s < e
                && tx
                    .send(Ok(Bytes::copy_from_slice(&index.cues[s..e])))
                    .await
                    .is_err()
            {
                return;
            }
        }
    });

    let mime = crate::download::mime_by_ext(
        &requested_name
            .rsplit_once('.')
            .map(|(_, e)| e.to_ascii_lowercase())
            .unwrap_or_default(),
    )
    .unwrap_or("video/x-matroska");
    let mut builder = Response::builder()
        .status(if range.is_some() {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_TYPE, mime)
        .header(header::CONTENT_LENGTH, total_req.to_string())
        .header(header::ACCEPT_RANGES, "bytes")
        .header(
            header::CONTENT_DISPOSITION,
            format!("inline; filename*=UTF-8''{}", percent_encode(requested_name)),
        )
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(
            "Access-Control-Expose-Headers",
            "Accept-Ranges, Content-Range, Content-Length, Content-Type",
        )
        .header("X-Accel-Buffering", "no")
        .header("X-PM-Remux", "matroska")
        .header("X-PM-Seekable", "1");
    if range.is_some() {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{}", start, end, total),
        );
    }
    let stream = ReceiverStream::new(rx).map(|item| match item {
        Ok(b) => Ok::<Bytes, std::io::Error>(b),
        Err(e) => Err(e),
    });
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| json_response(500, &serde_json::json!({"ok": 0})))
}

/// B-live: one chunked Matroska body remuxed from N complete MKV documents.
///
/// No `Content-Length` and no `Range` are advertised: the output length is only
/// known after every cluster header has been walked, which is the B+ index pass.
/// The player gets a single `Segment` and a monotonic cluster timeline; seeking
/// is whatever the client can do from the start of a chunked stream.
async fn serve_remux_split(
    requested_name: &str,
    parts: Arc<Vec<SplitPart>>,
    targets: Arc<Vec<tokio::sync::Mutex<Option<DocTarget>>>>,
    entry: Arc<crate::telegram::BotEntry>,
    bot_id: String,
    total_size: u64,
    stream_permit: Option<tokio::sync::OwnedSemaphorePermit>,
    limit_guard: Option<crate::ratelimit::Guard>,
    started: std::time::Instant,
    range_header: String,
    seek: bool,
) -> Response {
    let part_count = parts.len();
    let sizes: Vec<u64> = parts.iter().map(|p| p.size).collect();
    let first_code = parts[0].short_code.clone();
    let joined_name = stream_filename(requested_name, "video/x-matroska");

    let fetcher: crate::split_remux::Fetcher = {
        let entry = entry.clone();
        let parts = parts.clone();
        let targets = targets.clone();
        let bot = bot_id.clone();
        Arc::new(move |index, pos, want| {
            let entry = entry.clone();
            let parts = parts.clone();
            let targets = targets.clone();
            let bot = bot.clone();
            async move {
                let mut target = ensure_split_target(
                    index,
                    parts.as_ref().as_slice(),
                    targets.as_ref().as_slice(),
                    &bot,
                )
                .await?;
                let mut attempt = 0u32;
                loop {
                    match fetch_part_windowed(&entry, &bot, &target, pos, want).await {
                        Ok(v) => return Ok(v),
                        Err(e) if e.file_reference && attempt == 0 => {
                            attempt += 1;
                            target = refresh_split_target(
                                index,
                                parts.as_ref().as_slice(),
                                targets.as_ref().as_slice(),
                                &bot,
                            )
                            .await?;
                        }
                        Err(e) => return Err(e.message),
                    }
                }
            }
            .boxed()
        })
    };

    if seek {
        let index_key = parts
            .iter()
            .map(|p| format!("{}:{}", p.short_code, p.size))
            .collect::<Vec<_>>()
            .join(",");
        let index_parts: Vec<(String, u64)> = parts
            .iter()
            .map(|p| (p.short_code.clone(), p.size))
            .collect();
        match crate::split_index::build(index_key, index_parts, fetcher.clone()).await {
            Ok(index) => {
                return serve_indexed_remux(
                    index,
                    fetcher.clone(),
                    &joined_name,
                    first_code,
                    stream_permit,
                    limit_guard,
                    started,
                    range_header,
                )
                .await;
            }
            Err(e) => {
                log(
                    "split remux index unavailable - live fallback",
                    &serde_json::json!({"error": e, "short_code": first_code}),
                );
            }
        }
    }

    log(
        "split remux served",
        &serde_json::json!({
            "short_code": first_code,
            "parts": part_count,
            "total_size": total_size,
            "range": range_header,
            "range_ignored": !range_header.is_empty(),
            "elapsed_ms": started.elapsed().as_millis(),
        }),
    );

    let (inner_tx, mut inner_rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let code_for_count = first_code.clone();
    // Count what actually left the remuxer: a player that opens the body and
    // closes after 0 bytes is a rejected response, not a Telegram fault.
    tokio::spawn(async move {
        let mut bytes_sent = 0u64;
        while let Some(item) = inner_rx.recv().await {
            if let Ok(b) = &item {
                bytes_sent += b.len() as u64;
            }
            if tx.send(item).await.is_err() {
                break;
            }
        }
        log(
            "split remux client closed",
            &serde_json::json!({"short_code": code_for_count, "bytes_sent": bytes_sent}),
        );
    });
    let code_for_task = first_code.clone();
    tokio::spawn(async move {
        let _stream_permit = stream_permit;
        let _limit_guard = limit_guard;
        let _activity = ActivityGuard::new(&ACTIVE_STREAMS);
        let _titles = TitleGuard::new(&code_for_task);
        let mut duration_total = 0.0f64;
        let mut duration_known = false;
        for (i, &size) in sizes.iter().enumerate() {
            if let Some(d) =
                crate::split_remux::probe_duration(fetcher.clone(), i, size).await
            {
                duration_total += d;
                duration_known = true;
            }
        }
        let duration = if duration_known { Some(duration_total) } else { None };
        if let Err(e) = crate::split_remux::stream(&sizes, fetcher, inner_tx, duration).await {
            log(
                "split remux aborted",
                &serde_json::json!({"error": e, "short_code": code_for_task}),
            );
        }
    });

    let builder = Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, "video/x-matroska")
        .header(
            header::CONTENT_DISPOSITION,
            format!("inline; filename*=UTF-8''{}", percent_encode(&joined_name)),
        )
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header("X-Accel-Buffering", "no")
        .header("X-PM-Parts", part_count.to_string())
        .header("X-PM-Remux", "matroska");
    let stream = ReceiverStream::new(rx).map(|item| match item {
        Ok(b) => Ok::<Bytes, std::io::Error>(b),
        Err(e) => Err(e),
    });
    builder.body(Body::from_stream(stream)).unwrap_or_else(|_| {
        json_response(
            500,
            &serde_json::json!({"ok": 0, "message": "response build failed"}),
        )
    })
}

/// Drop a cached reference and refresh it. Used when Telegram answers
/// `FILE_REFERENCE_EXPIRED` ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â a normal event after the resolve cache ages out.
///
/// CHANGE 1: the local re-send goes first, from the id this part is already
/// using, and the origin's `force=1&nocache=1` re-mint is reached only when the
/// mint returns `None` (nothing local, or a refused send = a dead id).
async fn refresh_split_target(
    i: usize,
    parts: &[SplitPart],
    targets: &[tokio::sync::Mutex<Option<DocTarget>>],
    bot_id: &str,
) -> Result<DocTarget, String> {
    let code = &parts[i].short_code;
    let held = held_id(code, bot_id);
    invalidate_resolve_cache(code, bot_id);
    if let Ok(mut slot) = targets[i].try_lock() {
        *slot = None;
    }
    let fresh = resolve_shortcode_fresh_from(code, bot_id, Some(held.as_str())).await;
    let id = id_of(&fresh);
    if id.is_empty() {
        return Err(format!("could not refresh part {}", code));
    }
    let target = prepare_file_target(&id, parts[i].size)?;
    *targets[i].lock().await = Some(target.clone());
    Ok(target)
}

/// Warm every part of a joined set as soon as playback starts.
///
/// One batch `/resolve-files` call queues the whole set at the origin, then each
/// part is resolved into a `DocTarget`. The stream itself stays lazy: if a part
/// is still cold at a boundary, `ensure_split_target` waits on the same mutex ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â
/// but in the normal case the boundary never pays a resolve.
async fn warm_split_targets(
    parts: &[SplitPart],
    targets: &[tokio::sync::Mutex<Option<DocTarget>>],
    bot_id: &str,
) {
    let codes: Vec<String> = parts.iter().map(|p| p.short_code.clone()).collect();
    let _ = crate::resolve::resolve_shortcodes_batch(&codes, bot_id, 8).await;
    for i in 0..parts.len() {
        let _ = ensure_split_target(i, parts, targets, bot_id).await;
    }
}

/// First 64 bytes of one part, with one fresh resolve on an expired reference.
async fn fetch_split_head(
    i: usize,
    parts: &[SplitPart],
    targets: &[tokio::sync::Mutex<Option<DocTarget>>],
    entry: &Arc<crate::telegram::BotEntry>,
    bot_id: &str,
) -> Result<Vec<u8>, String> {
    let mut target = ensure_split_target(i, parts, targets, bot_id).await?;
    let mut attempt = 0u32;
    loop {
        let (client, _gate) = entry.pick_slot();
        match crate::telegram::fetch_range(&client, &target, 0, 64).await {
            Ok(v) => return Ok(v),
            Err(e) if e.file_reference && attempt == 0 => {
                attempt += 1;
                target = refresh_split_target(i, parts, targets, bot_id).await?;
            }
            Err(e) => return Err(e.message),
        }
    }
}

/// `Range` for a virtual file, then one HTTP body that streams the mapped parts
/// back to back. Every header (`Content-Length`, `Content-Range`, status) is
/// committed only after part 1's bytes proved the set is a byte split.
async fn handle_split_download(
    state: &Arc<AppState>,
    ctx: &ReqCtx,
    payload: &Value,
    parts: Vec<SplitPart>,
    started: std::time::Instant,
) -> Response {
    let total_size: u64 = parts.iter().map(|p| p.size).sum();
    let first_code = parts[0].short_code.clone();
    let part_count = parts.len();
    let requested_name = jstr(payload, "file_name");
    let range_header = ctx.hdr("range");
    let range = if range_header.is_empty() {
        None
    } else {
        parse_range_header(&range_header, total_size)
    };
    let seek = ctx
        .query
        .iter()
        .any(|(k, v)| k == "seek" && v == "1");
    if !range_header.is_empty() && range.is_none() {
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{}", total_size))
            .body(Body::empty())
            .unwrap_or_else(|_| json_response(500, &serde_json::json!({"ok": 0})));
    }
    let (start, end) = match range {
        Some(r) => (r.start, r.end),
        None => (0, total_size.saturating_sub(1)),
    };
    let total = end.saturating_sub(start) + 1;

    // One joined set is one title and one body, whatever its part count.
    let bot_for_limits = get_bot_id();
    let warm_first = !first_code.is_empty()
        && !bot_for_limits.is_empty()
        && resolve_shortcode_cached(&first_code, &bot_for_limits).is_some();
    let mut limit_guard: Option<crate::ratelimit::Guard> = None;
    if let Some(limit_key) = crate::ratelimit::client_key(ctx) {
        match state.limits.acquire(
            &limit_key,
            &first_code,
            state.max_titles_per_ip,
            state.max_bodies_per_ip,
        ) {
            Ok(g) => limit_guard = Some(g),
            Err(r) => return refuse_limit(ctx, started, r, &first_code),
        }
        // A seek, a segmented download and a replay arrive with part 1 already
        // cached; only a genuinely cold set may spend the resolve budget.
        if !warm_first {
            if let Err(wait) = state.limits.check_cold(
                &limit_key,
                state.cold_starts_per_ip,
                state.cold_start_window,
            ) {
                return refuse_limit(
                    ctx,
                    started,
                    crate::ratelimit::Refusal {
                        error: "IP_COLD_START_LIMIT",
                        message: "Too many new streams from this address. Please retry shortly.",
                        retry_after: wait,
                    },
                    &first_code,
                );
            }
        }
    }

    let stream_permit = match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        state.download_gate.clone().acquire_owned(),
    )
    .await
    {
        Ok(Ok(p)) => Some(p),
        _ => {
            return Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(header::RETRY_AFTER, "1")
                .body(Body::from(
                    serde_json::json!({
                        "ok": 0,
                        "message": "Server busy streaming other viewers. Please retry shortly.",
                        "retry_after": 1,
                    })
                    .to_string(),
                ))
                .unwrap_or_else(|_| json_response(503, &serde_json::json!({"ok": 0, "retry_after": 1})));
        }
    };

    let mut bot_id = get_bot_id();
    let mut entry = None;
    if !bot_id.is_empty() {
        let token = crate::session::env_token_for(&bot_id);
        entry = state.telegram.boot(&bot_id, token.as_deref()).await.ok();
    }
    if entry.is_none() {
        if let Ok(prov) = auto_provision_guest(&state.telegram).await {
            bot_id = prov.bot_id.clone();
            entry = state.telegram.boot(&prov.bot_id, None).await.ok();
        }
    }
    let Some(entry) = entry else {
        return json_response(
            503,
            &serde_json::json!({
                "ok": 0,
                "message": "Telegram Bot is not connected. Please connect your bot token in Settings to stream.",
            }),
        );
    };

    let parts = Arc::new(parts);
    let targets: Arc<Vec<tokio::sync::Mutex<Option<DocTarget>>>> = Arc::new(
        (0..part_count)
            .map(|_| tokio::sync::Mutex::new(None))
            .collect(),
    );

    // Batch-warm the whole set while the first head is being checked. The
    // origin receives ONE `/resolve-files` call for all parts instead of a
    // resolve at each boundary.
    {
        let parts = parts.clone();
        let targets = targets.clone();
        let bot = bot_id.clone();
        tokio::spawn(async move {
            warm_split_targets(
                parts.as_ref().as_slice(),
                targets.as_ref().as_slice(),
                &bot,
            )
            .await;
        });
    }

    // A cached ZIP layout is enough to serve the next Range: skip the part-head
    // probes (2.4 s on a warm seek) and go straight to the entry mapping.
    let zip_key = parts
        .iter()
        .map(|p| format!("{}:{}", p.short_code, p.size))
        .collect::<Vec<_>>()
        .join(",");
    if crate::zip_split::cached(&zip_key).is_some() {
        return serve_zip_split(
            &requested_name,
            parts.clone(),
            targets.clone(),
            entry.clone(),
            bot_id.clone(),
            total_size,
            stream_permit,
            limit_guard,
            started,
            range_header.clone(),
        )
        .await;
    }

    // The two heads are independent: fetching them sequentially made a cold
    // 4K set wait part 1's resolve, then part 2's (measured 6.9 s), which is
    // longer than a player's first-byte budget.
    let (head1, head2) = tokio::join!(
        fetch_split_head(0, parts.as_ref().as_slice(), targets.as_ref().as_slice(), &entry, &bot_id),
        fetch_split_head(1, parts.as_ref().as_slice(), targets.as_ref().as_slice(), &entry, &bot_id),
    );
    let head = match head1 {
        Ok(v) => v,
        Err(e) => {
            log(
                "split download: first head failed",
                &serde_json::json!({"error": e, "short_code": first_code}),
            );
            return json_response(503, &serde_json::json!({"ok": 0, "message": e, "retry_after": 3}));
        }
    };
    // A ZIP volume (`ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¦mkv.zip.001`) is not Matroska and not a byte split: the
    // movie is one stored entry inside a ZIP64 archive. Probe the central
    // directory and serve the entry directly when it is stored.
    if head.starts_with(&[0x50, 0x4B, 0x03, 0x04]) || head.starts_with(&[0x50, 0x4B, 0x05, 0x06]) {
        log(
            "split download: ZIP volumes, probing the central directory",
            &serde_json::json!({"short_code": first_code, "parts": part_count}),
        );
        return serve_zip_split(
            &requested_name,
            parts.clone(),
            targets.clone(),
            entry.clone(),
            bot_id.clone(),
            total_size,
            stream_permit,
            limit_guard,
            started,
            range_header.clone(),
        )
        .await;
    }

    let Some(container) = sniff_container(&head) else {
        return json_response(
            415,
            &serde_json::json!({
                "ok": 0,
                "error": "NOT_A_MEDIA_CONTAINER",
                "message": "The first part is not a media container this server can join.",
            }),
        );
    };

    // A `.001` name is a hypothesis. If part 2 ALSO starts with a media magic,
    // this is a container split (mkvmerge/ffmpeg), not a byte split: joining the
    // bytes would play part 1 and then garbage, so remux the containers instead.
    //
    // If part 2's HEAD CANNOT BE READ, do not guess: a byte join on an unverified
    // set is the one failure that looks like a successful play (part 1 only).
    // Answer 503 so the client retries when the origin is back.
    let h2 = match head2 {
        Ok(h2) => h2,
        Err(e) => {
            log(
                "split download: part 2 head failed - refusing to guess the layout",
                &serde_json::json!({"error": e, "short_code": first_code, "parts": part_count}),
            );
            return json_response(
                503,
                &serde_json::json!({
                    "ok": 0,
                    "message": "Could not verify the second part yet. Please retry shortly.",
                    "retry_after": 5,
                }),
            );
        }
    };
    if let Some(kind) = sniff_container(&h2) {
            if container == Container::Matroska && kind == Container::Matroska {
                log(
                    "split download: container parts, remuxing",
                    &serde_json::json!({
                        "short_code": parts[0].short_code,
                        "parts": part_count,
                        "part2_magic": h2.iter().take(4).map(|b| format!("{:02X}", b)).collect::<Vec<_>>().join(" "),
                    }),
                );
                return serve_remux_split(
                    &requested_name,
                    parts.clone(),
                    targets.clone(),
                    entry.clone(),
                    bot_id.clone(),
                    total_size,
                    stream_permit,
                    limit_guard,
                    started,
                    range_header.clone(),
                    seek,
                )
                .await;
            }
            // MP4 parts need a sample-table merge (or fMP4 rebase), which this
            // stage does not implement. Serving part 1 is honest and playable;
            // feeding MP4 to the Matroska remuxer is not.
            let single = serde_json::json!({
                "short_code": parts[0].short_code,
                "file_name": requested_name,
                "mime": kind.mime(),
                "file_size": parts[0].size,
            });
            let url = crate::routes::stream_url_for(ctx, &single, &requested_name);
            log(
                "split download: MP4 container parts are not remuxed yet - serving part 1",
                &serde_json::json!({
                    "short_code": parts[0].short_code,
                    "parts": part_count,
                    "part2_magic": h2.iter().take(4).map(|b| format!("{:02X}", b)).collect::<Vec<_>>().join(" "),
                }),
            );
            return crate::respond::redirect(&url);
    }

    let (joined_name, joined_mime) = retype_media(&requested_name, container);
    let joined_name = stream_filename(&joined_name, joined_mime);
    let plan = split_windows(parts.as_ref().as_slice(), start, end);
    if plan.is_empty() && total > 0 {
        return json_response(
            500,
            &serde_json::json!({"ok": 0, "message": "split window plan is empty"}),
        );
    }

    log(
        "split download served",
        &serde_json::json!({
            "short_code": first_code.clone(),
            "parts": part_count,
            "part_sizes": parts.iter().map(|p| p.size).collect::<Vec<_>>(),
            "total_size": total_size,
            "range": range_header,
            "container": joined_mime,
            "windows": plan.len(),
        }),
    );

    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let entry_task = entry.clone();
    let parts_task = parts.clone();
    let targets_task = targets.clone();
    let bot_task = bot_id.clone();
    let prefetch = stream_prefetch();
    // Schedule PARTS, not 1 MB windows ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â see [`split_plan_parts()`].
    let plan = split_plan_parts(plan);
    let code_for_task = first_code.clone();
    tokio::spawn(async move {
        let _stream_permit = stream_permit;
        let _limit_guard = limit_guard;
        let _activity = ActivityGuard::new(&ACTIVE_STREAMS);
        let _titles = TitleGuard::new(&code_for_task);

        let stream = futures_util::stream::iter(plan.into_iter().map(|w| {
            let entry = entry_task.clone();
            let parts = parts_task.clone();
            let targets = targets_task.clone();
            let bot = bot_task.clone();
            async move {
                let mut attempt = 0u32;
                loop {
                    let target =
                        match ensure_split_target(w.part, parts.as_ref().as_slice(), targets.as_ref().as_slice(), &bot)
                            .await
                        {
                            Ok(t) => t,
                            Err(e) => return Err(e),
                        };
                    match fetch_part_windowed(&entry, &bot, &target, w.pos, w.want).await {
                        Ok(v) => return Ok((w, v)),
                        Err(e) => {
                            if e.file_reference && attempt == 0 {
                                attempt += 1;
                                let code = parts[w.part].short_code.clone();
                                // CHANGE 1: local re-send of the id in hand
                                // first; the origin only when it returns None.
                                let held = held_id(&code, &bot);
                                invalidate_resolve_cache(&code, &bot);
                                if let Ok(mut slot) = targets[w.part].try_lock() {
                                    *slot = None;
                                }
                                let fresh = resolve_shortcode_fresh_from(
                                    &code,
                                    &bot,
                                    Some(held.as_str()),
                                )
                                .await;
                                let id = id_of(&fresh);
                                if !id.is_empty() {
                                    if let Ok(t) = prepare_file_target(&id, parts[w.part].size) {
                                        *targets[w.part].lock().await = Some(t);
                                        continue;
                                    }
                                }
                            }
                            return Err(format!("part {} at {}: {}", w.part + 1, w.pos, e.message));
                        }
                    }
                }
            }
        }))
        .buffered(prefetch);

        futures_util::pin_mut!(stream);
        while let Some(item) = stream.next().await {
            if tx.is_closed() {
                return;
            }
            match item {
                Ok((w, data)) => {
                    let skip = w.skip.min(data.len() as u64) as usize;
                    if skip >= data.len() {
                        continue;
                    }
                    let out = Bytes::copy_from_slice(&data[skip..]);
                    if tx.send(Ok(out)).await.is_err() {
                        return;
                    }
                }
                Err(e) => {
                    log(
                        "split download aborted mid-body",
                        &serde_json::json!({"error": e, "short_code": code_for_task}),
                    );
                    return;
                }
            }
        }
    });

    let mut builder = Response::builder()
        .status(if range.is_some() {
            StatusCode::PARTIAL_CONTENT
        } else {
            StatusCode::OK
        })
        .header(header::CONTENT_TYPE, joined_mime)
        .header(header::CONTENT_LENGTH, total.to_string())
        .header(header::ACCEPT_RANGES, "bytes")
        .header(
            header::CONTENT_DISPOSITION,
            format!("inline; filename*=UTF-8''{}", percent_encode(&joined_name)),
        )
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(
            "Access-Control-Expose-Headers",
            "Accept-Ranges, Content-Range, Content-Length, Content-Type",
        )
        .header("X-Accel-Buffering", "no")
        .header("X-PM-Parts", part_count.to_string());
    if range.is_some() {
        builder = builder.header(
            header::CONTENT_RANGE,
            format!("bytes {}-{}/{}", start, end, total_size),
        );
    }
    let stream = ReceiverStream::new(rx).map(|item| match item {
        Ok(b) => Ok::<Bytes, std::io::Error>(b),
        Err(e) => Err(e),
    });
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| json_response(500, &serde_json::json!({"ok": 0, "message": "response build failed"})))
}

/* ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ api_id lanes: one response over several Telegram applications ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ */

/// One lane as a live body sees it: its bot, its OWN `file_reference`, and its
/// learned speed. A `file_reference` is bound to the session that minted it, so
/// each lane must hold its own ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â sharing one across lanes answers 410.
struct LaneIo {
    lane: std::sync::Arc<crate::lanes::Lane>,
    entry: std::sync::Arc<crate::telegram::BotEntry>,
    target: tokio::sync::RwLock<crate::telegram::DocTarget>,
    bot: String,
    /// The file id the lane's current `target` was built from. Passed as `held`
    /// to a mid-body refresh: the origin's plain answer is rejected only when it
    /// equals the id the part actually used, so this has to move to every
    /// refreshed id. It used to be the body's starting id, captured once, which
    /// made the origin's stored (stale) id look "new" on every retry and kept
    /// the ladder from ever reaching the `fresh=1` rung.
    id: std::sync::RwLock<String>,
    /// Consecutive refreshes that gave no NEW id (empty, or the very id the
    /// part failed with). After LANE_REFRESH_FAIL_LIMIT the lane cools down so a
    /// flood-waited fleet cannot spin one refresh+origin call per failed part.
    refresh_fails: std::sync::atomic::AtomicU32,
    refresh_cool_until_ms: std::sync::atomic::AtomicU64,
    /// Serialises mid-body refreshes on this lane, so N parts that all answer
    /// 400 collapse into ONE refresh and then all retry. With
    /// `--stream-prefetch 20` a dead reference fails a dozen parts in the same
    /// millisecond; the old one-shot flag made every sibling a fatal error and
    /// aborted the body while the single refresh was still in flight.
    refresh_lock: tokio::sync::Mutex<()>,
    /// Bumped whenever `target` is replaced. A part retries after a refresh only
    /// if the generation it used is no longer current.
    generation: std::sync::atomic::AtomicU32,
    /// Refreshes spent on this lane for this body (bounded: a lane that keeps
    /// handing back dead references must fail over, not loop).
    refreshes: std::sync::atomic::AtomicU32,
    /// Parts and bytes THIS body took through this lane, for the end-of-body
    /// summary (the lane's own counters are process-wide).
    parts_served: std::sync::atomic::AtomicU64,
    bytes_served: std::sync::atomic::AtomicU64,
}

/// Mid-body reference refreshes allowed per lane per body.
///
/// 32, not 4. A `file_reference` dies mid-body on a long read, and a lane whose
/// reference is dead fails ONE PART per part until it re-mints ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â so a four-body
/// budget let a 200 MB stream exhaust the three secondary lanes early and finish
/// on lane 1 alone. MEASURED 2026-11-27, 200 MB: round 1 7.40 MB/s, round 2
/// 2.65 MB/s with `2112408:399p` and `0p` on the other three. Each mint is
/// ~100-390 ms, so 32 is still bounded, and the lane is only refreshed when a
/// part actually answers 400.
const LANE_REFRESH_MAX: u32 = 32;
/// Times one part may wait for a refresh and retry on the SAME lane.
const LANE_REFRESH_RETRIES: u32 = 2;

/// Refreshes without a NEW id before a lane cools down.
const LANE_REFRESH_FAIL_LIMIT: u32 = 1;

fn lane_refresh_cooldown_ms() -> u64 {
    std::env::var("RR_LANE_REFRESH_COOLDOWN_MS")
        .ok()
        .and_then(|v| v.trim().parse().ok())
        .unwrap_or(30_000)
}

fn now_ms() -> u64 {
    static T0: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    T0.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64
}

/// True when `key` may log now (at most once per `every_ms`). Guards the noisy
/// per-part/per-lane lines against a retry storm.
fn log_allowed(key: &str, every_ms: u64) -> bool {
    use std::collections::HashMap;
    use std::sync::{Mutex, OnceLock};
    static LAST: OnceLock<Mutex<HashMap<String, std::time::Instant>>> = OnceLock::new();
    let m = LAST.get_or_init(|| Mutex::new(HashMap::new()));
    let mut g = match m.lock() {
        Ok(g) => g,
        Err(_) => return true,
    };
    let now = std::time::Instant::now();
    if g.len() >= 4096 {
        g.retain(|_, t| now.duration_since(*t).as_secs() < 3600);
        if g.len() >= 4096 {
            g.clear();
        }
    }
    match g.get(key) {
        Some(t) if now.duration_since(*t).as_millis() < every_ms as u128 => false,
        _ => {
            g.insert(key.to_string(), now);
            true
        }
    }
}

impl LaneIo {
    fn refresh_in_cooldown(&self) -> bool {
        let until = self
            .refresh_cool_until_ms
            .load(std::sync::atomic::Ordering::Relaxed);
        until != 0 && now_ms() < until
    }

    /// Record a refresh that produced nothing new (empty or the same id).
    fn refresh_failed(&self, bot: &str, why: &str) {
        let n = self
            .refresh_fails
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
            + 1;
        if n >= LANE_REFRESH_FAIL_LIMIT {
            let cooldown = lane_refresh_cooldown_ms();
            self.refresh_cool_until_ms.store(
                now_ms() + cooldown,
                std::sync::atomic::Ordering::Relaxed,
            );
            log(
                "lane refresh cooling down",
                &serde_json::json!({
                    "api_id": self.lane.api_id,
                    "bot_id": bot,
                    "why": why,
                    "failed": n,
                    "cooldown_ms": cooldown,
                }),
            );
        }
    }

    fn refresh_ok(&self) {
        self.refresh_fails
            .store(0, std::sync::atomic::Ordering::Relaxed);
        self.refresh_cool_until_ms
            .store(0, std::sync::atomic::Ordering::Relaxed);
    }

    fn new(
        lane: std::sync::Arc<crate::lanes::Lane>,
        entry: std::sync::Arc<crate::telegram::BotEntry>,
        target: crate::telegram::DocTarget,
        bot: String,
        id: String,
    ) -> Self {
        Self {
            lane,
            entry,
            target: tokio::sync::RwLock::new(target),
            bot,
            id: std::sync::RwLock::new(id),
            refresh_fails: std::sync::atomic::AtomicU32::new(0),
            refresh_cool_until_ms: std::sync::atomic::AtomicU64::new(0),
            refresh_lock: tokio::sync::Mutex::new(()),
            generation: std::sync::atomic::AtomicU32::new(0),
            refreshes: std::sync::atomic::AtomicU32::new(0),
            parts_served: std::sync::atomic::AtomicU64::new(0),
            bytes_served: std::sync::atomic::AtomicU64::new(0),
        }
    }
}

/// Cost-ordered pick among the lanes not yet tried for THIS part.
///
/// Cost is expected seconds (`(in_flight + 1) / ewma_mbps`), so the fastest idle
/// lane wins and a fast but loaded one can lose to a slower idle one. A congested
/// lane (under 60% of the median) is charged as if it already held a part, which
/// is the rule that stops one bad api_id setting the rate of the response.
fn pick_lane(lanes: &[std::sync::Arc<LaneIo>], tried: &[usize]) -> Option<usize> {
    // Congestion is judged against the MEDIAN of the lanes this body can use,
    // not a fixed speed: 6 MB/s is healthy beside two 5 MB/s lanes and sick
    // beside three 11 MB/s ones (that is the measured 2112408, which sits at ~6
    // in every round).
    let ewm: Vec<f64> = lanes.iter().map(|io| io.lane.stats.ewma_mbps()).collect();
    let med = crate::lanes::median(&ewm);
    let costs: Vec<Option<f64>> = lanes
        .iter()
        .enumerate()
        .map(|(i, io)| {
            if tried.contains(&i) {
                return None;
            }
            let congested = crate::lanes::is_congested(io.lane.stats.ewma_mbps(), med);
            io.lane.stats.set_congested(congested);
            let in_flight = if congested {
                io.lane.in_flight().max(1)
            } else {
                io.lane.in_flight()
            };
            Some(crate::lanes::lane_cost(in_flight, io.lane.stats.ewma_mbps()))
        })
        .collect();
    crate::lanes::choose_lane(&costs)
}

/// How many times a lane's mint is retried while the origin is busy.
///
/// `503 Server busy resolving file` is the origin queueing, not refusing ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â
/// measured 2026-11-27: after a few back-to-back 100 MB bodies every
/// `resolve-file` answered it for a minute, and the lane was dropped for the
/// whole body. Three tries over ~1.2 s turns that into a lane that joins late
/// instead of a body that runs single-lane.
const LANE_MINT_ATTEMPTS: u32 = 3;

/// The origin's minted id for this `(file, bot)`, bounded.
async fn origin_lane_id(short_code: &str, bot: &str, held: &str, forced: bool) -> String {
    let fut = async {
        if forced {
            return resolve_shortcode_forced(short_code, bot, Some(held)).await;
        }
        // STORED ID FIRST.
        //
        // A lane used to open with `resolve_shortcode_fresh_from`, i.e.
        // `force=1&nocache=1`: the origin re-mints the reference with a send of
        // its own for every lane, on every body start. That is the call the origin
        // answers `503 Server busy resolving file` to when six lanes ask at once
        // (measured 2026-11-28: `wanted: 6`, `lanes: 2`), and it discards the row
        // the list-time prewarm had just created for this bot. The plain resolve
        // READS that row ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â a cached hit at the origin with no send ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â so the forced
        // mint is demoted to the fallback for a row that is genuinely gone.
        let plain = resolve_shortcode(short_code, bot, false).await;
        if !id_of(&plain).is_empty() {
            return plain;
        }
        log(
            "lane has no stored id - re-minting it at the origin",
            &serde_json::json!({"bot_id": bot, "short_code": short_code}),
        );
        resolve_shortcode_fresh_from(short_code, bot, Some(held)).await
    };
    // fresh=1 can run the origin's walk (up to 20 s); the 8 s cap would cut it off.
    let budget = if forced { 30 } else { 8 };
    match tokio::time::timeout(std::time::Duration::from_secs(budget), fut).await {
        Ok(v) => id_of(&v),
        Err(_) => {
            log(
                "lane file_id mint timed out",
                &serde_json::json!({"bot_id": bot, "short_code": short_code}),
            );
            String::new()
        }
    }
}

/// SEND the origin's id from this bot, so the reference is genuinely its own.
///
/// `mint.rs::mint()` decodes the id, sends it with `messages.sendMedia`, and takes
/// the `file_reference` off the REPLY document ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â that send is the step that makes
/// the reference this session's. The origin's id is minted by ITS session and
/// answers 400 `FILE_REFERENCE_EXPIRED` on our first part when used directly, and
/// re-sending a DIFFERENT bot's id answers `MEDIA_EMPTY`. The origin's own id is
/// therefore the only source a lane can send.
async fn send_lane_id(short_code: &str, bot: &str, source: &str) -> Option<String> {
    if source.trim().is_empty() {
        return None;
    }
    crate::mint::resend(short_code, bot, source, "origin_id").await
}

/// The origin's `force=1&nocache=1` answer, converted into OUR reference.
///
/// The origin answers an id minted for this bot, but a `file_reference` is only
/// readable from the session that produced it: measured 2026-11-28 on a cold
/// title, using the raw answer made two lanes serve 0 bytes with 77/78
/// `FILE_REFERENCE_EXPIRED` parts each. So the raw id is SENT once and the reply's
/// reference is what the lane uses ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â the same rule as the `fresh=1` rung. A refused
/// send keeps the raw id as the last resort; the warm-up probe converts it later.
async fn forced_mint_id(short_code: &str, bot: &str, held: &str) -> Option<String> {
    // READ THE MESSAGE THE ORIGIN NAMES BEFORE SPENDING A SEND (2026-11-30).
    //
    // The forced answer carries `src_message_id` ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â the message the origin's own
    // delivery created ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â and a bot can read a message it received. Reading it gives an
    // id bound to OUR session without a `sendMedia`; measured 117 ms against 1-2 s for
    // the send, and the first tap of a cold body is dozens of these.
    let body = tokio::time::timeout(
        std::time::Duration::from_secs(8),
        crate::resolve::resolve_shortcode_forced(short_code, bot, Some(held)),
    )
    .await
    .ok()?;
    let raw = id_of(&body);
    if raw.is_empty() {
        return None;
    }
    let msg_id = jnum(&body, "src_message_id") as i32;
    let peer_id = jnum(&body, "src_peer_id") as i64;
    if msg_id > 0 {
        if let Some(ours) =
            crate::mint::renew_from_message(bot, short_code, msg_id, peer_id, &raw).await
        {
            if !ours.is_empty() {
                log(
                    "lane id rebuilt by reading the message the origin named - no send",
                    &serde_json::json!({"bot_id": bot, "short_code": short_code, "msg_id": msg_id}),
                );
                return Some(ours);
            }
        }
    }
    // GUARD `messages.sendMedia`: a bot whose mint is parked by a FLOOD_WAIT
    // cannot send (the send is refused before it reaches Telegram). Keep the
    // origin's id instead of spending the call; the next refresh rung asks
    // `fresh=1` again.
    if crate::mint::suppress_remaining(bot) > 0
        || crate::session::flood_remaining_for(bot) > 0
    {
        log(
            "lane mint skipped - bot flood-waited, keeping the origin's id",
            &serde_json::json!({"bot_id": bot, "short_code": short_code}),
        );
        return Some(raw);
    }
    match send_lane_id(short_code, bot, &raw).await {
        Some(ours) => Some(ours),
        None => {
            log(
                "force mint answered but the send was refused - keeping the raw id to convert on probe",
                &serde_json::json!({"bot_id": bot, "short_code": short_code}),
            );
            Some(raw)
        }
    }
}

/// One lane's file id.
///
/// Rungs, warmest first: an id this process minted ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ the origin's STORED row for
/// this bot (used as-is) ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ `force=1&nocache=1` (used as-is) ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ a local send of the
/// body's id when the origin is silent.
///
/// An empty answer means "ask again" (`lane_io_for` retries) ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â never that the lane
/// is unusable.
async fn mint_lane_id(short_code: &str, bot: &str, held: &str) -> String {
    // STAGE TIMING (2026-11-30): cold first touch sits at ~26.6 s no matter what
    // else changes, which is the shape of a fixed sequence of 6 s timeouts. These
    // four lines say which rung owns the time instead of guessing again.
    let pm_t0 = std::time::Instant::now();
    // A bot whose `messages.sendMedia` is parked by a FLOOD_WAIT cannot mint:
    // the cached/local id rungs are all the send path, so with the bot parked
    // they are skipped and the origin's `fresh=1` (its own accounts) is the rung
    // that produces the new reference, which the read rung then makes ours.
    let suppressed = crate::mint::suppress_remaining(bot) > 0
        || crate::session::flood_remaining_for(bot) > 0;
    if let Some(id) = crate::mint::live(short_code, bot) {
        if !suppressed {
            // Warmest possible: an id this bot already minted in this process.
            log("mint_lane live", &serde_json::json!({"bot_id": bot, "short_code": short_code, "ms": pm_t0.elapsed().as_millis() as u64}));
            return id;
        }
    }
    // THE TWO ORIGIN RUNGS RUN CONCURRENTLY (2026-11-30).
    //
    // Measured on a cold code: `stored` spent 8 016 ms and answered nothing, then
    // `forced` spent another 13.6 s on top of it - 21.7 s of sequential waiting for
    // two independent questions to the same origin. They do not depend on each
    // other: the stored row is a read and the forced mint is a write. Asking both
    // at once costs the slower one (~13.6 s) instead of the sum, and the stored
    // answer still wins when it exists.
    // A STORED ROW IS A FAST READ; A MISS MUST NOT COST 8 s (2026-11-30).
    //
    // `origin_lane_id(plain)` carries an 8 s timeout and, on a miss, makes a SECOND
    // origin call (fresh_from) inside that same budget. On a cold code that is 8 s
    // spent to learn "there is no row" ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â measured 8 016 ms, got=false ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â before the
    // forced rung has even been looked at. Two seconds is generous for a cache read;
    // if it misses, the forced mint (which runs concurrently) owns the wait.
    // FIRST USABLE ANSWER WINS, NOT THE SLOWER ONE (2026-11-30).
    //
    // This was `tokio::join!`, which waits for BOTH rungs: a stored row that
    // FIRST USABLE ORIGIN ANSWER WINS (2026-11-30).
    //
    // Sequential, these two cost 8 016 ms + 13.6 s = 21.7 s on a cold code, and the
    // join! that replaced them made every WARM lane wait ~6 s for a mint it never
    // needed (measured: stored=true, ms=6097). The rungs own their strings so they
    // can be boxed into one FuturesUnordered: the first non-empty id returns and the
    // loser is dropped.
    type PmRung = std::pin::Pin<Box<dyn std::future::Future<Output = Option<String>> + Send>>;
    let mut pm_rungs: futures_util::stream::FuturesUnordered<PmRung> =
        futures_util::stream::FuturesUnordered::new();
    {
        let (sc, b, h) = (short_code.to_string(), bot.to_string(), held.to_string());
        let forced = suppressed;
        pm_rungs.push(Box::pin(async move {
            match tokio::time::timeout(
                std::time::Duration::from_millis(if forced { 20_000 } else { 700 }),
                // Parked send: `force=1&nocache=1` -> the refresh ladder, which
                // asks `fresh=1` FIRST (see `refresh_rungs`) and mints through the
                // origin's accounts. Not parked: the cheap stored row.
                origin_lane_id(&sc, &b, &h, forced),
            )
            .await
            {
                Ok(v) if !v.is_empty() => Some(v),
                Ok(_) => None,
                Err(_) => {
                    log("mint_lane stored short-budget miss", &serde_json::json!({"bot_id": b, "short_code": sc}));
                    None
                }
            }
        }));
    }
    // `forced_mint_id` USED TO RACE HERE. It is the origin's `force=1&nocache=1`,
    // i.e. a real send ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â the slowest rung there is (measured 4-8 s, and 10 s on a
    // MEDIA_EMPTY code). Racing it against the cheap rungs meant a cold tap could
    // start an origin send even when a 63 ms read would have answered.
    // It now runs ONLY after both cheap rungs have failed (below).
    // The cheapest rung of all: read back the message this client itself sent
    // (~58-67 ms, no send). It races the origin rungs, so a warm anchor can reach
    // the first byte without waiting for any mint.
    {
        let (sc, b, h) = (short_code.to_string(), bot.to_string(), held.to_string());
        pm_rungs.push(Box::pin(async move {
            crate::mint::refresh_by_read(&b, &sc, &h).await
        }));
    }
    while let Some(next) = futures_util::StreamExt::next(&mut pm_rungs).await {
        if let Some(id) = next {
            if !id.is_empty() {
                // CACHE THE ID WE JUST PAID FOR (2026-11-30). A pre-flight that then
                // fails with FILE_REFERENCE_EXPIRED answers a retryable 503; without
                // this, the retry paid the origin mint a second time (13.9 s again).
                // With it, the retry hits `mint::live()` in microseconds.
                crate::mint::remember(short_code, bot, &id);
                log("mint_lane first-usable", &serde_json::json!({"bot_id": bot, "short_code": short_code, "ms": pm_t0.elapsed().as_millis() as u64}));
                return id;
            }
        }
    }
    // LAST RESORT, IN ORDER (2026-11-30).
    //
    //   1. the origin's `force=1&nocache=1` mint ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â a SEND, the slowest rung, and
    //      on an anchor-bearing code it answers `use_message_id` instead of an id
    //      (the byte path's `read_only_msg` then reads that message, so the send is
    //      never made);
    //   2. one local `sendMedia` with the body's own id.
    //
    // Only reached when the stored row AND the read both failed, which is the
    // definition of "nothing cheap works".
    let forced = forced_mint_id(short_code, bot, held).await;
    if let Some(id) = forced {
        if !id.is_empty() {
            crate::mint::remember(short_code, bot, &id);
            log(
                "mint_lane forced mint (last resort) answered",
                &serde_json::json!({
                    "bot_id": bot,
                    "short_code": short_code,
                    "ms": pm_t0.elapsed().as_millis() as u64,
                }),
            );
            return id;
        }
    }
    // LAST RUNG: one local send with the body's own id. Without it a cold code
    // answered 503 at 14.0 s instead of 206: the origin had not minted, so this is
    // the only remaining source. 6 s is a better price than no first byte.
    // A FLOOD_WAIT-parked bot cannot send at all: skip the call.
    if suppressed {
        log(
            "mint_lane resend skipped - bot flood-waited",
            &serde_json::json!({"bot_id": bot, "short_code": short_code, "ms": pm_t0.elapsed().as_millis() as u64}),
        );
        return String::new();
    }
    let last = crate::mint::resend(short_code, bot, held, "lane").await;
    log("mint_lane resend", &serde_json::json!({"bot_id": bot, "short_code": short_code, "ms": pm_t0.elapsed().as_millis() as u64, "got": last.is_some()}));
    last.unwrap_or_default()
}
/// origin is retried rather than allowed to fail the part.
///
/// The force answer is tried DIRECTLY first; a 400 on it means this session cannot
/// read it, so ONE `sendMedia` converts it (see `lane_io_for`). Mid-body is the
/// expensive path already, so the send is not worth probing for first.
/// PROBE: run the mid-stream refresh seam for a pair that is expected to hold an
/// anchor, so "the read path is what heals a lane" is observed rather than assumed.
pub(crate) async fn probe_refresh_lane(short_code: &str, bot: &str, held: &str) -> String {
    refresh_lane_id(short_code, bot, held).await
}

async fn refresh_lane_id(short_code: &str, bot: &str, held: &str) -> String {
    // READ FIRST. A dead reference on a file this client itself sent can be renewed
    // by reading that message back ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â measured 58-67 ms, no send, no relay. Mid-body
    // it is the difference between a part that resumes and one that queues behind
    // the origin's mint.
    if let Some(id) = crate::mint::refresh_by_read(bot, short_code, held).await {
        if !id.is_empty() {
            crate::mint::remember(short_code, bot, &id);
            log(
                "lane refresh used a read, not a send",
                &serde_json::json!({"bot_id": bot, "short_code": short_code}),
            );
            return id;
        }
    }
    let mut id = String::new();
    for attempt in 0..LANE_MINT_ATTEMPTS {
        if attempt > 0 {
            let wait = 400 * u64::from(attempt);
            log(
                "lane refresh busy - retrying",
                &serde_json::json!({"bot_id": bot, "attempt": attempt + 1, "wait_ms": wait}),
            );
            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
        }
        let raw = forced_mint_id(short_code, bot, held).await.unwrap_or_default();
        if raw.is_empty() {
            continue;
        }
        id = send_lane_id(short_code, bot, &raw)
            .await
            .unwrap_or(raw);
        if !id.is_empty() {
            break;
        }
    }
    id
}

/// Boot a lane's bot and mint ITS OWN reference for this file.
///
/// Bounded: a cold lane's mint is a resolve plus a send, and a lane that cannot
/// answer in 8 s must not delay a body the other lanes could already serve.
async fn lane_io_for(
    lane: std::sync::Arc<crate::lanes::Lane>,
    short_code: &str,
    size: u64,
    held: &str,
) -> Option<LaneIo> {
    let bot = lane.bot_id();
    if bot.is_empty() {
        return None;
    }
    // A body's lanes are part of serving THIS player, so their mints get the same
    // treatment as the body's own resolve: probe the origin instead of being
    // fast-failed by a gate some earlier request armed. Measured 2026-11-29: with the
    // gate armed, four of six lanes answered `resolve skipped - origin down` and
    // served 0 bytes for the whole body.
    crate::httpc::wp_clear_origin_down();
    let entry = match lane.pool.get(&bot).await {
        Some(e) => e,
        None => {
            // DO NOT BOOT A LANE INSIDE A BODY. `boot()` dials Telegram, may log in,
            // and waits out DC candidates ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â during a reconnect that is the 6 s
            // `MINT_TIMEOUT` the handoff measured across seven lanes, while the body's
            // first byte waited for it. A lane that is not ALREADY booted is skipped for
            // this body and warmed in the background, so the next body has it. The
            // primary lane (the pre-flight's own bot/reference) is unaffected.
            let pool = lane.pool.clone();
            let boot_bot = bot.clone();
            let api_id = lane.api_id;
            tokio::spawn(async move {
                let _ = pool.boot(&boot_bot, None).await;
                log(
                    "lane booted in the background after being skipped",
                    &serde_json::json!({"api_id": api_id, "bot_id": boot_bot}),
                );
            });
            log(
                "lane skipped for this body - not booted yet, warming in the background",
                &serde_json::json!({"api_id": lane.api_id, "bot_id": bot}),
            );
            return None;
        }
    };
    // Mint through THIS bot's own session first.
    //
    // The origin's `fresh=1` mint re-sends the document from the ORIGIN's
    // session, and the reference it returns is bound to that session: the first
    // `upload.getFile` from ours answers 400 `FILE_REFERENCE_EXPIRED`. MEASURED
    // 2026-11-26, every lane, every request: origin mint 200, first body part
    // 400, at 512 KB (the primed head). `mint::resend` sends the same document
    // from OUR session (~100-390 ms) and returns a reference that is ours.
    // The origin answers `503 Server busy resolving file` under load. That is a
    // QUEUE signal, not a failure: the retry is what heals it. An empty mint is
    // therefore retried here instead of costing the body this lane.
    let mut id = String::new();
    for attempt in 0..LANE_MINT_ATTEMPTS {
        if attempt > 0 {
            let wait = 400 * u64::from(attempt);
            log(
                "lane mint busy - retrying",
                &serde_json::json!({
                    "api_id": lane.api_id,
                    "bot_id": bot,
                    "attempt": attempt + 1,
                    "wait_ms": wait,
                }),
            );
            tokio::time::sleep(std::time::Duration::from_millis(wait)).await;
        }
        id = mint_lane_id(short_code, &bot, held).await;
        if !id.is_empty() {
            break;
        }
    }
    // A lane is NEVER dropped for a reference it could not mint.
    //
    // The shortcode resolves for the install, so it resolves for every lane ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â the
    // only thing a lane lacks is a reference minted by ITS session. Starting from
    // the id the body already holds gives the lane a target that is wrong for it
    // and right for the file: its first part answers 400, the refresh re-mints
    // through its own session, and it joins from there. Dropping the lane instead
    // is what made a busy origin turn a four-lane body into a one-lane body.
    let mut current_id = if id.is_empty() {
        log(
            "lane has no id of its own yet - starting from the body's reference to heal on first part",
            &serde_json::json!({"api_id": lane.api_id, "short_code": short_code}),
        );
        held.to_string()
    } else {
        id
    };
    if current_id.is_empty() {
        log(
            "lane has neither its own id nor a body reference to start from",
            &serde_json::json!({"api_id": lane.api_id, "short_code": short_code}),
        );
        return None;
    }
    let mut target = match crate::telegram::prepare_file_target(&current_id, size) {
        Ok(t) => t,
        Err(e) => {
            log(
                "lane file target was refused",
                &serde_json::json!({"api_id": lane.api_id, "error": e}),
            );
            return None;
        }
    };
    // WARM-UP, not a gate.
    //
    // A lane whose reference is not its own answers 400 `FILE_REFERENCE_EXPIRED`
    // on the first probe. Measured 2026-11-28 on a cold title: `force=1&nocache=1`
    // answers an id that this session cannot read, and using it directly made two
    // lanes serve 0 bytes with 77/78 refused parts each while the refresh kept
    // asking for another direct id. A refused probe is therefore answered with ONE
    // `sendMedia` of the id the lane is HOLDING (not the body's id, which belongs
    // to another bot and answers MEDIA_EMPTY): the reply's reference is ours, and
    // it is cached and upserted like any other mint. A lane whose id is already
    // ours (a stored/upserted row) passes this probe and never sends.
    let mut target = target;
    for attempt in 0..2u32 {
        let (client, gate) = entry.pick_slot();
        match crate::telegram::fetch_range_gated(&client, gate.as_ref(), &target, 0, 4096).await {
            Ok(_) => break,
            Err(e) => {
                log(
                    "lane reference probe failed (warming)",
                    &serde_json::json!({
                        "api_id": lane.api_id,
                        "bot_id": bot,
                        "attempt": attempt + 1,
                        "error": e.message,
                        "file_reference": e.file_reference,
                        "flood_wait": e.flood_wait,
                    }),
                );
                if attempt == 1 {
                    log(
                        "lane still warming - keeping it in the body to heal on retry",
                        &serde_json::json!({"api_id": lane.api_id, "bot_id": bot}),
                    );
                    break;
                }
                // DO NOT BLOCK THE FIRST BYTE ON A MINT (2026-11-30).
                //
                // This awaited mint::resend() - a real sendMedia capped at 6 s -
                // for every lane before the body could start. On a cold code every
                // lane paid it, in waves, and the first byte landed at 26-27 s
                // (log: "local refresh timed out ... source=lane_direct timeout_secs=6"
                // from the same bots four times over). The body already has a
                // mid-body refresh path (CHANGE 1, `refreshed_ids`) that heals a dead
                // reference on the first failed part, so the mint belongs there.
                log(
                    "lane reference stale - keeping it in the body to heal (no mint before first byte)",
                    &serde_json::json!({"api_id": lane.api_id, "bot_id": bot, "error": e.message}),
                );
                break;
            }
        }
    }
    log(
        "lane reference minted for this body",
        &serde_json::json!({"api_id": lane.api_id, "bot_id": bot}),
    );
    Some(LaneIo::new(lane, entry, target, bot, current_id))
}

/// One selected lane for a body. The lane that already served the preflight
/// keeps its entry and its id: re-minting would spend an origin round-trip AND
/// invalidate the reference the primed head was read with.
#[allow(clippy::too_many_arguments)]
async fn body_lane(
    lane: std::sync::Arc<crate::lanes::Lane>,
    short_code: String,
    size: u64,
    held: String,
    primary_api_id: i32,
    primary_bot: String,
    primary_entry: std::sync::Arc<crate::telegram::BotEntry>,
    primary_target: crate::telegram::DocTarget,
    primary_id: String,
) -> Option<LaneIo> {
    if lane.api_id == primary_api_id && !primary_bot.is_empty() {
        return Some(LaneIo::new(
            lane,
            primary_entry,
            primary_target,
            primary_bot,
            primary_id,
        ));
    }
    lane_io_for(lane, &short_code, size, &held).await
}

pub async fn handle_download(state: &Arc<AppState>, ctx: &ReqCtx) -> Response {
    let started = std::time::Instant::now();
    // Public mode is the addon surface: the admin token is no longer embedded in
    // stream URLs, so the download route is public there and relies on the
    // existing per-IP limits. Private mode keeps the old auth gate exactly.
    if !download_allowed(
        ctx.addon_open,
        is_authenticated(ctx),
        crate::config::node_public_download(),
    ) {
        record_refusal(ctx, started, 401, "AUTH_REQUIRED", "Server password or token required", "", serde_json::json!({}));
        return json_response(
            401,
            &serde_json::json!({"ok": 0, "message": "Password required", "auth_required": true}),
        );
    }

    let encoded_qs = ctx.qs("d");
    let mut encoded = if encoded_qs.is_empty() {
        extract_payload_from_path(&ctx.path)
    } else {
        encoded_qs
    };
    if encoded.is_empty() {
        encoded = extract_payload_from_path(&ctx.raw_path);
    }
    let payload = if encoded.is_empty() {
        Value::Object(serde_json::Map::new())
    } else {
        decode_download_payload(&encoded)
    };

    match split_parts_from_payload(&payload) {
        Ok(Some(parts)) => return handle_split_download(state, ctx, &payload, parts, started).await,
        Ok(None) => {}
        Err(e) => {
            return json_response(
                400,
                &serde_json::json!({
                    "ok": 0,
                    "error": "BAD_PARTS",
                    "message": e,
                }),
            )
        }
    }

    let mut file_id = {
        let a = jstr(&payload, "file_id_mt");
        if a.is_empty() { jstr(&payload, "file_id") } else { a }
    };
    if file_id.is_empty() {
        file_id = ctx.first_param(&["file_id_mt", "file_id"]);
    }
    let mut short_code = jstr(&payload, "short_code");
    if short_code.is_empty() {
        short_code = ctx.first_param(&["short_code", "sc"]);
    }
    if short_code.is_empty()
        && file_id.is_empty()
        && !encoded.is_empty()
        && payload.as_object().map(|o| o.is_empty()).unwrap_or(true)
    {
        short_code = encoded.clone();
    }

    // Public stream rows name this host, but the bytes belong on a node. Choose
    // the node here, once per actual download request, so playback is spread
    // evenly instead of depending on which row the player picked.
    if crate::config::public_mode() && !short_code.is_empty() {
        if let Some(target) = crate::routes::node_redirect_url(ctx, &ctx.path) {
            return crate::respond::redirect(&target);
        }
    }
    let mut file_size = jnum(&payload, "file_size");
    if file_size == 0 {
        file_size = ctx.first_param(&["file_size", "size"]).parse().unwrap_or(0);
    }
    let mut file_name = {
        let a = jstr(&payload, "file_name");
        if a.is_empty() { ctx.first_param(&["file_name", "name"]) } else { a }
    };
    let mut file_mime = {
        let a = jstr(&payload, "mime");
        if a.is_empty() { ctx.first_param(&["mime", "mime_type"]) } else { a }
    };
    let mut bot_id = {
        let a = jstr(&payload, "bot_id");
        if a.is_empty() { ctx.first_param(&["bot_id"]) } else { a }
    };
    // (peer_id, message_id, updated_at, bot_id) from whichever resolve row is used,
    // so the log can show whether this bot holds a readable anchor at all.
    let mut src_anchor = (0u64, 0u64, 0u64, 0u64);
    // Set when the origin answered `fresh=1` with `use_message_id`: it saved a
    // relay send and handed back a message this bot can read instead.
    let mut read_only_msg: u64 = 0;
    // The peer that message lives in, so the anchor we store after a successful
    // read is complete and the next refresh is local.
    let mut read_only_peer: i64 = 0;

    // ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ Start the lanes' cold start NOW, in parallel with the pre-flight ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬
    //
    // Lane setup is where a body lost lanes: measured 2026-11-28, the first Play
    // of a cold title spent the pre-flight resolving, then started the lanes from
    // cold and dropped every lane whose mint missed the 6 s setup window
    // (`wanted: 6`, `lanes: 3`, 8.3 s to first byte). Widening that window is not
    // the fix ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â it is first-byte latency for every viewer ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â so the work is
    // OVERLAPPED: each non-primary lane starts minting here, and the body start
    // awaits these handles with only the REMAINDER of the window.
    let mut lane_premint: HashMap<i32, (std::time::Instant, tokio::task::JoinHandle<Option<LaneIo>>)> =
        HashMap::new();
    if !short_code.is_empty() && file_size > 0 && ctx.qs("lane").trim().is_empty() {
        if let Some(reg) = crate::lanes::registry() {
            let primary = reg.default_lane().api_id;
            for lane in reg.lanes() {
                if lane.api_id == primary || !lane.usable() {
                    continue;
                }
                let api_id = lane.api_id;
                let code = short_code.clone();
                let size = file_size;
                let started = std::time::Instant::now();
                let handle = tokio::spawn(async move { lane_io_for(lane, &code, size, "").await });
                lane_premint.insert(api_id, (started, handle));
            }
        }
    }

    if !short_code.is_empty() && crate::cache::get("flagged_malware", &short_code).is_some() {
        record_refusal(
            ctx,
            started,
            415,
            "MALICIOUS_PAYLOAD_DETECTED",
            "The file is an executable binary disguised as media.",
            &short_code,
            serde_json::json!({"file_name": file_name, "bot_id": bot_id}),
        );
        return json_response(
            415,
            &serde_json::json!({
                "ok": 0,
                "error": "MALICIOUS_PAYLOAD_DETECTED",
                "message": "The file is an executable binary disguised as media and has been removed.",
                "short_code": short_code,
            }),
        );
    }

    // Prefer the id an earlier request PROVED works, and take it EXACTLY as cached.
    //
    // This used to run only when the payload carried an id (`!file_id.is_empty()`).
    // Stream URLs built by this addon carry only the short_code, so the condition
    // was false for every real Play and each Range request resolved again ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the
    // player then re-asks on every seek, so a single playback fired a resolve per
    // range. That is what the user saw as "while playing it keeps requesting a new
    // file_id", and against a busy origin (HTTP 503 on `/resolve-file`) it is what
    // stretched the first byte to 11.7 s.
    //
    // A cached id is used whether or not it has been verified: it came from a
    // successful resolve, and the FILE_REFERENCE_EXPIRED path below re-resolves
    // exactly once when Telegram disagrees. 6 h is shorter than the 2 h cache TTL
    // only for the *verified* preference; an unverified hit is still better than a
    // network round-trip.
    let eff_bot = if bot_id.is_empty() { get_bot_id() } else { bot_id.clone() };
    if !short_code.is_empty() && !eff_bot.is_empty() {
        if let Some(entry) = resolve_shortcode_cached(&short_code, &eff_bot) {
            let cached_id = {
                let a = jstr(&entry, "file_id_mt");
                if a.is_empty() { jstr(&entry, "file_id") } else { a }
            };
            // A Bot API file_id is minted FOR ONE BOT: another bot cannot download
            // with it (and the reference inside it is not interchangeable either).
            // The cache is already keyed `short_code:bot_id`, and this second check
            // rejects an entry that names a different bot than the one we are about
            // to use ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â belt and braces, because using a foreign id can only fail
            // later (FILE_REFERENCE_EXPIRED) after a wasted round-trip.
            let entry_bot = jstr(&entry, "bot_id");
            let same_bot = entry_bot.is_empty() || entry_bot == eff_bot;
            // The anchor is stored with the row, so a cached id keeps its source.
            src_anchor = src_anchor_of(&entry);
            let verified = entry.get("verified_at").and_then(|v| v.as_i64()).unwrap_or(0);
            let resolved = entry.get("resolved_at").and_then(|v| v.as_i64()).unwrap_or(0);
            // A `file_reference` lives ~1 h, so an id is trusted only while it is
            // younger than that ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â measured, not guessed:
            //   ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ the reference inside a 2 h-cached id was ALWAYS dead, so every
            //     Eclipse track logged `FILE_REFERENCE_EXPIRED` on its first byte
            //     and then re-resolved;
            //   ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¢ the browser's `<audio>` gives the response ~20 s before it fires
            //     `error` ("Playback error - stream unavailable"), and the forced
            //     re-resolve can take longer than that.
            // An id that was never PROVEN by a real fetch (`verified_at == 0`) is
            // therefore only trusted while it is minutes old; anything older ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â or
            // any entry saved by an older build, which has neither stamp ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â is
            // refreshed BEFORE the first byte instead of after a failed one.
            // Two windows, not one 3000 s window: a Telegram `file_reference`
            // dies well inside an hour, so a 50-minute "fresh enough" test let a
            // dead reference start a Play and answer 400 on the first chunk ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â
            // measured on the phone (`F2tdzm`, `pVid3z`, `q8RbRv`). A PROVEN id
            // gets 20 minutes; one that was never fetched yet (prewarm output)
            // gets 10, because nobody has checked it.
            let stamped = if verified > 0 { verified } else { resolved };
            // An id stamped by a PREVIOUS process is dead no matter how young it
            // looks: a `file_reference` is bound to the session that minted it, and
            // a restart opens a new one. MEASURED 2026-11-07 after the fix above:
            // the only remaining `FILE_REFERENCE_EXPIRED` in the log was `ONtzzQ`,
            // a bare `range:""` request fired immediately after
            // `telegram session resumed`. 18 bodies served, that one failure.
            let from_this_process = stamped >= boot_at()
                || crate::session::session_is_continuous(if entry_bot.is_empty() {
                    &eff_bot
                } else {
                    &entry_bot
                });
            // MEASURED 2026-11-07 on the production build, from the live log: 7 of
            // 7 Eclipse plays started from an UNVERIFIED cached id and every one of
            // them died with `FILE_REFERENCE_EXPIRED (400)` before the first byte,
            // then recovered on a forced re-resolve ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â and the client had already
            // moved to the next song by then. That failure IS the "it skips the
            // song" symptom, so the 600 s trust window for an unverified id was
            // 600 s too generous: a `file_reference` is minted per send and is
            // dead long before the resolve answer is 10 minutes old.
            //
            // An unverified id is therefore NEVER fresh enough. It is dropped here
            // and the normal resolve mints a live reference: one origin call
            // (~0.4 s measured) instead of a guaranteed 400 plus a recovery the
            // player does not wait for. A PROVEN id (verified_at > 0) keeps its
            // 20-minute window ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â those are the ones that actually stream.
            // 60 s, not 0, for an UNVERIFIED id.
            //
            // MEASURED 2026-11-09, local log with a real player (BitChord walking
            // a 60 MB FLAC in ranges): `window = 0` means every request throws the
            // cached id away and asks the origin for a new one ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â and the origin
            // mints a NEW `file_reference` each time, which invalidates the one the
            // body currently streaming is still using. The result is a body that
            // dies at 64 KBÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€¦Ã¢â‚¬Å“1 MB on its next window:
            //
            //   cached file_id refused as stale {resolved_age_s:73, verified_age_s:-1}
            //   download served by bot            ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¦ only the prime arrived
            //   download attempt failed           FILE_REFERENCE_EXPIRED (400)
            //
            // and the client sits on "upgrading quality" forever because the
            // buffer it is filling keeps being thrown away.
            //
            // The 0 came from a real measurement too (2026-11-07: 7 of 7 plays
            // began with an unverified id and died before the first byte) ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â but
            // that was a TEN-MINUTE-old id. 60 s covers a normal playback burst
            // (one resolve per minute per track instead of one per range) while
            // still refusing anything old enough to be dead on arrival. A genuinely
            // dead id costs one attempt and the existing ladder re-resolves.
            let window = if verified > 0 { 1200 } else { 60 };
            let fresh_enough =
                stamped > 0 && from_this_process && now() - stamped < window;
            if !cached_id.is_empty() && !(fresh_enough && same_bot) {
                // Drop it, or the resolve below hands the same dead reference
                // straight back and the Play fails on the first byte.
                invalidate_resolve_cache(&short_code, &eff_bot);
                log(
                    "cached file_id refused as stale - refreshing before the first byte",
                    &serde_json::json!({
                        "short_code": short_code,
                        "verified_age_s": if verified > 0 { now() - verified } else { -1 },
                        "resolved_age_s": if resolved > 0 { now() - resolved } else { -1 },
                    }),
                );
                // THE ID IN HAND IS THAT SAME STALE ONE ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â let go of it.
                //
                // This route arrives holding a `file_id` from the caller's payload,
                // and that payload was built from the very cache entry just judged
                // stale. Dropping the cache but keeping the id used it anyway, so
                // nearly every track opened with
                //
                //   cached file_id refused as stale {resolved_age_s:569}
                //   download attempt failed {attempt:1, FILE_REFERENCE_EXPIRED (400)}
                //
                // and only played once the ladder had re-resolved. Clearing it makes
                // the ordinary cold start mint a live reference up front instead of
                // spending the first attempt discovering a dead one. Only when a
                // short code is in hand: without one there is nothing to resolve and
                // the payload's id is all we have.
                if !short_code.is_empty() {
                    file_id.clear();
                    file_size = 0;
                }
            }
            if !cached_id.is_empty() && fresh_enough && same_bot {
                if cached_id != file_id {
                    log(
                        "download using the cached file_id (no re-resolve)",
                        &serde_json::json!({"short_code": short_code, "verified": verified > 0}),
                    );
                }
                file_id = cached_id;
                bot_id = eff_bot.clone();
                let fs = entry.get("file_size").and_then(|v| v.as_u64()).unwrap_or(0);
                if file_size == 0 && fs > 0 {
                    file_size = fs;
                }
                if file_name.is_empty() {
                    let t = jstr(&entry, "title");
                    file_name = if t.is_empty() { jstr(&entry, "file_name") } else { t };
                }
                if file_mime.is_empty() {
                    let m = jstr(&entry, "mime");
                    file_mime = if m.is_empty() { jstr(&entry, "file_type") } else { m };
                }
            }
        }
    }

    /* ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ per-client abuse limits ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ */
    // Checked HERE, not at request entry: by now the short code (or the minted
    // file_id) is known, so a seek, a segmented download and a preload of the SAME
    // file fold onto one slot instead of spending the client's whole budget. That
    // is what keeps a 16-connection download manager and a scrub bar from ever
    // looking like a scraper ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â see `ratelimit.rs`.
    //
    // The guard MUST travel with the response body (it is moved into the streaming
    // task far below). Released when this function returns, it would cap *requests*
    // rather than live streams: the player's next Range request would be refused
    // while the first is still being served.
    let mut limit_guard: Option<crate::ratelimit::Guard> = None;
    if let Some(limit_key) = crate::ratelimit::client_key(ctx) {
        let limit_code = if short_code.is_empty() {
            file_id.clone()
        } else {
            short_code.clone()
        };
        match state.limits.acquire(
            &limit_key,
            &limit_code,
            state.max_titles_per_ip,
            state.max_bodies_per_ip,
        ) {
            Ok(g) => limit_guard = Some(g),
            Err(r) => return refuse_limit(ctx, started, r, &short_code),
        }
        // A COLD start is the only thing that costs the origin a resolve, so it is
        // the only thing charged. A seek, a bare `Range` request and a replay of a
        // warm short code arrive here with `file_id` already set and pay nothing.
        // A request with neither a code nor a payload is a 400 on the next branch,
        // not a resolve, so it is not charged either.
        let has_work = !short_code.is_empty() || !encoded.is_empty();
        if file_id.is_empty() && has_work {
            if let Err(wait) = state.limits.check_cold(
                &limit_key,
                state.cold_starts_per_ip,
                state.cold_start_window,
            ) {
                return refuse_limit(
                    ctx,
                    started,
                    crate::ratelimit::Refusal {
                        error: "IP_COLD_START_LIMIT",
                        message: "Too many new streams from this address. Please retry shortly.",
                        retry_after: wait,
                    },
                    &short_code,
                );
            }
        }
    }

    log(
        "download request received",
        &serde_json::json!({
            "file_id_present": !file_id.is_empty(),
            "short_code_present": !short_code.is_empty(),
            "encoded_present": !encoded.is_empty(),
            "file_size": file_size,
            "file_name": file_name,
            "mime": file_mime,
            // PHP logs the UA, and without it a retry loop cannot be attributed:
            // a browser/WebView cannot demux Matroska and aborts on the container,
            // while ExoPlayer plays it. `range` tells an initial `bytes=0-` probe
            // from a seek, which is how a looping player is told apart from one
            // that is merely slow to start.
            "ua": ctx.hdr("user-agent"),
            "range": ctx.hdr("range"),
        }),
    );

    // Nothing to serve is a CLIENT error, and it must not depend on the session.
    //
    // This check lived after `auto_provision_guest`, so a request carrying no file
    // id at all could spend a provision, or answer `503 Connecting guest bot in
    // progress` while one was starting, instead of the 400 the caller can act on.
    // The 30 s provision wait hid it; the cold-start gate caught it the moment that
    // wait became 3 s, with `/api/download` itself as the caller.
    if file_id.is_empty() && short_code.is_empty() && encoded.is_empty() {
        record_refusal(
            ctx,
            started,
            400,
            "MISSING_FILE_ID",
            "file_id or valid short_code is required for local browser download.",
            &short_code,
            serde_json::json!({"payload_len": 0, "bot_id": get_bot_id(), "pool_bots": 0}),
        );
        return json_response(
            400,
            &serde_json::json!({
                "ok": 0,
                "message": "file_id or valid short_code is required for local browser download.",
                "hint": "Pass a Bot API file id or shortcode to resolve the file.",
            }),
        );
    }

    let mut active_bot = get_bot_id();
    if !has_local_session("") {
        match auto_provision_guest(&state.telegram).await {
            Ok(prov) => {
                active_bot = prov.bot_id.clone();
                if bot_id.is_empty() || !has_local_session(&bot_id) {
                    bot_id = active_bot.clone();
                }
            }
            Err(prov) => {
                let connecting = is_guest_provision_in_progress();
                // A recorded login flood is retryable and the client has to be told
                // WHEN to come back: `429` + `retry_after` (the remaining wait), not
                // a `403` that reads like "connect your bot". Logging in again before
                // that duration ends is what extends it, so nothing here retries the
                // login ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â it only reports the deadline the login has to wait for.
                let flood =
                    crate::session::flood_seconds_in(prov.error.as_deref().unwrap_or(""))
                        .max(crate::session::flood_remaining_for(&bot_id));
                let message = if connecting {
                    "Connecting guest bot in progress. Please refresh or try again in a few seconds.".to_string()
                } else if flood > 0 {
                    format!(
                        "Telegram rate limit: bot login paused for another {}s. It clears by itself; playback works again after that.",
                        flood
                    )
                } else {
                    prov.error
                        .clone()
                        .unwrap_or_else(|| "Telegram Bot is not connected. Please connect your bot token in Settings to stream.".to_string())
                };
                let status = if connecting {
                    503
                } else if flood > 0 {
                    429
                } else {
                    403
                };
                let mut body = serde_json::json!({
                    "ok": 0,
                    "message": message,
                    // Verbatim reason from Telegram / the origin, never hidden.
                    "error_detail": prov.error.unwrap_or_default(),
                    "hint": if connecting {
                        "Guest bot session is initializing. Please refresh playback shortly."
                    } else if flood > 0 {
                        "Retrying the login before that wait expires only makes it longer, so wait for it to run out."
                    } else {
                        "Open Settings and connect your bot token."
                    },
                    "short_code": short_code,
                    "bot_id": bot_id,
                });
                if flood > 0 {
                    body["retry_after"] = serde_json::json!(flood);
                }
                record_refusal(
                    ctx, started, status,
                    if flood > 0 { "LOGIN_FLOOD" } else { "NO_SESSION" },
                    &body["message"].as_str().unwrap_or("").to_string(),
                    &short_code,
                    serde_json::json!({"flood_remaining": flood, "connecting": connecting}),
                );
                return json_response(status, &body);
            }
        }
    }

    // A bot is usable when this instance already holds its session file, OR when
    // the environment supplies its token (`BOT_TOKENS`) and it can be logged in
    // here on demand. Without the second half a scaled-out deploy only ever uses
    // the bots whose session happens to live on the instance the request landed
    // on ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â measured on Heroku: 5 dynos, 5 independent pools, the added bot used
    // by one dyno in five.
    //
    // The second half is gated on THIS bot having no recorded login wait. Telegram
    // applies the wait per token ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â measured on the six `BOT_TOKENS` bots: four were
    // waiting (1365/1369/1379/1381 s) while two signed in in under 400 ms ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â so a
    // session-less bot whose token is NOT waiting is perfectly usable and must stay
    // a candidate. Judging every bot by one bot's wait is what took the healthy
    // ones offline with the sick ones.
    let usable = |id: &str| {
        // A bot the ORIGIN has retired cannot resolve, however healthy its login
        // looked: `mark_bot_dead` recorded it, so stop routing streams to it.
        if crate::session::is_bot_dead(id) {
            return false;
        }
        // A bot whose SESSION is broken is not usable, however healthy its
        // network is: Telegram answered `AUTH_BYTES_INVALID`, and no number of
        // retries fixes an auth key. Skipped for 30 minutes (see
        // `mark_session_bad`) so a stream stops being routed to it.
        if session_is_bad(id) {
            return false;
        }
        has_local_session(id)
            || (crate::session::flood_remaining_for(id) == 0
                && crate::session::env_token_for(id).is_some())
    };

    // A Bot API `file_id` belongs to the bot that MINTED it ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â its embedded
    // `file_reference` is not interchangeable ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â so rotating bots for a request
    // that already carries a file_id is guaranteed to fail. Measured on a pool
    // burst against one stream URL: 5 of 12 ranges returned `410
    // FILE_REFERENCE_EXPIRED`, and every 410 body named a DIFFERENT bot than the
    // one the id had been resolved for. Rotation therefore only happens when we
    // still have to resolve (no `bot_id` in the payload), where `pick_pool_bot()`
    // is exactly what spreads the *resolves* over the pool, and the id it returns
    // is then bound to the bot that will use it.
    let bot_bound = !bot_id.is_empty();
    let picked = if !bot_bound && !short_code.is_empty() {
        pick_pool_bot().and_then(|p| {
            let id = jstr(&p, "bot_id");
            if id.is_empty() { None } else { Some(id) }
        })
    } else {
        None
    };
    // `pool_ready()`, not `get_bot_pool()`: the pool listing includes bots that
    // have never logged in on this instance, and those must not become download
    // candidates (see `session::pool_ready`).
    let pool_bot_ids: Vec<String> = if !bot_bound {
        crate::session::pool_ready().iter().filter_map(|b| {
            let id = jstr(b, "bot_id");
            if id.is_empty() { None } else { Some(id) }
        }).collect()
    } else {
        Vec::new()
    };
    let (chosen_bot, candidates) = plan_download_candidates(
        &bot_id,
        &short_code,
        &active_bot,
        picked.as_deref(),
        &pool_bot_ids,
        &usable,
    );
    bot_id = chosen_bot;

    let mut resolve_busy: Option<i64> = None;
    // The origin's own verdict when it refuses the BOT (not the file). Carried out
    // of the resolve block because the empty-`file_id` answer below has to say
    // "this bot is dead" instead of "the origin is busy".
    let mut resolve_bot_dead: Option<String> = None;
    if file_id.is_empty() && !short_code.is_empty() {
        // SERVING A PLAYER IS WORTH WAITING FOR.
        //
        // A player does not retry a 503 ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â it shows "stream error" and stops. So a
        // RETRYABLE condition is waited out here, inside a bounded budget, instead
        // of being handed to the caller as a hard error:
        //   * the origin-down gate (one transient timeout used to break every Play
        //     for the next 45 s), cleared so this probe is not fast-failed by it;
        //   * a busy relay's `retry_after` (the origin is working on exactly this
        //     code and will answer).
        // A dead bot and a genuine "not found" still stop immediately.
        // Budget measured from REQUEST start and never past the pre-flight hard cap.
        // The walkthrough measured a 51.87 s answer because the window used to start
        // after the resolve AND a transparent retry restarted the whole handler.
        let hard = started + std::time::Duration::from_secs(preflight_hard_cap_secs());
        let patient_until = (std::time::Instant::now()
            + std::time::Duration::from_secs(PREFLIGHT_PATIENT_SECS))
        .min(hard);
        let resolved = loop {
            crate::httpc::wp_clear_origin_down();
            // BOUND each attempt by what is left of the budget. One cold resolve can
            // take 13 s, and an unbounded attempt would spend the whole wait on a
            // single call and never get its retry (measured 2026-11-29: the patient
            // loop logged one wait, then the request still ended 503 although the
            // next attempt - a second later, outside the budget - served instantly).
            let remaining = patient_until.saturating_duration_since(std::time::Instant::now());
            let attempt = match tokio::time::timeout(
                remaining.max(std::time::Duration::from_secs(1)),
                resolve_shortcode_concurrent(&short_code, &candidates),
            )
            .await
            {
                Ok(v) => v,
                Err(_) => {
                    log(
                        "resolve exhausted the patience budget - answering busy",
                        &serde_json::json!({
                            "short_code": short_code,
                            "bot_id": bot_id,
                            "budget_s": PREFLIGHT_PATIENT_SECS,
                        }),
                    );
                    break Value::Null;
                }
            };
            let attempt_id = {
                let a = jstr(&attempt, "file_id_mt");
                if a.is_empty() { jstr(&attempt, "file_id") } else { a }
            };
            let attempt_msg = jstr(&attempt, "message");
            let busy = resolve_busy_wait(&attempt);
            // WAIT only when the origin said it is WORKING on this code (`retry_after`)
            // or this attempt armed the origin gate (a timeout/reset). A plain "no id"
            // with the origin answering ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â a 404 for a code that does not exist ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â is a
            // verdict, not a delay: measured 2026-11-29, `short_code=r` span the whole
            // 20 s budget and then got a transparent retry, doubling the wait for a
            // code that will never resolve.
            let gate_armed = crate::httpc::wp_origin_down_secs() > 0;
            let retryable = attempt_id.is_empty()
                && !crate::resolve::dead_bot_result(&attempt)
                && !attempt_msg
                    .to_ascii_lowercase()
                    .contains("not found for this request")
                && (busy.is_some() || gate_armed);
            if !retryable {
                break attempt;
            }
            let now = std::time::Instant::now();
            if now >= patient_until {
                break attempt;
            }
            let remaining = patient_until
                .saturating_duration_since(now)
                .as_secs()
                .max(1);
            let wait = busy.unwrap_or(2).clamp(1, remaining as i64);
            log(
                "resolve waiting instead of failing a player",
                &serde_json::json!({
                    "short_code": short_code,
                    "bot_id": bot_id,
                    "retry_after": busy,
                    "origin_down_secs": crate::httpc::wp_origin_down_secs(),
                    "wait_s": wait,
                }),
            );
            tokio::time::sleep(std::time::Duration::from_secs(wait as u64)).await;
        };
        let candidate_id = {
            let a = jstr(&resolved, "file_id_mt");
            if a.is_empty() { jstr(&resolved, "file_id") } else { a }
        };
        // `use_message_id` = the origin answered `fresh=1` by naming a message to
        // read instead of spending a relay send. Carried out of this block because
        // the byte path is what turns it into a target.
        if jnum(&resolved, "use_message_id") == 1 {
            read_only_msg = jnum(&resolved, "src_message_id");
            read_only_peer = jnum(&resolved, "src_peer_id") as i64;
        }
        let message = jstr(&resolved, "message");
        if candidate_id.is_empty() {
            if crate::resolve::dead_bot_result(&resolved) {
                // Permanent, and it is the origin's sentence, not ours: "origin
                // busy + Retry-After: 5" sent players into a retry loop against a
                // bot that had been deleted at Telegram (2026-11-20).
                let why = if message.trim().is_empty() {
                    "This bot token is dead. Remove it and add a working bot token.".to_string()
                } else {
                    message.clone()
                };
                log(
                    "download refused - the origin says this bot is dead",
                    &serde_json::json!({"short_code": short_code, "bot_id": bot_id, "reason": why}),
                );
                resolve_bot_dead = Some(why);
            } else if message.to_ascii_lowercase().contains("not found for this request") {
                log(
                    "download refused - WordPress does not have this short_code",
                    &serde_json::json!({"short_code": short_code}),
                );
                return json_response(
                    404,
                    &serde_json::json!({
                        "ok": 0,
                        "message": message,
                        "short_code": short_code,
                        "bot_id": bot_id,
                        "retried_bots": candidates.len(),
                    }),
                );
            } else {
                resolve_busy = resolve_busy_wait(&resolved);
            }
        }
        if !candidate_id.is_empty() {
            file_id = candidate_id;
            src_anchor = src_anchor_of(&resolved);            let rs = jnum(&resolved, "file_size");
            if rs > 0 {
                file_size = rs;
            }
            let name = {
                let t = jstr(&resolved, "title");
                if t.is_empty() { jstr(&resolved, "file_name") } else { t }
            };
            if !name.is_empty() {
                file_name = name;
            }
            let mime = {
                let m = jstr(&resolved, "mime");
                if m.is_empty() {
                    let ft = jstr(&resolved, "file_type");
                    if ft.is_empty() { file_mime.clone() } else { ft }
                } else {
                    m
                }
            };
            file_mime = guess_video_mime(&file_name, &mime);
            let rb = jstr(&resolved, "bot_id");
            if !rb.is_empty() {
                bot_id = rb;
            }
        }
    }

    if file_id.is_empty() {
        if let Some(reason) = resolve_bot_dead {
            // 410, NOT 503: a deleted bot is permanent. No `Retry-After`, because
            // there is no future moment at which this token relays again ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the
            // answer tells the caller to swap the token, and `/api/bots` has
            // already dropped the row (`mark_bot_dead`).
            record_refusal(
                ctx,
                started,
                410,
                "BOT_DEAD",
                &reason,
                &short_code,
                serde_json::json!({
                    "bot_id": bot_id,
                    "removed_from_pool": true,
                    "pool_bots": crate::session::get_bot_pool().len(),
                }),
            );
            return json_response(
                410,
                &serde_json::json!({
                    "ok": 0,
                    "error": "BOT_DEAD",
                    "message": reason,
                    "short_code": short_code,
                    "bot_id": bot_id,
                    "pool_bots": crate::session::get_bot_pool().len(),
                }),
            );
        }
        let down = crate::httpc::wp_origin_down_secs();
        // NO REDIRECT. A player hands the URL to a native player, and a 3xx on the
        // stream URL is NOT "retry the same byte range": measured 2026-11-29, three
        // 307s were handed out and ZERO `?retry=1` requests ever arrived, so the
        // "second attempt" never happened. Even a client that follows one may drop the
        // Range header and the byte offset with it. The wait therefore happens in THIS
        // response, and the answer is the retryable 503 after it.
        if let Some(wait) = resolve_busy {
            record_refusal(
                ctx,
                started,
                503,
                "ORIGIN_BUSY",
                "The origin is busy resolving this file. Retry shortly.",
                &short_code,
                serde_json::json!({"retry_after": wait, "bot_id": bot_id}),
            );
            let body = serde_json::json!({
                "ok": 0,
                "error": "ORIGIN_BUSY",
                "message": "The origin is busy resolving this file. Retry shortly.",
                "short_code": short_code,
                "retry_after": wait,
            });
            return Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::RETRY_AFTER, wait.to_string())
                .body(Body::from(serde_json::to_vec(&body).unwrap_or_default()))
                .unwrap_or_else(|_| json_response(503, &body));
        }
        let wait = down.max(5);
        let (status, stage, message) = empty_resolve_refusal(down);
        record_refusal(
            ctx, started, status, stage, message, &short_code,
            serde_json::json!({
                "payload_len": encoded.len(),
                "bot_id": bot_id,
                "pool_bots": candidates.len(),
                "origin_down_secs": down,
            }),
        );
        let body = serde_json::json!({
            "ok": 0,
            "error": stage,
            "message": message,
            "short_code": short_code,
            "retry_after": wait,
            "hint": "Retry the same stream in a few seconds.",
        });
        if status == 503 {
            return Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::RETRY_AFTER, wait.to_string())
                .body(Body::from(serde_json::to_vec(&body).unwrap_or_default()))
                .unwrap_or_else(|_| json_response(503, &body));
        }
        return json_response(400, &body);
    }

    file_name = stream_filename(&file_name, &file_mime);
    file_mime = guess_video_mime(&file_name, &file_mime);

    if file_size == 0 || file_name.is_empty() || file_mime.is_empty() {
        record_refusal(
            ctx, started, 400, "MISSING_FILE_META",
            "For Bot API file_id download, file_size, file_name, and mime are required.",
            &short_code,
            serde_json::json!({
                "has_file_size": file_size > 0,
                "has_file_name": !file_name.is_empty(),
                "has_mime": !file_mime.is_empty(),
                "file_id_len": file_id.len(),
                "bot_id": bot_id,
            }),
        );
        return json_response(
            400,
            &serde_json::json!({
                "ok": 0,
                "message": "For Bot API file_id download, file_size, file_name, and mime are required.",
                "hint": "Include file_size, file_name, and mime from your PencariMovie metadata response.",
            }),
        );
    }

    /* ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ global stream cap ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ */
    // At most `--max-streams` (default 256) downloads run at once; the rest
    // QUEUE for up to 5 s and then answer 503 + Retry-After, so 400+ viewers
    // queue deterministically instead of all opening a Telegram part at once.
    //
    // `--max-streams 0` / `PM_MAX_STREAMS=0` disables the cap: the gate is sized
    // to `Semaphore::MAX_PERMITS`, so this acquire is free and never 503s.
    let stream_permit = match tokio::time::timeout(
        std::time::Duration::from_secs(5),
        state.download_gate.clone().acquire_owned(),
    )
    .await
    {
        Ok(Ok(permit)) => Some(permit),
        Ok(Err(_)) => None,
        Err(_) => {
            log(
                "download refused - max-streams gate saturated",
                &serde_json::json!({"max_streams": state.max_streams, "short_code": short_code}),
            );
            record_refusal(
                ctx, started, 503, "STREAM_GATE_SATURATED",
                "Server busy streaming other viewers. Please retry shortly.",
                &short_code,
                serde_json::json!({"max_streams": state.max_streams, "retry_after": 1}),
            );
            return Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::RETRY_AFTER, "1")
                .body(Body::from(
                    serde_json::to_vec(&serde_json::json!({
                        "ok": 0,
                        "message": "Server busy streaming other viewers. Please retry shortly.",
                        "retry_after": 1,
                    }))
                    .unwrap_or_default(),
                ))
                .unwrap_or_else(|_| {
                    json_response(503, &serde_json::json!({"ok": 0, "retry_after": 1}))
                });
        }
    };

    /* ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ pick a bot ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ */
    let mut boot_err: Option<String> = None;
    let mut entry = None;
    let mut tried: Vec<String> = Vec::new();
    for candidate in std::iter::once(bot_id.clone())
        .chain(std::iter::once(active_bot.clone()))
        .chain(candidates.iter().cloned())
    {
        // The SAME predicate the candidate planner used, so planning and booting
        // cannot disagree: `has_local_session` alone would skip an env-supplied bot
        // on an instance that has not logged it in yet, so accept it and pass its
        // token through ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â unless a login flood makes that login impossible, in
        // which case skipping it is the whole point.
        let env_token = crate::session::env_token_for(&candidate);
        if candidate.is_empty() || !usable(&candidate) || tried.contains(&candidate) {
            continue;
        }
        tried.push(candidate.clone());
        match state.telegram.boot(&candidate, env_token.as_deref()).await {
            Ok(e) => {
                bot_id = candidate;
                entry = Some(e);
                break;
            }
            Err(e) => {
                // Recorded against THIS bot: the wait is per token, so the next
                // candidate ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â and the next request ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â may sign in fine. `boot()`
                // records it too; this keeps the caller's view honest.
                crate::session::note_flood_for(&candidate, &e);
                log("download boot failed for bot", &serde_json::json!({"bot_id": candidate, "error": e}));
                boot_err = Some(e);
            }
        }
    }
    if entry.is_none() {
        match auto_provision_guest(&state.telegram).await {
            Ok(prov) => {
                bot_id = prov.bot_id.clone();
                match state.telegram.boot(&prov.bot_id, None).await {
                    Ok(e) => entry = Some(e),
                    Err(e) => boot_err = Some(e),
                }
            }
            Err(prov) => boot_err = prov.error,
        }
    }
    // `mut`, because a one-bot pool has to evict and re-boot this entry when a
    // stall repeats ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â see [`stall_needs_reconnect`].
    let Some(mut entry) = entry else {
        // A Telegram login flood is retryable and must NOT look like "your bot is
        // gone": answer 429 + retry_after so a player backs off instead of
        // hammering the login (each retry re-arms FLOOD_WAIT).
        // Advertise the wait THIS bot quoted, not a global flag: `boot()` records
        // it per token and the error text carries the value.
        let flood = crate::session::flood_seconds_in(boot_err.as_deref().unwrap_or(""))
            .max(crate::session::flood_remaining_for(&bot_id));
        let status = if flood > 0 { 429 } else { 403 };
        let reason = if flood > 0 { "RATE_LIMITED" } else { "NO_SESSION" };
        record_refusal(
            ctx, started, status, reason,
            &boot_err.clone().unwrap_or_else(|| "No valid Telegram session.".to_string()),
            &short_code,
            serde_json::json!({
                "bots_tried": tried.len(),
                "boot_error": boot_err.clone().unwrap_or_default(),
                "flood_remaining": flood,
            }),
        );
        let detail = boot_err
            .clone()
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let last = crate::session::flood_last_error();
                if last.is_empty() { None } else { Some(last) }
            })
            .unwrap_or_default();
        let mut body = serde_json::json!({
            "ok": 0,
            "message": boot_err.unwrap_or_else(|| "No valid Telegram session.".to_string()),
            // The verbatim Telegram error, always present so nothing is hidden
            // behind a friendly line: "rpc error 420: FLOOD_WAIT caused by
            // auth.importBotAuthorization (value: 460)", "API credentials are
            // missing: ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¦", "bot sign-in failed: ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¦".
            "error_detail": detail,
            "hint": if flood > 0 {
                "Telegram rate limited the bot login. This clears by itself; retry shortly."
            } else {
                "Call /api/botlogin first to authenticate."
            },
        });
        if flood > 0 {
            body["retry_after"] = serde_json::json!(flood);
        }
        return json_response(status, &body);
    };

    // Which bot actually serves this request. `pick_pool_bot()` round-robins over
    // the pool, so a burst must show several bot ids here ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â that is how streaming
    // load balancing is verified (group the lines by bot_id in the logs).
    log(
        "download served by bot",
        &serde_json::json!({
            "bot_id": bot_id,
            "short_code": short_code,
            "pool_size": candidates.len(),
            "range": ctx.hdr("range"),
            // The whole pre-flight, request -> first byte. This interval had no line of
            // its own, which is why five fixes in a row moved the cold total by zero.
            "preflight_ms": started.elapsed().as_millis() as u64,
            // The re-read anchor: a stored source means an expired reference can be
            // renewed by messages.getMessages instead of a relay send. `src_age_s`
            // -1 means this bot has no anchor and only a send can renew it.
            "src_peer": src_anchor.0,
            "src_msg": src_anchor.1,
            "src_age_s": if src_anchor.2 > 0 { now().saturating_sub(src_anchor.2 as i64) } else { -1 },
            "src_bot": src_anchor.3,
        }),
    );

    file_name = stream_filename(&file_name, &file_mime);
    file_mime = guess_video_mime(&file_name, &file_mime);

    /* ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ stream ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ */
    let range_header = ctx.hdr("range");
    let range = if range_header.is_empty() {
        None
    } else {
        parse_range_header(&range_header, file_size)
    };
    if !range_header.is_empty() && range.is_none() {
        record_refusal(
            ctx, started, 416, "BAD_RANGE",
            "The client sent a Range this file cannot satisfy.",
            &short_code,
            serde_json::json!({"range_header": range_header, "file_size": file_size}),
        );
        return Response::builder()
            .status(StatusCode::RANGE_NOT_SATISFIABLE)
            .header(header::CONTENT_RANGE, format!("bytes */{}", file_size))
            .body(Body::empty())
            .unwrap_or_else(|_| json_response(500, &serde_json::json!({"ok": 0})));
    }
    let (start, end) = match range {
        Some(r) => (r.start, r.end),
        None => (0, file_size.saturating_sub(1)),
    };
    let total = end.saturating_sub(start) + 1;
    // Align the fetch base to **1 MB**, not 4096.
    //
    // `plan_limit(pos, MB)` picks the largest `4096 << k` that divides `pos` and
    // does not cross a 1 MB boundary. For a 4096-only-aligned `pos` that can
    // collapse to 4 KB, and `fetch_range_once()` then has to SKIP `pos / 4 KB`
    // chunks ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â for a seek to ~900 MB that is ~220,000 skipped parts, i.e. the
    // request hangs (measured: `bytes=900000000-` returned 0 bytes in 15 s).
    // 1 MB alignment makes every window start a legal full-size part, so a seek
    // costs at most one discarded chunk instead of a 220k-step walk.
    let aligned = (start / crate::telegram::MB) * crate::telegram::MB;

    let mut target: DocTarget = if file_id.is_empty() && read_only_msg > 0 {
        // The origin named a message instead of sending: read it and stream from
        // the document it returns. Costs one `messages.getMessages`, no relay.
        match crate::mint::read_target(&bot_id, &short_code, read_only_msg as i32, read_only_peer).await {
            Some(t) => {
                log(
                    "download target built from the origin's message id",
                    &serde_json::json!({"short_code": short_code, "bot_id": bot_id, "msg_id": read_only_msg}),
                );
                t
            }
            None => {
                record_refusal(
                    ctx, started, 503, "MESSAGE_UNREADABLE",
                    "The origin named a message this bot can no longer read.",
                    &short_code,
                    serde_json::json!({"msg_id": read_only_msg, "bot_id": bot_id}),
                );
                return json_response(
                    503,
                    &serde_json::json!({
                        "ok": 0,
                        "message": "The origin named a message this bot can no longer read.",
                        "short_code": short_code,
                    }),
                );
            }
        }
    } else {
        match prepare_file_target(&file_id, file_size) {
        Ok(t) => t,
        Err(e) => {
            record_refusal(
                ctx, started, 500, "BAD_FILE_ID", &e, &short_code,
                serde_json::json!({"file_id_len": file_id.len(), "file_size": file_size, "bot_id": bot_id}),
            );
            return json_response(500, &serde_json::json!({"ok": 0, "message": e}));
        }
        }
    };

    // NO ALAC TRANSCODE ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â every file takes the byte-for-byte path below.
    //
    // There used to be a branch here that pulled the whole `.m4a`, decoded ALAC
    // to ~150 MB of PCM and served it as WAV, because symphonia 0.5 has no ALAC
    // decoder and neither does Android. It cost 43 s to the first byte on a
    // 49 MB track, a per-track disk cache, a codec probe with head and tail
    // windows, and most of the audio bugs of this release:
    //   * a SHORT probe read was taken as a verdict, so raw ALAC went out as
    //     `audio/mp4` and the player could not decode it (`kuMkZf`);
    //   * a dead `file_reference` did the same (`K58jYr`);
    //   * a cold cache was slower than the player's patience, so the track was
    //     skipped and the next one started;
    //   * the background warm-up answered 503 forever (`L5vw9B`).
    // The same recording is indexed as FLAC ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â which every Android build plays
    // natively and which streams raw with Range support ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â so the search ranking
    // now prefers the playable containers (see `fastdownloader_api_search_music`
    // on the origin) and `.m4a` is served like any other file. An AAC `.m4a`
    // plays natively; an ALAC one is no longer ranked first, and nothing tries
    // to transcode it.

    // Only the CLIENT comes from the slot: the pre-flight no longer draws its
    // parts from that connection's `--inflight` budget ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â see [`PRIME_PARTS`] for
    // the measurement that made sharing it answer `503 parts busy` to a player's
    // first byte.
    let mut client = entry.pick_slot().0;

    // `mut`, because a STALLED PART earns extra attempts ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â see the
    // `PART_STALL_PREFIX` arm: MadelineProto retries a part in place until the
    // client disconnects (`downloadPart()` has no attempt counter), and the
    // closest a bounded engine can get is "keep trying while the hard cap lasts".
    let mut max_attempts: u32 = if short_code.is_empty() { 1 } else { 4 };
    let mut first: Option<Vec<u8>> = None;
    let mut last_err: Option<crate::telegram::GramErr> = None;
    // Counts as activity for the app's indicator/battery saver while we resolve
    // and pull the priming chunk; dropped when this function returns (either the
    // stream takes over or we give up).
    let _preflight_activity = ActivityGuard::new(&ACTIVE_PREFLIGHTS);
    let preflight_started = std::time::Instant::now();
    let mut preflight_deadline =
        preflight_started + std::time::Duration::from_secs(preflight_budget_secs());
    // The budget REFRESHES whenever an attempt earns a retry by making progress
    // (fresh `file_id`, or an alternate bot whose reference is valid), but never
    // past this hard cap.
    //
    // Without the refresh, a re-resolve whose new reference was never tried killed
    // playback. Measured on the phone (`short_code QbgnM0`, libmpv): attempt 1
    // answered `FILE_REFERENCE_EXPIRED (400)` after ~140 s, the forced re-resolve
    // then returned a valid id, and the loop-top check compared against the
    // ORIGINAL 20 s deadline, broke out immediately, and the player got
    // `410 FILE_REFERENCE_EXPIRED` ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â with a working reference sitting in `target`.
    let hard_deadline = preflight_started + std::time::Duration::from_secs(preflight_hard_cap_secs());

    // Prime with ONE chunk, never with `total`. `total` is the whole remaining
    // range, so a plain GET of a 4 GB file (which is what `<video>` sends on
    // startup ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â no Range header) tried to download 4 GB into memory before the
    // response headers were written: the player sat at `readyState 0 /
    // networkState 2` forever and Nuvio logged "still downloading data".
    // A Range request looked fine only because there `total` was already small.
    // See `prime_window()`: the priming fetch must cross the `skip0` gap between
    // `aligned` and `start`, or the prime is discarded and the tail range stalls.
    let (skip0, prime_want) = prime_window(start, aligned, total, file_size);
    let _ = skip0;
    // How many times a saturated connection has already been waited out ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â see
    // the `GATE_BUSY_PREFIX` arm below.
    let mut prime_busy = 0u32;
    // The window the NEXT prime attempt may spend. The first attempt gets the
    // full window; a retry after one saturation gets
    // [`PRIME_GATE_RETRY_WAIT_SECS`], because a stalled pipe is not going to
    // answer just because we waited longer.
    let mut prime_wait = prime_gate_wait_secs();
    // CONSECUTIVE stalls in THIS request. A busy pool recovers by waiting, but a
    // stalled part is a dead socket, so the streak is the evidence that waiting
    // and re-picking have already failed ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â see [`stall_needs_reconnect`].
    let mut stall_streak = 0u32;
    // One bot means `pick_slot()` has nowhere to rotate to, which is the install
    // that burned nine 12 s windows on one stall (measured: `pool_size: 1`).
    let _one_bot_pool = candidates.len() <= 1;
    // The plugin's own `retry_after` when its relay refused to mint a fresh
    // reference. Carried to the give-up branch so the client gets a 503 it can
    // act on instead of a 500 that reads as "this track is broken".
    let mut origin_busy = 0i64;
    let mut attempt: u32 = 0;
    while attempt < max_attempts {
        attempt += 1;
        if std::time::Instant::now() >= preflight_deadline {
            log(
                "pre-flight budget exhausted - giving up before the client has data",
                &serde_json::json!({"short_code": short_code, "attempt": attempt, "budget_s": preflight_budget_secs()}),
            );
            break;
        }
        // One prime at a time for this file ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â see [`prime_lock`]. Bounded, and on
        // timeout the prime goes ahead anyway: waiting forever behind a sibling
        // range of the same track is worse than a little overlap.
        let prime_slot = prime_lock(if short_code.is_empty() {
            "*"
        } else {
            short_code.as_str()
        });
        let _prime_guard = match tokio::time::timeout(
            std::time::Duration::from_secs(prime_gate_wait_secs()),
            prime_slot.lock(),
        )
        .await
        {
            Ok(guard) => Some(guard),
            Err(_) => None,
        };
        match fetch_prime_gated(&client, &target, aligned, prime_want, prime_wait, &bot_id).await {
            Ok(buf) => {
                // The reference is PROVEN here, which is the earliest it can be
                // proven ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â see [`mark_reference_verified`] for the measured loop
                // this breaks.
                mark_reference_verified(
                    &short_code,
                    &bot_id,
                    &file_id,
                    file_size,
                    &file_name,
                );
                // THE FILE'S OWN HEADER, READ ONCE AND CACHED.
                //
                // A FLAC or ALAC sent as a Telegram `document` carries no Audio
                // attribute, so nothing downstream knows how long it is ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â and
                // every quality signal is derived from the length, so such a
                // track could never present as hi-res. These bytes are already
                // here (this is the 512 KB prime, for a FLAC header that ends at
                // byte 42), so the cost is a slice, not a fetch.
                //
                // `aligned == 0` only: a seek primes from the middle of the file,
                // where there is no header to read.
                if aligned == 0 && !short_code.is_empty() {
                    crate::music::remember_head(&short_code, file_size, &buf);
                }
                first = Some(buf);
                break;
            }
            Err(e) => {
                // A STALL IS THE WIRE, and the streak only counts stalls: any
                // other outcome means the connection answered, so the evidence
                // that a reconnect is needed has to start over.
                let stalled_part = e.message.starts_with(PART_STALL_PREFIX);
                stall_streak = if stalled_part { stall_streak + 1 } else { 0 };
                log(
                    "download attempt failed",
                    &serde_json::json!({
                        "attempt": attempt,
                        "max_attempts": max_attempts,
                        "error": e.message,
                        "short_code": short_code,
                    }),
                );
                // Saturation is not a dead file, and it is not a refusal either.
                //
                // MEASURED 2026-11-09: `503 parts busy` was the single thing that
                // turned a busy connection into a track that never played, because
                // BitChord's reaction to a refused range is to restart the whole
                // download from byte 0 ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â which is another body, more parts, and a
                // deeper queue. So one saturation is waited out and retried, and
                // only the second one is refused. The hard deadline still bounds
                // this, so a genuinely stuck connection cannot hold a worker.
                if stalled_part || e.message.starts_with(GATE_BUSY_PREFIX) {
                    // ONLY THE EMPTY POOL earns a budget. A stalled part is a dead
                    // socket: waiting again cannot help, and spending the same two
                    // tries on it would turn a carrier blip into a refused play
                    // exactly like the pool case did.
                    if !stalled_part {
                        prime_busy += 1;
                        if prime_busy >= 2 {
                            last_err = Some(e);
                            break;
                        }
                    } else {
                        // A STALLED PART IS NOT A BUSY POOL, so it does not spend
                        // the pool budget (two tries) and it is not refused on the
                        // second attempt. MadelineProto's `downloadPart()` retries
                        // the same part in place with no counter at all, exiting
                        // only on client cancellation; its whole answer to
                        // `FloodWait`, `Timeout (-503)` and a reset socket is
                        // "wait, then ask again". A request whose FIRST BYTE has
                        // not been sent is in the same position ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â nothing can be
                        // corrupted by another attempt ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â so the honest bound is the
                        // hard cap, not a 12 s window. Measured on the phone: DC3
                        // was reset for ~60 s (`dc candidate ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¦ step:` 8 ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â‚¬Å¾Ã‚Â¢ 21) and a
                        // 4-attempt engine gave up inside the first blip.
                        max_attempts = stall_attempt_budget(attempt, max_attempts);
                    }
                    last_err = Some(e);
                    // ROTATE THE CONNECTION, not just the wait.
                    //
                    // `pick_slot()` advances to the next worker, which is the only
                    // reaction that can help once the current socket has been reset
                    // or has stopped answering. The pre-flight used to reach this
                    // only after burning a whole window on the dead socket; a
                    // stalled part now gets here in about 2 s.
                    let (next_client, _next_gate) = entry.pick_slot();
                    client = next_client;
                    // ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¦BUT A ONE-BOT POOL HAS NOTHING TO ROTATE TO, and the pick
                    // above hands back the same dead session. MEASURED 2026-11-25
                    // (`short_code 96wp5L`, `pool_size: 1`): nine attempts of 12 s
                    // each on one socket that had stopped answering, with all 12
                    // permits free, and the player never got a first byte.
                    // Evicting the cached entry and booting the bot again is the
                    // only thing that produces new sockets here.
                    if stall_needs_reconnect(stalled_part, stall_streak, candidates.len()) {
                        match reboot_stalled_bot(&bot_id).await {
                            Ok(fresh) => {
                                client = fresh.pick_slot().0;
                                entry = fresh;
                                stall_streak = 0;
                                log(
                                    "stalled session evicted - reconnecting the bot",
                                    &serde_json::json!({
                                        "short_code": short_code,
                                        "bot_id": bot_id,
                                        "attempt": attempt,
                                    }),
                                );
                            }
                            Err(e) => log(
                                "reconnect after a stall failed",
                                &serde_json::json!({
                                    "short_code": short_code,
                                    "bot_id": bot_id,
                                    "attempt": attempt,
                                    "error": e,
                                }),
                            ),
                        }
                    }
                    // A busy pool is retried with a SHORT window (waiting longer
                    // cannot free a permit). A stalled part gets the FULL window
                    // back on a multi-bot pool: the part ladder inside already
                    // spends ~2.2 s, and a silent wire is the one case where
                    // waiting longer is exactly what MadelineProto does. A one-bot
                    // pool has nowhere to rotate to, so the full window only buys
                    // another 12 s of the same dead socket ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â it gets 3 s.
                    // HONOUR THE WAIT THE SERVER ASKED FOR. A flood on a file part is
                    // not "come back in 12 s": MadelineProto measured that the next
                    // request after a FLOOD_WAIT_1/2 goes through, and over-waiting is
                    // what turns one stall into nine windows (danog/MadelineProto#1948).
                    // Capped so a pathological value cannot park the request.
                    let next_wait = match last_err.as_ref().and_then(|e| e.flood_wait) {
                        Some(secs) => secs.clamp(1, 30),
                        None if stalled_part => prime_retry_wait_secs(),
                        None => PRIME_GATE_RETRY_WAIT_SECS,
                    };
                    log(
                        "pre-flight stalled - rotating the worker before the retry",
                        &serde_json::json!({
                            "short_code": short_code,
                            "attempt": attempt,
                            "max_attempts": max_attempts,
                            "gate_free": prime_gate().available_permits(),
                            "gate_parts": PRIME_PARTS,
                            "next_wait_s": next_wait,
                            "stalled_part": stalled_part,
                            "error": last_err.as_ref().map(|e| e.message.clone()).unwrap_or_default(),
                        }),
                    );
                    prime_wait = next_wait;
                    tokio::time::sleep(std::time::Duration::from_millis(250)).await;
                    preflight_deadline = (std::time::Instant::now()
                        + std::time::Duration::from_secs(prime_wait))
                        .min(hard_deadline);
                    continue;
                }
                let file_ref = e.file_reference;
                last_err = Some(e);
                if file_ref && !short_code.is_empty() {
                    invalidate_resolve_cache(&short_code, &bot_id);
                    log(
                        "file reference expired, refreshing the id this request holds",
                        &serde_json::json!({"short_code": short_code, "attempt": attempt}),
                    );
                    // CHANGE 1+2: the local re-send of `file_id` is the LAST rung
                    // inside this call ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the origin's `fresh=1` mint runs first, and
                    // its `force=1&nocache=1` re-mint only when neither produced an id.
                    let Some(mut fresh) = resolve_bounded(
                        resolve_shortcode_fresh_from(&short_code, &bot_id, Some(file_id.as_str())),
                        &short_code,
                    )
                    .await
                    else {
                        // The origin did not answer inside the budget: a retryable
                        // 503 now beats a first byte half a minute from now.
                        origin_busy = origin_busy.max(PREFLIGHT_RESOLVE_SECS as i64);
                        break;
                    };
                    let mut new_id = id_of(&fresh);
                    // Keep any `retry_after` seen along the way: the FORCED resolve
                    // is the one that answers "busy" and carries it, and the plain
                    // fallback below overwrites `fresh` with a 200 that has none.
                    let mut retry_after = jnum(&fresh, "retry_after");
                    // The FORCED resolve can fail upstream while the plain one still
                    // works. Measured on the phone: every
                    // `resolve-file?ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¦&force=1&nocache=1` answered **HTTP 503** while
                    // `/api/resolve-shortcode` for the same short_code returned a
                    // valid file_id, so all four attempts re-tried the same expired
                    // reference and playback died with
                    // `410 FILE_REFERENCE_EXPIRED`. A stale reference must never be
                    // retried while a working resolve exists.
                    if new_id.is_empty() || new_id == file_id {
                        log(
                            "forced resolve gave no new id - falling back to the plain resolve",
                            &serde_json::json!({"short_code": short_code, "bot_id": bot_id}),
                        );
                        if let Some(v) =
                            resolve_bounded(resolve_shortcode(&short_code, &bot_id, false), &short_code)
                                .await
                        {
                            fresh = v;
                            new_id = id_of(&fresh);
                            retry_after = retry_after.max(jnum(&fresh, "retry_after"));
                        }
                    }
                    // Last resort: the payload may name a bot whose session no longer
                    // exists (a reinstall wipes it). The ACTIVE bot can still resolve.
                    if new_id.is_empty() || new_id == file_id {
                        let active = get_bot_id();
                        if !active.is_empty() && active != bot_id {
                            log(
                                "resolve still stale - trying the active bot",
                                &serde_json::json!({"short_code": short_code, "active_bot_id": active}),
                            );
                            if let Some(v) =
                                resolve_bounded(resolve_shortcode(&short_code, &active, false), &short_code)
                                    .await
                            {
                                fresh = v;
                                new_id = id_of(&fresh);
                                retry_after = retry_after.max(jnum(&fresh, "retry_after"));
                            }
                        }
                    }
                    if !new_id.is_empty() && new_id != file_id {
                        file_id = new_id;
                        let fs = jnum(&fresh, "file_size");
                        if fs > 0 {
                            file_size = fs;
                        }
                        match prepare_file_target(&file_id, file_size) {
                            Ok(t) => target = t,
                            Err(err) => {
                                record_refusal(
                                    ctx, started, 500, "BAD_FILE_ID_AFTER_RESOLVE", &err, &short_code,
                                    serde_json::json!({"file_size": file_size, "bot_id": bot_id, "attempt": attempt}),
                                );
                                return json_response(500, &serde_json::json!({"ok": 0, "message": err}));
                            }
                        }
                        let fb = jstr(&fresh, "bot_id");
                        if !fb.is_empty() && fb != bot_id && has_local_session(&fb) {
                            bot_id = fb;
                            if let Ok(e) = state.telegram.boot(&bot_id, None).await {
                                client = e.pick_slot().0;
                            }
                        }
                        // Progress: give the retry that uses this new reference
                        // its own window (bounded by the hard cap).
                        preflight_deadline = (std::time::Instant::now()
                            + std::time::Duration::from_secs(preflight_budget_secs()))
                            .min(hard_deadline);
                        continue;
                    }
                    // Same id back: walk the pool for a bot whose reference is valid.
                    let mut switched = false;
                    for alt_bot in candidates.clone() {
                        if alt_bot.is_empty() || alt_bot == bot_id || !has_local_session(&alt_bot) {
                            continue;
                        }
                        let alt = resolve_shortcode(&short_code, &alt_bot, true).await;
                        let alt_id = {
                            let a = jstr(&alt, "file_id_mt");
                            if a.is_empty() { jstr(&alt, "file_id") } else { a }
                        };
                        if alt_id.is_empty() || alt_id == file_id {
                            continue;
                        }
                        let Ok(alt_entry) = state.telegram.boot(&alt_bot, None).await else {
                            continue;
                        };
                        bot_id = alt_bot.clone();
                        file_id = alt_id;
                        let fs = jnum(&alt, "file_size");
                        if fs > 0 {
                            file_size = fs;
                        }
                        if let Ok(t) = prepare_file_target(&file_id, file_size) {
                            target = t;
                        }
                        client = alt_entry.pick_slot().0;
                        log(
                            "file reference expired, trying alternate bot from pool",
                            &serde_json::json!({"short_code": short_code, "alt_bot_id": alt_bot}),
                        );
                        switched = true;
                        break;
                    }
                    let _ = switched;
                    // The plugin refuses a refresh with
                    // `503 {"ok":0,"message":"Server busy resolving file, please
                    // retry shortly.","retry_after":5}` when its relay is busy.
                    // Four attempts fired back-to-back all land inside that same
                    // window (measured: 4 ÃƒÆ’Ã†â€™Ãƒâ€ Ã¢â‚¬â„¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â 503 in ~20 s, then
                    // `410 FILE_REFERENCE_EXPIRED`), so the wait it asks for is
                    // the difference between "plays" and "this title is broken".
                    if attempt < max_attempts {
                        // http_json() drops the body of a non-2xx, so the plugin's
                        // own `retry_after` (5 s) is usually lost ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â fall back to a
                        // short linear backoff. Without it the four attempts run
                        // back-to-back (~2 s apart, measured) inside one "Server
                        // busy resolving file" window and the stream dies with 410.
                        let secs = if retry_after > 0 {
                            retry_after.clamp(1, 10)
                        } else {
                            (attempt as u64).clamp(1, 4)
                        };
                        // ANSWER THE RETRY, DO NOT SLEEP THROUGH IT.
                        //
                        // The plugin has just said "busy, retry shortly" and named
                        // the wait. Sleeping here spends a first byte the player
                        // has already given up on: MEASURED 2026-11-09 on
                        // `R1kYa6` (TUIDE ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â· SUN KISS), two ranges answered 503
                        // after **36 s** and **24 s** with `retry_after:5` in the
                        // answer we eventually sent. A player retries on that
                        // header in five seconds; waiting thirty-five to say it is
                        // the worst of both. MadelineProto does the same thing with
                        // `FloodWaitError` ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the wait is the caller's, not the
                        // transport's.
                        origin_busy = origin_busy.max(secs as i64);
                        log(
                            "resolve busy upstream - answering a retryable 503 instead of waiting",
                            &serde_json::json!({"short_code": short_code, "retry_after": secs, "attempt": attempt}),
                        );
                        break;
                    }
                    continue;
                }
                // Not a reference error: a TRANSPORT reset. grammers reports it
                // as `request error: read 0 bytes` / `reset by peer` /
                // `broken pipe` ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the TCP connection to the datacentre went away
                // mid-read, which the file itself has nothing to do with.
                //
                // MEASURED 2026-11-08 from the live log: one music short_code
                // (`o7miXT`) failed attempts 1, 2 and 3 inside six seconds with
                // that same message and the player stalled, because the old code
                // here called `boot()` and `boot()` hands back the pooled entry
                // UNCHANGED when no token is given ([`crate::telegram`] line 462),
                // so the retry ran instantly on the worker slot that had just
                // died. Rotate the slot and let the reconnect breathe.
                if let Ok(e) = state.telegram.boot(&bot_id, None).await {
                    client = e.pick_slot().0;
                }
                if attempt < max_attempts {
                    let ms = 250u64 * attempt as u64;
                    log(
                        "transport reset - rotating the worker before the next attempt",
                        &serde_json::json!({
                            "short_code": short_code,
                            "attempt": attempt,
                            "wait_ms": ms,
                            "transport": last_err.as_ref().map(|e| e.transport).unwrap_or(false),
                        }),
                    );
                    tokio::time::sleep(std::time::Duration::from_millis(ms)).await;
                    // A retry that survived a dead connection is progress, so it
                    // gets its own window (bounded by the hard cap) ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â same rule as
                    // the reference-expiry path above.
                    preflight_deadline = (std::time::Instant::now()
                        + std::time::Duration::from_secs(preflight_budget_secs()))
                        .min(hard_deadline);
                }
            }
        }
    }

    let Some(first_buf) = first else {
        let err = last_err.unwrap_or(crate::telegram::GramErr {
            message: "download failed".to_string(),
            ..Default::default()
        });
        log(
            "download failed",
            &serde_json::json!({
                "error": err.message,
                "short_code": short_code,
                "bot_id": bot_id,
                "flood_wait": err.flood_wait,
            }),
        );
        // THE ORIGIN WOULD NOT MINT A FRESH REFERENCE.
        //
        // Same answer as saturation, and for the same reason: the origin is busy
        // for a few seconds, so `500` ("this track is broken") is the one thing
        // the client must not be told. MEASURED 2026-11-09 on `R1kYa6`
        // (TUIDE ÃƒÆ’Ã†â€™ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â· SUN KISS): the pre-flight spent 27 s inside the resolve ladder
        // while `resolve-file` answered 503 with `retry_after:5`, gave up, and
        // answered `500` ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the player re-requested the same range straight after
        // and it played, which reads to a listener as the track looping.
        if origin_busy > 0 || err.message.contains("-503") {
            let retry_after = origin_busy.clamp(2, 10) as u64;
            record_refusal(
                ctx,
                started,
                503,
                "ORIGIN_BUSY_RESOLVE",
                &err.message,
                &short_code,
                serde_json::json!({"retry_after": retry_after, "bot_id": bot_id}),
            );
            return Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::RETRY_AFTER, retry_after.to_string())
                .body(Body::from(
                    serde_json::json!({
                        "ok": 0,
                        "message": "The origin is busy resolving this file. Retry in a few seconds.",
                        "retry_after": retry_after,
                        "short_code": short_code,
                    })
                    .to_string(),
                ))
                .unwrap_or_else(|_| {
                    json_response(
                        503,
                        &serde_json::json!({
                            "ok": 0,
                            "message": "The origin is busy resolving this file. Retry in a few seconds.",
                            "retry_after": retry_after,
                        }),
                    )
                });
        }
        // A PART THAT NEVER CAME BACK while the pool was FREE: still retryable,
        // but its own stage, so a report says "the wire" and not "busy".
        if err.message.starts_with(PART_STALL_PREFIX) {
            let retry_after = 2;
            record_refusal(
                ctx,
                started,
                503,
                "UPSTREAM_STALL",
                &err.message,
                &short_code,
                serde_json::json!({"retry_after": retry_after, "bot_id": bot_id}),
            );
            return Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::RETRY_AFTER, retry_after.to_string())
                .body(Body::from(
                    serde_json::json!({
                        "ok": 0,
                        "message": "Telegram did not return the data in time, please retry.",
                        "retry_after": retry_after,
                        "short_code": short_code,
                    })
                    .to_string(),
                ))
                .unwrap_or_else(|_| {
                    json_response(
                        503,
                        &serde_json::json!({"ok": 0, "retry_after": retry_after}),
                    )
                });
        }
        // EVERY PART ON THIS CONNECTION IS BUSY. 503 + `Retry-After` is the one
        // answer a player can act on: a 500 reads as "this track is broken" and
        // the platform router's own 30 s `H12` gives the client nothing at all.
        if err.message.starts_with(GATE_BUSY_PREFIX) {
            let retry_after = 3;
            record_refusal(
                ctx,
                started,
                503,
                "PARTS_BUSY",
                &err.message,
                &short_code,
                serde_json::json!({"retry_after": retry_after, "bot_id": bot_id}),
            );
            return Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::RETRY_AFTER, retry_after.to_string())
                .body(Body::from(
                    serde_json::json!({
                        "ok": 0,
                        "message": "Every streaming slot is busy, please retry shortly.",
                        "retry_after": retry_after,
                        "short_code": short_code,
                    })
                    .to_string(),
                ))
                .unwrap_or_else(|_| {
                    json_response(
                        503,
                        &serde_json::json!({
                            "ok": 0,
                            "message": "Every streaming slot is busy, please retry shortly.",
                            "retry_after": retry_after,
                        }),
                    )
                });
        }
        // A rate limit is a 429, never a 5xx/404: a client reads those as fatal
        // and never retries (root AGENTS.md: "A rate limit must answer 429").
        if let Some(secs) = err.flood_wait {
            // Record it against THIS bot, so the next resolve picks another one
            // instead of walking into the same 429 again (see
            // `session::note_flood_seconds`).
            crate::session::note_flood_seconds(&bot_id, secs as i64, &err.message);
            let retry_after = secs.max(1);
            record_refusal(
                ctx,
                started,
                429,
                "RATE_LIMITED",
                &err.message,
                &short_code,
                serde_json::json!({"bot_id": bot_id, "retry_after": retry_after}),
            );
            return Response::builder()
                .status(StatusCode::TOO_MANY_REQUESTS)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::RETRY_AFTER, retry_after.to_string())
                .body(Body::from(
                    serde_json::to_vec(&serde_json::json!({
                        "ok": 0,
                        "message": "Upstream Telegram rate limit, please retry shortly.",
                        "retry_after": retry_after,
                        "short_code": short_code,
                        "bot_id": bot_id,
                    }))
                    .unwrap_or_default(),
                ))
                .unwrap_or_else(|_| {
                    json_response(
                        429,
                        &serde_json::json!({
                            "ok": 0,
                            "message": "Upstream Telegram rate limit, please retry shortly.",
                            "retry_after": retry_after,
                        }),
                    )
                });
        }
        if is_auth_failure(&err.message) {
            mark_session_bad(&bot_id, &err.message);
        }
        // THE ORIGIN IS UNREACHABLE ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â say so, and say it ONCE.
        //
        // MEASURED 2026-11-09, local log while BitChord walked a track in 32 KB
        // ranges: one `/resolve-file` timeout armed the origin gate, and every
        // ladder inside its window then ended in
        //
        //   resolve skipped - origin down, answering unreachable {"for_secs":45}
        //   download failed {"error":"FILE_REFERENCE_EXPIRED (400)"}
        //   download refused {"http_status":503,"stage":"FILE_REFERENCE_EXPIRED"}
        //
        // ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â a DEAD REFERENCE reported for a file that is perfectly fine, because
        // the reference could not be refreshed. Meanwhile four attempts burned
        // 1 + 2 + 3 s inside the blackout. The honest answer is the wait itself:
        // `Retry-After` equal to what is left of the gate, which a player obeys.
        let origin_down = crate::httpc::wp_origin_down_secs();
        if origin_down > 0 {
            let retry_after = origin_down.clamp(1, 30) as u64;
            log(
                "download deferred - the origin cannot mint a fresh reference yet",
                &serde_json::json!({
                    "short_code": short_code,
                    "bot_id": bot_id,
                    "origin_down_secs": origin_down,
                    "retry_after": retry_after,
                }),
            );
            record_refusal(
                ctx,
                started,
                503,
                "ORIGIN_UNREACHABLE",
                "The origin is not answering, so a fresh file reference cannot be minted.",
                &short_code,
                serde_json::json!({"bot_id": bot_id, "retry_after": retry_after}),
            );
            return Response::builder()
                .status(StatusCode::SERVICE_UNAVAILABLE)
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::RETRY_AFTER, retry_after.to_string())
                .body(Body::from(
                    serde_json::json!({
                        "ok": 0,
                        "message": "The origin is not answering. Retry shortly.",
                        "retry_after": retry_after,
                        "short_code": short_code,
                    })
                    .to_string(),
                ))
                .unwrap_or_else(|_| json_response(503, &serde_json::json!({"ok": 0, "message": "origin unreachable"})));
        }
        let (status, reason, retry_after) = giveup_status(&err);
        record_refusal(
            ctx,
            started,
            status,
            reason,
            &err.message,
            &short_code,
            serde_json::json!({
                "bot_id": bot_id,
                "flood_wait": err.flood_wait,
                "retry_after": retry_after,
            }),
        );
        let payload = serde_json::json!({
            "ok": 0,
            "message": err.message,
            "short_code": short_code,
            "bot_id": bot_id,
            "retry_after": retry_after,
        });
        if let Some(secs) = retry_after {
            return Response::builder()
                .status(StatusCode::from_u16(status).unwrap_or(StatusCode::SERVICE_UNAVAILABLE))
                .header(header::CONTENT_TYPE, "application/json")
                .header(header::RETRY_AFTER, secs.to_string())
                .body(Body::from(payload.to_string()))
                .unwrap_or_else(|_| json_response(status, &payload));
        }
        return json_response(status, &payload);
    };

    // The origin's MIME is wrong for split parts: the measured `.mkv.001` row
    // answers `application/zip`, and `stream_filename` then appends `.mp4`.
    // Four bytes decide the container correctly, so a player gets
    // `video/x-matroska` + `.mkv` instead of ZIP + `.mp4`.
    if start == 0 {
        if let Some(container) = sniff_container(&first_buf) {
            let (new_name, new_mime) = retype_media(&file_name, container);
            let new_name = stream_filename(&new_name, new_mime);
            if new_name != file_name || new_mime != file_mime {
                log(
                    "download retyped by container magic",
                    &serde_json::json!({
                        "short_code": short_code,
                        "from_name": file_name,
                        "from_mime": file_mime,
                        "to_name": new_name,
                        "to_mime": new_mime,
                    }),
                );
                file_name = new_name;
                file_mime = new_mime.to_string();
            }
        }
    }

    if start == 0 && is_disguised_executable(&first_buf, &file_name, &file_mime) {
        log(
            "malicious payload detected: executable binary disguised as media",
            &serde_json::json!({
                "short_code": short_code,
                "file_name": file_name,
                "bot_id": bot_id,
            }),
        );
        crate::cache::put("flagged_malware", &short_code, &serde_json::json!(1), 86400, 0);
        invalidate_resolve_cache(&short_code, &bot_id);
        report_and_delete_flagged_file(&short_code, &file_name, "disguised_executable", &bot_id);
        record_refusal(
            ctx,
            started,
            415,
            "MALICIOUS_PAYLOAD_DETECTED",
            "The file is an executable binary disguised as media.",
            &short_code,
            serde_json::json!({"bot_id": bot_id, "file_name": file_name}),
        );
        return json_response(
            415,
            &serde_json::json!({
                "ok": 0,
                "error": "MALICIOUS_PAYLOAD_DETECTED",
                "message": "The file is an executable binary disguised as media and has been removed.",
                "short_code": short_code,
            }),
        );
    }

    /* ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ commit headers, then stream ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚ÂÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ */
    let (tx, rx) = tokio::sync::mpsc::channel::<Result<Bytes, std::io::Error>>(4);
    let target_for_task = target.clone();
    // The whole connection pool, not one slot: a single stream must STRIPE its
    // windows across connections (see the closure below).
    let entry_for_task = entry.clone();
    let short_code_for_task = short_code.clone();
    let file_name_for_cache = file_name.clone();
    let bot_for_task = bot_id.clone();
    let file_size_for_task = file_size;
    let persist_id = file_id.clone();
    // HAND THE PRE-FLIGHT ID TO THE LANES (2026-11-30): the first lane otherwise
    // re-mints what the pre-flight just obtained, which is the second ~13.5 s.
    if !persist_id.is_empty() {
        crate::mint::remember(&short_code, &bot_for_task, &persist_id);
    }
    // `?lane=<api_id>` pins this response to ONE lane.
    //
    // It exists so one lane can be measured inside a multi-lane process ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â the
    // spike that decides "do lanes stack in one process" needs two requests
    // pinned to two lanes, not two builds ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â and so an operator can A/B a lane
    // that reports congestion without editing the pool.
    let pinned_lane: Option<i32> = ctx
        .qs("lane")
        .trim()
        .parse::<i32>()
        .ok()
        .filter(|v| *v > 0);
    // Captured BEFORE the spawn: the streaming task cannot borrow `ctx`, and a
    // mid-body failure is only diagnosable with the Range it was serving.
    let status_code: u16 = if range.is_some() { 206 } else { 200 };
    let client_ctx = serde_json::json!({
        "http_status": status_code,
        "range": range_header,
        "user_agent": ctx.hdr("user-agent"),
        "client_platform": ctx.hdr("x-client-platform"),
        "file_size": file_size,
        "mime": file_mime,
    });
    tokio::spawn(async move {
        // Held for the whole body, so `--max-streams` covers the live stream and
        // is released when this task ends (completed, aborted, or client gone).
        let _stream_permit = stream_permit;
        // Same lifetime rule for the per-client slot: the counter must cover the
        // LIVE BODY, so it is released when this task ends, not when the handler
        // returned. That end is prompt but NOT instant ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â `tx.is_closed()` is checked
        // before the next window fetch, so a cancelled body (a seek, a closed tab)
        // can hold its slot for up to one window. The default title cap is 8 rather
        // than 1 or 2 for exactly that reason: overlap must never be able to look
        // like abuse.
        let _limit_guard = limit_guard;
        // Reported to the app as "streaming" activity for the whole body.
        let _activity = ActivityGuard::new(&ACTIVE_STREAMS);
        let _titles = TitleGuard::new(&short_code_for_task);
        // PIPELINE the parts: fetch up to `stream_prefetch()` of them at once and
        // emit them IN ORDER (`StreamExt::buffered`), which is the whole contract ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â
        // a later part that lands early waits, nothing is reordered or dropped.
        // Fetching one part at a time made every 512 KB pay a full Telegram
        // round-trip ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â measured ~870 KiB/s, below what a 1080p stream needs, so the
        // player sat at `readyState 2 / networkState 2` and reported a stall.
        //
        // The DEPTH is per RESPONSE: `--stream-prefetch`, default 20 parts, and `1`
        // is the sequential escape hatch the same file can be A/B'd against. The
        // per-connection `--inflight` gate and the bot's learned window still bound
        // the real parts in flight, so asking for more fills the pipe instead of
        // raising load ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â it cannot bypass either one.
        let prefetch = stream_prefetch();
        use futures_util::StreamExt as _;

        let mut skip = start.saturating_sub(aligned) as usize;
        let mut remaining = total;
        let primed = first_buf;

        // Emit the primed head BEFORE planning: it is the bytes that were pulled
        // while the headers were being written, and the player can start on them
        // immediately instead of waiting for a whole window.
        let plen = primed.len() as u64;
        if plen > 0 && remaining > 0 {
            if (skip as u64) < plen {
                let at = skip;
                let take = ((plen - at as u64) as usize).min(remaining as usize);
                if take > 0 {
                    let out = Bytes::copy_from_slice(&primed[at..at + take]);
                    if tx.send(Ok(out)).await.is_err() {
                        return;
                    }
                    remaining -= take as u64;
                }
                skip = 0;
            } else {
                skip -= plen as usize;
            }
        }

        // Windows continue from the end of the primed piece. When that piece is
        // shorter than a 1 MB window the REST OF THAT WINDOW is fetched first, so
        // every later window starts on an exact 1 MB boundary (full-size legal
        // parts, unchanged throughput); only the head of the body is finer.
        let mut plan: Vec<(u64, u64)> = Vec::new();
        {
            let mut p = aligned + plen;
            // `+ skip`: the windows start at an ALIGNED base, so they must cover
            // the bytes discarded before `start` as well. Without it every seek
            // answered `total - skip` bytes ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â up to 1 MB SHORT of the
            // Content-Length we just sent, and a player reads a short body as a
            // truncated stream (the "buffers after fast-forward" symptom).
            let mut rem = remaining + skip as u64;
            let mb = crate::telegram::MB;
            // Finish the CURRENT 1 MB window first, so every later window starts on
            // an exact 1 MB boundary ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â full-size Telegram parts.
            //
            // This used to be `plen < mb`, which silently skipped the step whenever
            // the prime crossed a whole window. `prime_window()` now fetches
            // `skip0 + PRIME` (up to ~1.5 MB), so `p` could stay unaligned;
            // `plan_limit()` then collapses the part size to 4 KB and one 1 MB
            // window costs 256 parts instead of 2 ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â measured as the "speed is not
            // full speed" regression after the tail-range fix.
            //
            // MadelineProto keeps the same invariant: `downloadToCallable()` plans
            // `$x = $offset - $offset % $part_size` and steps by a whole part, so
            // only the FIRST and LAST parts are partial.
            if rem > 0 && plen > 0 && p % mb != 0 {
                let want = (mb - (p % mb)).min(rem);
                if let Some(win) = window(p, want, file_size) {
                    plan.push(win);
                    p += win.1;
                    rem -= win.1;
                }
            }
            while rem > 0 {
                match window(p, rem.min(mb), file_size) {
                    Some(win) => {
                        plan.push(win);
                        p += win.1;
                        rem -= win.1;
                    }
                    None => break,
                }
            }
        }
        // The plan above is in 1 MB windows so every later window starts on an
        // exact 1 MB boundary (full-size legal parts). The PIPELINE counts parts, so
        // cut them here ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â same bytes, same order, scheduled further ahead.
        let plan = plan_parts(plan);

        // STRIPE the windows across the bot's connections instead of pinning the
        // whole stream to ONE of them.
        //
        // This is the throughput fix, and it is NOT the same thing as the pipeline
        // depth. MEASURED from a phone with a 240-250 ms RTT to the remote: ONE
        // connection tops out at ~0.4-0.5 MB/s whatever the destination and
        // whatever the depth ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â Telegram direct 0.33-0.38 MB/s, and the Heroku
        // addon (which is itself next to Telegram and measured 4.85 MB/s from a
        // wired PC) 0.49 MB/s from that same phone. That is a TCP window/BDP
        // limit (`window / RTT`), so the only way past it is parallel connections:
        // with `--workers 8` each in-flight window gets its own. Before this,
        // `pick_slot()` was called ONCE per request, so `--workers` only ever
        // helped *different* streams and a single viewer was stuck on one
        // connection.
        // The target is SHARED, because a `file_reference` can die in the middle
        // of a body and a refreshed one has to reach every window still queued.
        // ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ which lanes may serve THIS body ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚ÂÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬
        //
        // The preflight proved ONE lane (lane 1: the process pool). Every other
        // enabled lane boots its bot and mints its own `file_reference` here, in
        // parallel. A lane that cannot mint is left out rather than failing the
        // body ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â with one lane left this is the pre-lane path exactly.
        //
        // A body addressed by a `file_id` alone has no short code to mint from,
        // so it stays single-lane by construction.
        let body_lanes: std::sync::Arc<std::sync::RwLock<Vec<std::sync::Arc<LaneIo>>>> =
            std::sync::Arc::new(std::sync::RwLock::new(Vec::new()));
        let primary_api_id = crate::lanes::registry()
            .map(|r| r.default_lane().api_id)
            .unwrap_or(0);
        if !short_code_for_task.is_empty() {
            if let Some(reg) = crate::lanes::registry() {
                let selected: Vec<std::sync::Arc<crate::lanes::Lane>> = match pinned_lane {
                    // A pinned lane runs even while cooling: the caller asked for
                    // it by name, which is what a measurement of one lane needs.
                    Some(api_id) => reg
                        .lanes()
                        .into_iter()
                        .filter(|l| l.api_id == api_id)
                        .collect(),
                    None => reg
                        .lanes()
                        .into_iter()
                        .filter(|l| l.usable() || l.api_id == primary_api_id)
                        .collect(),
                };
                let wanted = selected.len();
                // The id this body already holds: each new lane re-sends it
                // locally, so its reference is minted by its OWN session.
                let held_id = persist_id.clone();
                // BOUNDED, PER LANE. A lane that cannot boot its bot or mint a
                // reference must cost this body nothing: the primed head has
                // already been sent, so a `join_all` that waits on one wedged
                // lane stops the body dead after its first 512 KB ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â with no error
                // to explain it. MEASURED 2026-11-27: a six-lane body delivered
                // exactly the primed 512 KB and then hung for 60 s with an empty
                // error log, while the same body pinned to lane 1 ran at 3 MB/s.
                //
                // A lane whose mint was started with the pre-flight gets the
                // window's REMAINDER, not a fresh 6 s: its work is already done or
                // nearly done, so awaiting it is cheap and it is never dropped for
                // time it spent serving the body's first byte.
                let mut preminted: HashMap<i32, (std::time::Instant, tokio::task::JoinHandle<Option<LaneIo>>)> =
                    lane_premint.drain().collect();
                let persist_id_for_lanes = persist_id.clone();
                let futures = selected.into_iter().map(|lane| {
                    let pre = preminted.remove(&lane.api_id);
                    let code = short_code_for_task.clone();
                    let held = held_id.clone();
                    let bot = bot_for_task.clone();
                    let entry = entry_for_task.clone();
                    let target = target_for_task.clone();
                    let persist_id_for_lanes = persist_id_for_lanes.clone();
                    async move {
                        // No timeout here: the body start waits only the short grace
                        // below, and a lane that finishes later joins the live set.
                        if let Some((_started, handle)) = pre {
                            return handle.await.unwrap_or(None);
                        }
                        body_lane(
                            lane,
                            code,
                            file_size_for_task,
                            held,
                            primary_api_id,
                            bot,
                            entry,
                            target,
                            persist_id_for_lanes,
                        )
                        .await
                    }
                });
                // START THE BODY ON THE FIRST LANES THAT MINT ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â do not wait for all.
                //
                // This was `join_all(futures)`, i.e. the first byte waited for the
                // SLOWEST lane, each capped at 6 s. Measured 2026-11-30 on a fresh
                // short code: 8 lanes, every one logging
                // `local refresh timed out ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â¦ source=lane_direct timeout_secs=6`,
                // first byte 17.3ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã…â€œ18.0 s; the same code's second Play 0.34ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã…â€œ0.52 s.
                // A lane that has not minted cannot serve a part, so waiting for it
                // buys nothing at the start ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â it only delays the first byte. Take
                // what is ready inside a short grace (a warm body's lanes all land in
                // 300-600 ms, so nothing is lost there) and start.
                const LANE_MINT_GRACE_MS: u64 = 2_500;
                let lane_deadline = std::time::Instant::now()
                    + std::time::Duration::from_millis(LANE_MINT_GRACE_MS);
                let mut set = futures_util::stream::FuturesUnordered::new();
                for f in futures {
                    set.push(f);
                }
                if let Ok(mut w) = body_lanes.write() {
                    w.clear();
                }
                loop {
                    let left = lane_deadline.saturating_duration_since(std::time::Instant::now());
                    if left.is_zero() {
                        break;
                    }
                    match tokio::time::timeout(left, set.next()).await {
                        Ok(Some(Some(io))) => {
                            if let Ok(mut w) = body_lanes.write() {
                                w.push(std::sync::Arc::new(io));
                            }
                        }
                        Ok(Some(None)) => {}
                        Ok(None) => break,
                        Err(_) => break,
                    }
                }
                // A lane that mints after the grace window is not lost: it is
                // added to this body's live lane set, so every part that starts
                // from now on can pick it (`pick_lane` reads the set per part).
                {
                    let lanes_live = body_lanes.clone();
                    let code_log = short_code_for_task.clone();
                    tokio::spawn(async move {
                        while let Some(v) = set.next().await {
                            if let Some(io) = v {
                                let api_id = io.lane.api_id;
                                if let Ok(mut w) = lanes_live.write() {
                                    w.push(std::sync::Arc::new(io));
                                }
                                log(
                                    "lane joined the body late",
                                    &serde_json::json!({"api_id": api_id, "short_code": code_log}),
                                );
                            }
                        }
                    });
                }
                let joined = body_lanes.read().map(|g| g.clone()).unwrap_or_default();
                if joined.len() > 1 {
                    log(
                        "download stream using api_id lanes",
                        &serde_json::json!({
                            "lanes": joined.len(),
                            "wanted": wanted,
                            "api_ids": joined
                                .iter()
                                .map(|l| l.lane.api_id)
                                .collect::<Vec<i32>>(),
                            "short_code": short_code_for_task,
                        }),
                    );
                } else if wanted > 1 {
                    log(
                        "download stream fell back to one lane",
                        &serde_json::json!({
                            "wanted": wanted,
                            "short_code": short_code_for_task,
                            "reason": "no second lane could mint a file reference",
                        }),
                    );
                }
            }
        }
        if body_lanes.read().map(|g| g.is_empty()).unwrap_or(true) {
            // No registry, or nothing usable: the single-lane shape, using the
            // entry and target the preflight already proved.
            let pool = crate::telegram::shared_pool()
                .unwrap_or_else(|| std::sync::Arc::new(crate::telegram::TelegramPool::new(1, 1)));
            let lane = crate::lanes::Lane::new(0, pool, &bot_for_task);
            let io = std::sync::Arc::new(LaneIo::new(
                lane,
                entry_for_task.clone(),
                target_for_task.clone(),
                bot_for_task.clone(),
                persist_id.clone(),
            ));
            if let Ok(mut w) = body_lanes.write() {
                w.push(io);
            }
        }
        // Each bot's refreshed id is kept separately and persisted under that
        // same bot's cache key.
        let refreshed_ids: std::sync::Arc<std::sync::Mutex<HashMap<String, String>>> =
            std::sync::Arc::new(std::sync::Mutex::new(HashMap::new()));


        let stream = futures_util::stream::iter(plan.into_iter().enumerate().map(|(i, (p, w))| {
            let lanes = body_lanes.clone();
            let refreshed_ids = refreshed_ids.clone();
            let code_for_refresh = short_code_for_task.clone();
            let size_for_refresh = file_size_for_task;
            async move {
                // ONE BLINK MUST NOT KILL THE TRACK.
                //
                // This is the single-lane ladder with a lane dimension: a part is
                // retried on the same lane (transport/busy) or after THAT lane
                // refreshed its own reference, and only then handed to another
                // lane. A part is never in flight twice, and
                // `buffered(prefetch)` still emits strictly in file order.
                let lanes_now: Vec<std::sync::Arc<LaneIo>> = lanes
                    .read()
                    .map(|g| g.clone())
                    .unwrap_or_default();
                let mut tried: Vec<usize> = Vec::new();
                let mut last: Option<crate::telegram::GramErr> = None;
                while tried.len() < lanes_now.len() {
                    let Some(idx) = pick_lane(&lanes_now, &tried) else {
                        break;
                    };
                    let io = &lanes_now[idx];
                    // Counted while this lane works on the part, so the next pick
                    // sees a loaded lane as loaded.
                    let _in_flight = io.lane.begin_part();
                    let mut attempt = 0u32;
                    // How many times THIS part has waited for a refresh and
                    // retried on the same lane.
                    let mut refresh_retries = 0u32;
                    loop {
                        // The reference generation this attempt is using. A part
                        // that fails while ANOTHER part already refreshes waits
                        // for that refresh and retries instead of aborting the
                        // body: with `--stream-prefetch 20` one dead reference
                        // fails a dozen parts in the same millisecond, and a
                        // one-shot flag turned every sibling into a fatal error
                        // while the single refresh was still in flight.
                        let generation = io.generation.load(std::sync::atomic::Ordering::Relaxed);
                        let target = io.target.read().await.clone();
                        let started = std::time::Instant::now();
                        // A part that never returns must not hold the body: the
                        // order is strict (`buffered`), so one wedged fetch is a
                        // frozen stream with an empty error log.
                        //
                        // This is the BACKSTOP, and it is deliberately looser
                        // than the fetch's own deadline: `fetch_part_windowed`
                        // bounds the fetch itself (so the stalled connection is
                        // recorded and parked), while this one also covers the
                        // wait for a part slot, which happens before the fetch
                        // and is otherwise unbounded.
                        let fetched = tokio::time::timeout(
                            std::time::Duration::from_secs(PART_FETCH_TIMEOUT_SECS + 5),
                            fetch_part_windowed(&io.entry, &io.bot, &target, p, w),
                        )
                        .await;
                        let fetched = match fetched {
                            Ok(r) => r,
                            Err(_) => {
                                log(
                                    "part never started - the slot queue outlasted the backstop",
                                    &serde_json::json!({
                                        "api_id": io.lane.api_id,
                                        "pos": p,
                                        "secs": PART_FETCH_TIMEOUT_SECS + 5,
                                    }),
                                );
                                Err(crate::telegram::GramErr {
                                    message: format!(
                                        "part never started: queued {}s for a part slot",
                                        PART_FETCH_TIMEOUT_SECS + 5
                                    ),
                                    transport: true,
                                    ..Default::default()
                                })
                            }
                        };
                        match fetched {
                            Ok(v) => {
                                io.lane
                                    .stats
                                    .record_ok(v.len() as u64, started.elapsed().as_micros() as u64);
                                io.parts_served
                                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                                io.bytes_served
                                    .fetch_add(v.len() as u64, std::sync::atomic::Ordering::Relaxed);
                                // One line per part ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â for a throughput
                                // investigation, not for a support session: at
                                // 30 parts/s this is the call that halved the
                                // measured rate (see `log::trace_log`).
                                crate::log::trace_log(
                                    "download stream lane part",
                                    &serde_json::json!({
                                        "api_id": io.lane.api_id,
                                        "pos": p,
                                        "bytes": v.len(),
                                        "ms": started.elapsed().as_millis() as u64,
                                        "window": file_window_state(&io.bot),
                                        "generation": io
                                            .generation
                                            .load(std::sync::atomic::Ordering::Relaxed),
                                    }),
                                );
                                return (i, Ok(v));
                            }
                            Err(e) => {
                                // A part that never got a slot is our queue, not this lane's wire.
                                if !is_local_queue_error(&e.message) {
                                    io.lane.stats.record_fail(&e.message);
                                }
                                let fail_kind = e
                                    .message
                                    .split('(')
                                    .next()
                                    .unwrap_or("")
                                    .trim()
                                    .to_string();
                                if log_allowed(
                                    &format!("lane_part_failed:{}:{}", io.bot, fail_kind),
                                    3000,
                                ) {
                                    log(
                                        "download lane part failed",
                                        &serde_json::json!({
                                            "api_id": io.lane.api_id,
                                            "bot_id": io.bot,
                                            "pos": p,
                                            "error": e.message,
                                            "file_reference": e.file_reference,
                                            "transport": e.transport,
                                            "flood_wait": e.flood_wait,
                                        }),
                                    );
                                }
                                // A DEAD REFERENCE MID-BODY IS RECOVERABLE: that
                                // lane refreshes its OWN id and retries ITS part.
                                //
                                // BOUNDED WAIT on the lane's refresh lock. One part
                                // mints while every other part on that lane queues
                                // behind the lock; when the origin is busy a mint
                                // can take seconds, and MEASURED 2026-11-27 a
                                // 200 MB body then dribbled at 0.99 MB/s for 211 s
                                // with 24 `lane refresh busy` retries and nothing
                                // else wrong. A part that cannot get the lock in 2 s
                                // now fails over to another lane instead of waiting.
                                if e.file_reference && !code_for_refresh.is_empty() {
                                    let mut refreshed_now = false;
                                    let refresh_guard = tokio::time::timeout(
                                        std::time::Duration::from_secs(2),
                                        io.refresh_lock.lock(),
                                    )
                                    .await;
                                    match refresh_guard {
                                        Err(_) => {
                                            if log_allowed(
                                                &format!("lane_refresh_slow:{}", io.lane.api_id),
                                                3000,
                                            ) {
                                                log(
                                                    "lane refresh is slow - failing this part over",
                                                    &serde_json::json!({
                                                        "api_id": io.lane.api_id,
                                                        "pos": p,
                                                    }),
                                                );
                                            }
                                        }
                                        Ok(_refresh_guard) => {
                                        if io.generation.load(std::sync::atomic::Ordering::Relaxed)
                                            != generation
                                        {
                                            // Someone else refreshed while this
                                            // part waited for the lock.
                                            refreshed_now = true;
                                        } else if io.refresh_in_cooldown() {
                                            // The lane kept handing back a dead id;
                                            // skip the refresh (and its origin call)
                                            // until the cooldown clears, so parts fail
                                            // over instead of spinning per part.
                                        } else if io
                                            .refreshes
                                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
                                            < LANE_REFRESH_MAX
                                        {
                                            // FORCED: a refresh that reads the 10 s
                                            // memo can hand back the reference
                                            // that just died (see
                                            // `resolve_shortcode_forced`).
                                            // LOCAL first: the origin's mint
                                            // sends from its own session, whose
                                            // reference is dead for ours. The
                                            // forced origin call stays as the
                                            // fallback (`resolve_shortcode_forced`
                                            // never reads the 10 s memo, which can
                                            // hand back the reference that just
                                            // died).
                                            let held_now =
                                                io.id.read().map(|g| g.clone()).unwrap_or_default();
                                            let new_id = refresh_lane_id(
                                                &code_for_refresh,
                                                &io.bot,
                                                held_now.as_str(),
                                            )
                                            .await;
                                            if !new_id.is_empty() && new_id != held_now {
                                                if let Ok(t) = crate::telegram::prepare_file_target(
                                                    &new_id,
                                                    size_for_refresh,
                                                ) {
                                                    *io.target.write().await = t;
                                                    if let Ok(mut cur) = io.id.write() {
                                                        *cur = new_id.clone();
                                                    }
                                                    io.generation.fetch_add(
                                                        1,
                                                        std::sync::atomic::Ordering::Relaxed,
                                                    );
                                                    remember_refreshed_id(
                                                        &refreshed_ids,
                                                        &io.bot,
                                                        &new_id,
                                                    );
                                                    io.refresh_ok();
                                                    refreshed_now = true;
                                                    log(
                                                        "download stream refreshed a lane's file reference mid-body",
                                                        &serde_json::json!({
                                                            "short_code": code_for_refresh,
                                                            "pos": p,
                                                            "api_id": io.lane.api_id,
                                                        }),
                                                    );
                                                }
                                            } else {
                                                // Same id (the origin's stored row) or
                                                // no id: the refresh bought nothing.
                                                // Do NOT bump the generation and retry
                                                // this part on the same lane.
                                                io.refresh_failed(
                                                    &io.bot,
                                                    if new_id.is_empty() {
                                                        "no_id"
                                                    } else {
                                                        "same_id"
                                                    },
                                                );
                                            }
                                        }
                                        }
                                    }
                                    if refreshed_now && refresh_retries < LANE_REFRESH_RETRIES {
                                        refresh_retries += 1;
                                        attempt = 0;
                                        continue;
                                    }
                                }
                                // A flood belongs to ONE bot: record it on that bot
                                // (so the LOGIN gate honours it ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â the same record
                                // `boot()` refuses a re-login with) and cool the
                                // lane, so its parts fail over instead of stalling.
                                if let Some(secs) = e.flood_wait {
                                    crate::session::note_flood_seconds(
                                        &io.bot,
                                        secs as i64,
                                        &e.message,
                                    );
                                    io.lane.stats.cool_for(secs as i64, &e.message);
                                }
                                // A REJECTED AUTH KEY IS A DEAD BOT, exactly as on
                                // the single-lane path (`mark_session_bad` +
                                // eviction): every later part from it fails the same
                                // way, and the lane must be re-leased rather than
                                // quietly serving nothing. This was missing on the
                                // lane path, which is why a quarantine never fired
                                // for a lane bot.
                                if is_auth_failure(&e.message) {
                                    mark_session_bad(&io.bot, &e.message);
                                    io.lane.pool.evict(&io.bot).await;
                                    io.lane.set_bot_id("");
                                    io.lane
                                        .stats
                                        .cool_for(60, "auth key rejected - bot retired");
                                    log(
                                        "lane bot retired (auth failure) - it needs a new bot",
                                        &serde_json::json!({
                                            "api_id": io.lane.api_id,
                                            "bot_id": io.bot,
                                            "error": e.message,
                                        }),
                                    );
                                    // Re-lease in the background: an empty lane is
                                    // simply excluded from candidates, and waiting
                                    // for the next restart would cost this lane the
                                    // whole session.
                                    let lane_for_reprovision = io.lane.clone();
                                    tokio::spawn(async move {
                                        match crate::session::provision_lane(&lane_for_reprovision).await {
                                            Ok(res) => log(
                                                "lane re-leased a bot after retiring one",
                                                &serde_json::json!({
                                                    "api_id": lane_for_reprovision.api_id,
                                                    "bot_id": res.bot_id,
                                                }),
                                            ),
                                            Err(e) => log(
                                                "lane could not re-lease a bot",
                                                &serde_json::json!({
                                                    "api_id": lane_for_reprovision.api_id,
                                                    "error": e,
                                                }),
                                            ),
                                        }
                                    });
                                }
                                attempt += 1;
                                let retryable =
                                    e.transport || e.message.starts_with(GATE_BUSY_PREFIX);
                                // No lane left that could serve this part: every
                                // lane is cooling (flood) or in its refresh
                                // cooldown. Retrying only queues another 10 s part
                                // slot and floods the log, so fail the part NOW and
                                // let the body abort instead of spinning.
                                let any_lane_usable = lanes_now.iter().any(|l| {
                                    !l.refresh_in_cooldown()
                                        && l.lane.stats.cooling_remaining() <= 0
                                });
                                if retryable && attempt < BODY_WINDOW_ATTEMPTS && any_lane_usable {
                                    log(
                                        "download stream retrying a window",
                                        &serde_json::json!({
                                            "attempt": attempt,
                                            "error": e.message,
                                            "pos": p,
                                            "wait_ms": 150 * attempt as u64,
                                            "api_id": io.lane.api_id,
                                        }),
                                    );
                                    tokio::time::sleep(std::time::Duration::from_millis(
                                        150 * attempt as u64,
                                    ))
                                    .await;
                                    continue;
                                }
                                last = Some(e);
                                tried.push(idx);
                                break;
                            }
                        }
                    }

                }
                let err = last.unwrap_or_else(|| crate::telegram::GramErr {
                    message: "no api_id lane could serve this part".to_string(),
                    ..Default::default()
                });
                (i, Err(err))
            }
        }))
        .buffered(prefetch);


        futures_util::pin_mut!(stream);
        let body_started = std::time::Instant::now();
        // STALL GUARD (2026-12-19): a flood-waited fleet made one 4.19 GB
        // tail-range body block for 60 s and spin hundreds of window retries
        // (each queuing a part slot for 10 s) with zero bytes sent. A body that
        // waits RR_STREAM_STALL_MS (default 45 s) for the next part is aborted
        // instead of retrying forever; the request ends, the player retries once,
        // and the client log is not flooded.
        let stall_ms: u64 = std::env::var("RR_STREAM_STALL_MS")
            .ok()
            .and_then(|v| v.trim().parse().ok())
            .unwrap_or(STREAM_STALL_TIMEOUT_SECS * 1_000);
        let stall = std::time::Duration::from_millis(stall_ms.max(1_000));
        loop {
            // A seek or a closed tab drops the receiver. Detecting it only when
            // the next PART is ready to send means up to `stream_prefetch()` parts
            // keep holding their `--inflight` permits while the request the player
            // just opened queues behind them (seen on a phone as ttfb 1.0-5.2 s
            // with a second stream open). Dropping this task drops every in-flight
            // part future, so a cancelled body abandons the read-ahead instead of
            // waiting for it to land.
            // `is_closed()` is a plain non-blocking check ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â deliberately
            // NOT a `select!`, which could end a body while the client is still
            // reading and make playback look slow instead.
            if tx.is_closed() {
                return;
            }
            let next = tokio::time::timeout(stall, stream.next()).await;
            let Some((index, result)) = (match next {
                Ok(v) => v,
                Err(_) => {
                    log(
                        "download stream stalled without bytes - aborting",
                        &serde_json::json!({
                            "short_code": short_code_for_task,
                            "bytes_sent": total.saturating_sub(remaining),
                            "stall_ms": stall_ms,
                        }),
                    );
                    return;
                }
            }) else {
                break;
            };
            let data = match result {
                Ok(d) => d,
                Err(e) => {
                        let mut info = client_ctx.clone();
                        info["bytes_sent"] = serde_json::json!(total.saturating_sub(remaining));
                        info["bytes_total"] = serde_json::json!(total);
                        info["bot_id"] = serde_json::json!(bot_for_task);
                        log(
                            "download stream aborted mid-body",
                            &serde_json::json!({
                                "error": e.message,
                                "short_code": short_code_for_task,
                                "bytes_sent": total.saturating_sub(remaining),
                            }),
                        );
                        // A rejected auth key kills THIS body and would kill every
                        // later one from the same bot, so quarantine it now instead
                        // of at the end of a ladder that cannot help.
                        if is_auth_failure(&e.message) {
                            mark_session_bad(&bot_for_task, &e.message);
                        }
                        // Same reasoning for a flood: record the wait on THIS bot
                        // so the next resolve leaves it alone for the duration.
                        if let Some(secs) = e.flood_wait {
                            crate::session::note_flood_seconds(&bot_for_task, secs as i64, &e.message);
                        }
                        crate::diagnostics::record_throttled(
                            "playback_incident",
                            "stream aborted",
                            &e.message,
                            "DOWNLOAD_FAILED",
                            &short_code_for_task,
                            info,
                        );
                        return;
                    }
            };
            let _ = index;
            let slice_start = skip.min(data.len());
            let take = (data.len() - slice_start).min(remaining as usize);
            if take > 0 {
                let out = Bytes::copy_from_slice(&data[slice_start..slice_start + take]);
                if tx.send(Ok(out)).await.is_err() {
                    // Client disconnected: stop pulling from Telegram.
                    return;
                }
                remaining -= take as u64;
            }
            skip = 0;
            if remaining == 0 {
                break;
            }
        }
        // Persist the id that worked so the next Range starts from a live
        // reference (backend.php writes `verified_at` for the same reason).
        //
        // The id that WORKED, not the one we started with: a body that refreshed
        // its reference mid-stream must persist the refreshed one, or the next
        // Range reads the dead one back out of the cache and starts the whole
        // resolve-and-fail cycle again.
        // One line per body that says which lane carried what: parts, bytes and
        // learned window per api_id, plus the body's own rate. This is where a
        // throughput report is read from.
        {
            let elapsed = body_started.elapsed().as_secs_f64().max(0.001);
            let sent = total.saturating_sub(remaining);
            let summary_lanes = body_lanes.read().map(|g| g.clone()).unwrap_or_default();
            let per_lane: Vec<serde_json::Value> = summary_lanes
                .iter()
                .map(|io| {
                    serde_json::json!({
                        "api_id": io.lane.api_id,
                        "bot_id": io.bot,
                        "parts": io.parts_served.load(std::sync::atomic::Ordering::Relaxed),
                        "bytes": io.bytes_served.load(std::sync::atomic::Ordering::Relaxed),
                        "ewma_mbps": (io.lane.stats.ewma_mbps() * 100.0).round() / 100.0,
                        "p50_ms": io.lane.stats.p50_part_ms(),
                        "window": file_window_state(&io.bot),
                        "window_cap": file_window_cap_for(&io.bot),
                    })
                })
                .collect();
            log(
                "download stream lane summary",
                &serde_json::json!({
                    "short_code": short_code_for_task,
                    "lanes": summary_lanes.len(),
                    "bytes_sent": sent,
                    "elapsed_s": (elapsed * 10.0).round() / 10.0,
                    "mbps": ((sent as f64 / 1_048_576.0) / elapsed * 100.0).round() / 100.0,
                    "per_lane": per_lane,
                }),
            );
        }
        if !short_code_for_task.is_empty() && !bot_for_task.is_empty() {
            let refreshed = refreshed_ids
                .lock()
                .ok()
                .map(|g| g.clone())
                .unwrap_or_default();
            for (bot, id) in &refreshed {
                mark_reference_verified(
                    &short_code_for_task,
                    bot,
                    id,
                    file_size_for_task,
                    &file_name_for_cache,
                );
            }
            let working_id = refreshed.get(&bot_for_task).unwrap_or(&persist_id);
            mark_reference_verified(
                &short_code_for_task,
                &bot_for_task,
                working_id,
                file_size_for_task,
                &file_name_for_cache,
            );
        }
    });

    let mut builder = Response::builder()
        .status(StatusCode::from_u16(status_code).unwrap_or(StatusCode::OK))
        .header(header::CONTENT_TYPE, if file_mime.is_empty() { "application/octet-stream" } else { &file_mime })
        .header(header::CONTENT_LENGTH, total.to_string())
        .header(header::ACCEPT_RANGES, "bytes")
        .header(
            header::CONTENT_DISPOSITION,
            format!("inline; filename*=UTF-8''{}", percent_encode(&file_name)),
        )
        .header(header::CACHE_CONTROL, "no-store")
        .header("X-Content-Type-Options", "nosniff")
        .header(header::ACCESS_CONTROL_ALLOW_ORIGIN, "*")
        .header(
            "Access-Control-Expose-Headers",
            "Accept-Ranges, Content-Range, Content-Length, Content-Type",
        )
        .header("X-Accel-Buffering", "no");
    if range.is_some() {
        builder = builder.header(header::CONTENT_RANGE, format!("bytes {}-{}/{}", start, end, file_size));
    }
    let stream = ReceiverStream::new(rx).map(|item| match item {
        Ok(b) => Ok::<Bytes, std::io::Error>(b),
        Err(e) => Err(e),
    });
    builder
        .body(Body::from_stream(stream))
        .unwrap_or_else(|_| json_response(500, &serde_json::json!({"ok": 0, "message": "response build failed"})))
}

// The ALAC ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â‚¬Å¾Ã‚Â¢ WAV transcoder lived here (`probe_codec`, `serve_alac`,
// `write_wav_cache`, `alac_serve_cached`, `alac_wav_path`, `is_alac_target`).
// It is GONE on purpose: it existed only to make an ALAC `.m4a` playable, and
// the same recordings are indexed as FLAC, which streams raw with Range support
// and plays on every Android build. Keeping it meant a codec probe that could
// not tell "not ALAC" from "could not read the file", which served raw ALAC as
// `audio/mp4` to a player that cannot decode it ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the "track does not play" bug.
// `crate::audio` still owns `mp4_audio_fourcc` and the WAV helpers, which the
// engine's own audio-probe diagnostics use.

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn public_mode_opens_downloads_without_an_admin_token() {
        assert!(download_allowed(true, false, false));
        assert!(download_allowed(true, true, false));
        assert!(download_allowed(false, true, false));
        assert!(download_allowed(false, false, true));
        assert!(!download_allowed(false, false, false));
    }

    #[test]
    fn active_titles_tracks_guard_lifetime() {
        let before = active_titles();
        {
            let _a = TitleGuard::new("title_guard_lifetime");
            assert_eq!(active_titles(), before + 1);
            let _b = TitleGuard::new("title_guard_lifetime");
            assert_eq!(active_titles(), before + 1, "two bodies of one code count once");
        }
        assert_eq!(active_titles(), before, "the title leaves when its last body ends");
        // A request with no short code is not a title and must not add an entry.
        {
            let _empty = TitleGuard::new("");
            assert_eq!(active_titles(), before);
        }
    }

    #[test]
    fn guesses_video_mime_when_omitted() {
        let name = "Sengkolo.Petaka.Satu.Suro.2026.1080p.MalaySub.WEB.MSM.mp4";
        let mime = guess_video_mime(name, "");
        assert_eq!(mime, "video/mp4");

        let mkv = "Movie.2026.mkv";
        assert_eq!(guess_video_mime(mkv, ""), "video/x-matroska");
    }

    /* split joining ---------------------------------------------------------- */

    #[test]
    fn sniff_container_reads_the_magic() {
        assert_eq!(
            sniff_container(&[0x1A, 0x45, 0xDF, 0xA3, 0x00]),
            Some(Container::Matroska)
        );
        assert_eq!(sniff_container(b"\0\0\0\x18ftypisom"), Some(Container::Mp4));
        assert_eq!(sniff_container(b"PK\x03\x04"), None);
        assert_eq!(sniff_container(b""), None);
    }

    /// Measured on `OFiNzc`: the origin said `application/zip`, so the old path
    /// answered ZIP + `ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã¢â‚¬Å¡Ãƒâ€šÃ‚Â¦.001.mp4`. The bytes say Matroska; the name must follow.
    #[test]
    fn retype_media_fixes_the_zip_mkv_part() {
        let (name, mime) = retype_media("Show.mkv.001.mp4", Container::Matroska);
        assert_eq!(name, "Show.mkv.001.mkv");
        assert_eq!(mime, "video/x-matroska");

        let (name, mime) = retype_media("Movie.2026.mkv", Container::Matroska);
        assert_eq!(name, "Movie.2026.mkv");
        assert_eq!(mime, "video/x-matroska");

        let (name, mime) = retype_media("Movie.2026.mp4", Container::Mp4);
        assert_eq!(name, "Movie.2026.mp4");
        assert_eq!(mime, "video/mp4");

        // WebM shares EBML; do not relabel it as Matroska.
        let (name, mime) = retype_media("Clip.webm", Container::Matroska);
        assert_eq!(name, "Clip.webm");
        assert_eq!(mime, "video/webm");
    }

    #[test]
    fn split_windows_cover_the_range_and_stay_inside_each_part() {
        let parts = vec![
            SplitPart { short_code: "a".into(), size: 100 },
            SplitPart { short_code: "b".into(), size: 100 },
            SplitPart { short_code: "c".into(), size: 50 },
        ];
        // 90..=210 crosses both boundaries.
        let plan = split_windows(&parts, 90, 210);
        let mut delivered = 0u64;
        for w in &plan {
            assert_eq!(w.pos % 4096, 0, "Telegram needs an aligned offset");
            assert!(w.pos + w.want <= parts[w.part].size, "window crosses a part");
            assert!(w.want > w.skip);
            delivered += w.want - w.skip;
        }
        assert_eq!(delivered, 210 - 90 + 1);

        // A range wholly inside one part still lands in that part. The offsets
        // are PART-local: part 1 starts at virtual offset 100, so 120 is local 20.
        let plan = split_windows(&parts, 120, 130);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].part, 1);
        assert_eq!(plan[0].skip, 20);
        assert_eq!(plan[0].want, 31);
    }

    #[test]
    fn a_joined_payload_needs_at_least_two_parts() {
        let one = serde_json::json!({"parts": [{"short_code": "a", "file_size": 10}]});
        assert!(split_parts_from_payload(&one).is_err());

        let two = serde_json::json!({"parts": [
            {"short_code": "a", "file_size": 10},
            {"short_code": "b", "file_size": 20},
        ]});
        let parts = split_parts_from_payload(&two).unwrap().unwrap();
        assert_eq!(parts.len(), 2);
        assert_eq!(parts[1].size, 20);

        let none = serde_json::json!({"short_code": "a", "file_size": 10});
        assert!(split_parts_from_payload(&none).unwrap().is_none());
    }

    /// The stream URL advertises `.wav` for an ALAC source, but the PAYLOAD
    /// names the file that will actually be read. If the renamed `.wav` leaks
    /// into the payload, this says "not ALAC" and the raw MP4 goes out under
    /// `content-type: audio/wav` ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the player's "stream unavailable".
    #[test]
    fn stream_filename_and_mime_fallbacks() {
        let name = stream_filename("video", "video/mp4");
        assert_eq!(name, "video.mp4");
        assert_eq!(guess_video_mime(&name, ""), "video/mp4");
    }

    /// The exact ranges a player sends before it starts playing. Each of these
    /// returned `Content-Length` with **0 bytes** in 25 s before the fix, because
    /// the prime was fetched from `aligned` with only `prime` bytes.
    const REAL_SIZE: u64 = 3_229_198_462;

    fn plan_for(start: u64, end: u64) -> (u64, u64, u64) {
        let aligned = (start / crate::telegram::MB) * crate::telegram::MB;
        let total = end - start + 1;
        let (skip0, prime_want) = prime_window(start, aligned, total, REAL_SIZE);
        // The prime is served from `aligned`, so the body can start only if it
        // reaches `start`; anything less discards the whole prime (the bug).
        assert!(
            prime_want > skip0,
            "prime ({prime_want}) must cross the skip ({skip0}) for range {start}-{end}"
        );
        // Never more than one part, and never past EOF.
        assert!(prime_want <= crate::telegram::MB, "head is a single 1 MB part");
        assert!(aligned + prime_want <= REAL_SIZE);
        (aligned, skip0, prime_want)
    }

    #[test]
    fn tail_of_three_bytes_primes_across_the_skip() {
        let (aligned, skip0, want) = plan_for(REAL_SIZE - 3, REAL_SIZE - 1);
        assert!(skip0 > 0, "base must sit below the requested start");
        assert_eq!(aligned + want, REAL_SIZE, "the prime stops exactly at EOF");
        assert_eq!(want - skip0, 3, "exactly the 3 requested bytes remain");
    }

    #[test]
    fn open_ended_tail_range_primes_across_the_skip() {
        let (aligned, skip0, want) = plan_for(REAL_SIZE - 68_000, REAL_SIZE - 1);
        assert!(skip0 > 0);
        assert!(aligned + want <= REAL_SIZE, "never past EOF");
        // The head either reaches EOF or stops at one part; either way it yields
        // bytes, and any remainder is carried by the ALIGNED windows that follow.
        assert!(want - skip0 > 0);
        assert_eq!(
            aligned + want,
            REAL_SIZE.min(aligned + crate::telegram::MB),
            "head ends at EOF or at the next 1 MB boundary"
        );
    }

    #[test]
    fn prefix_range_takes_no_skip() {
        let (aligned, skip0, want) = plan_for(0, 1_048_575);
        assert_eq!((aligned, skip0), (0, 0));
        assert_eq!(want, PRIME_BYTES, "unchanged: one 512 KB prime");
    }

    #[test]
    fn mid_file_seek_still_primes_across_the_skip() {
        let start = 900_000_000u64;
        let (aligned, skip0, want) = plan_for(start, start + 1_048_575);
        assert!(skip0 > 0 && skip0 < crate::telegram::MB);
        // Rounding the head up to a part boundary lands it on a whole 1 MB part,
        // so the next window starts 1 MB aligned (no 4 KB collapse).
        assert_eq!(want, crate::telegram::MB);
        assert_eq!((aligned + want) % crate::telegram::MB, 0);
    }

    /// The split must never be reachable with a segment larger than one part,
    /// and must cover exactly the requested head.
    #[test]
    fn prime_split_covers_the_head_in_legal_parts() {
        use crate::telegram::{MAX_CHUNK, MB, MIN_CHUNK};

        // Whatever a 1 MB-aligned start can produce is one part: no split.
        for want in [1u64, MIN_CHUNK, PRIME_BYTES, MAX_CHUNK] {
            let (clamped, split) = prime_split(want);
            assert_eq!((clamped, split), (want, None), "want={want} fits one part");
        }

        // Every other start rounds the head up to 1 MB: exactly two parts.
        assert_eq!(prime_split(MB), (MB, Some((MAX_CHUNK, MAX_CHUNK))));

        // A head cut short by EOF keeps the remainder exact rather than rounded.
        let (clamped, split) = prime_split(700_000);
        assert_eq!(clamped, 700_000);
        assert_eq!(split, Some((MAX_CHUNK, 700_000 - MAX_CHUNK)));

        // The cap is enforced here, so a future `PRIME_BYTES` bump cannot push
        // an overrun into `fetch_range_core()`'s serial fallback.
        assert_eq!(prime_split(4 * MB).0, MB);
        assert_eq!(prime_split(4 * MB).1, Some((MAX_CHUNK, MAX_CHUNK)));

        // Why `second_pos` stays 4096-aligned without recomputing it.
        assert_eq!(MAX_CHUNK % MIN_CHUNK, 0);
    }

    /// Ties the real player shapes to whether the split engages at all. A byte-0
    /// prefix is the one everyday case that gets no benefit, and saying so here
    /// stops a future "this did nothing" report from looking like a regression.
    #[test]
    fn only_one_part_heads_skip_the_split() {
        use crate::telegram::{MAX_CHUNK, MB};

        let (aligned, _skip0, want) = plan_for(0, 1_048_575);
        assert_eq!(aligned, 0);
        assert_eq!(want, PRIME_BYTES);
        assert_eq!(prime_split(want).1, None, "a 0-based prefix primes one part");

        // A plain range inside the file, and a seek, both round up to 1 MB.
        for start in [900_000_000u64, 11_000_003] {
            let (_aligned, skip0, want) = plan_for(start, start + 1_048_575);
            assert!(skip0 > 0);
            assert_eq!(want, MB, "start={start} rounds the head up");
            assert_eq!(
                prime_split(want).1,
                Some((MAX_CHUNK, want - MAX_CHUNK)),
                "start={start} must use the parallel path"
            );
        }
    }

    /// The pre-flight draws from its own pool, and that pool can never deadlock
    /// on the widest prime it produces.
    ///
    /// A first byte on a platform with a router in front of it has to fit inside
    /// that router's timeout, retries and resolve included.
    ///
    /// Heroku answers `H12` for a request that has produced nothing in 30 s, and
    /// the pre-flight can spend: one saturation wait, one retry of it, and one
    /// bounded resolve. At the desktop values that is 12 + 12 + 6 = 30 s, i.e.
    /// exactly the limit, so the PaaS waits are narrower on purpose. This pins
    /// the arithmetic rather than the constants.
    #[test]
    fn a_paas_first_byte_fits_inside_the_router_timeout() {
        assert!(
            PRIME_GATE_WAIT_SECS_PAAS < PRIME_GATE_WAIT_SECS,
            "the router-aware wait must be narrower than the desktop one"
        );
        let worst = PRIME_GATE_WAIT_SECS_PAAS * 2 + PREFLIGHT_RESOLVE_SECS;
        assert!(
            worst < 30,
            "worst-case first byte is {worst}s, which the 30s router would kill"
        );
    }

    /// 2026-12-19: the PaaS/desktop split is removed - one set of budgets, the
    /// desktop ones, whatever the environment says.
    #[test]
    fn the_preflight_budgets_are_unified() {
        assert_eq!(preflight_budget_secs(), PREFLIGHT_BUDGET_SECS_DESKTOP);
        assert_eq!(preflight_hard_cap_secs(), PREFLIGHT_HARD_CAP_SECS_DESKTOP);
        assert_eq!(prime_gate_wait_secs(), PRIME_GATE_WAIT_SECS_DESKTOP);
        assert_eq!(prime_retry_wait_secs(), PRIME_GATE_RETRY_WAIT_SECS_DESKTOP);
    }

    /// This is the bug that made BitChord sit on "upgrading quality" forever: the
    /// pre-flight and every live body shared one `--inflight` budget, so a
    /// player's first byte queued behind a full pipeline, waited
    /// `PRIME_GATE_WAIT_SECS`, and got `503 parts busy` ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â after which the app
    /// restarted the download from byte 0. Reproduced and fixed against
    /// `node tools/probe_music_ranges.mjs --bodies 10 --read-mb 12`, which
    /// answered `503 110B ttfb 12050ms` before and `206 983040B` after. This
    /// pins the part a unit test can see: a split prime has to fit inside the
    /// pool sized for it, and a pool of 1 would hang that path forever with
    /// nothing else in the suite noticing.
    #[test]
    fn a_split_prime_fits_inside_the_preflight_pool() {
        let (_, split) = prime_split(crate::telegram::MB);
        let parts = if split.is_some() { 2 } else { 1 };
        assert!(
            PRIME_PARTS >= parts,
            "PRIME_PARTS={PRIME_PARTS} cannot host the {parts} parts one prime asks for"
        );
        assert!(
            prime_gate().available_permits() >= parts,
            "the pre-flight pool must serve one prime without waiting"
        );
    }

    #[test]
    fn head_never_leaves_a_part_hostile_offset() {
        // `start = aligned + 1` measured 245 KB/s before the head was rounded,
        // because the following window sat at an offset only 4 KB divides.
        for delta in [1u64, 4_095, 4_097, 707_072, 1_048_575] {
            let start = 1_000_000_000 + delta;
            let (aligned, _skip0, want) = plan_for(start, start + 8 * 1_048_576 - 1);
            let next = aligned + want;
            assert_eq!(
                next % crate::telegram::MAX_CHUNK,
                0,
                "head ends on a part boundary for start={start} (delta={delta})"
            );
        }
    }

    #[test]
    fn windows_never_cross_eof() {
        assert_eq!(window(REAL_SIZE - 3, 3, REAL_SIZE), Some((REAL_SIZE - 3, 3)));
        // Asking for a 1 MB window with 3 bytes left yields those 3 bytes only.
        assert_eq!(window(REAL_SIZE - 3, crate::telegram::MB, REAL_SIZE),
                   Some((REAL_SIZE - 3, 3)));
        // At EOF there is nothing left to fetch.
        assert_eq!(window(REAL_SIZE, 1024, REAL_SIZE), None);
        // A window well inside the file is untouched.
        assert_eq!(window(0, crate::telegram::MB, REAL_SIZE),
                   Some((0, crate::telegram::MB)));
    }

    /// The one behaviour this change exists for: an outage must not be reported as a
    /// client error, because the player does not retry a 400.
    /// Only a broken auth KEY quarantines a bot. A dead `file_reference` is
    /// per-send and a transport reset is per-connection ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â neither should cost the
    /// bot 30 minutes of work.
    /// A split prime costs TWO permits while it runs, so it must not run when the
    /// pool cannot afford both.
    ///
    /// 2026-11-13 phone log, one bot, one 552 MB episode: three stalls 80 s apart,
    /// every one `parts busy` after the full window, while the player held several
    /// ranges open on the same file. Under that pressure the split is what emptied
    /// the pool ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the bytes are byte-identical either way, only the latency trade
    /// changes, so starvation has to win.
    #[test]
    fn a_split_prime_is_refused_when_the_pool_cannot_afford_two() {
        assert!(prime_split_allowed(PRIME_PARTS), "an idle pool splits");
        assert!(prime_split_allowed(2), "two free permits are exactly enough");
        assert!(
            !prime_split_allowed(1),
            "one free permit must fetch serially ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â a split would queue its own second part"
        );
        assert!(!prime_split_allowed(0), "an empty pool must never split");
    }

    #[test]
    fn only_an_auth_key_failure_quarantines_a_bot() {
        for m in [
            "AUTH_BYTES_INVALID (400)",
            "AUTH_KEY_UNREGISTERED",
            "AUTH_KEY_INVALID",
            "SESSION_REVOKED",
            "USER_DEACTIVATED",
        ] {
            assert!(is_auth_failure(m), "{m} must quarantine");
        }
        for m in [
            "request error: read 0 bytes",
            "FILE_REFERENCE_EXPIRED (400)",
            "parts busy: waited 12004ms of a 12s window for a part permit (0 free)",
            "FLOOD_WAIT (420)",
        ] {
            assert!(!is_auth_failure(m), "{m} must not quarantine");
        }
    }

    /// 410 tells a player "deleted, never ask again"; a dead `file_reference` only
    /// means "ask again", so it must be 503 + `Retry-After`.
    #[test]
    fn a_dead_reference_is_retryable_and_a_dead_file_is_not() {
        let dead_ref = crate::telegram::GramErr {
            message: "FILE_REFERENCE_EXPIRED (400)".to_string(),
            file_reference: true,
            ..Default::default()
        };
        assert_eq!(
            giveup_status(&dead_ref),
            (503, "FILE_REFERENCE_EXPIRED", Some(2))
        );
        let other = crate::telegram::GramErr {
            message: "request error: read 0 bytes".to_string(),
            transport: true,
            ..Default::default()
        };
        assert_eq!(giveup_status(&other), (500, "DOWNLOAD_FAILED", None));
        // A PART THAT NEVER CAME BACK is retryable and must not be reported as
        // "busy": on the phone it happened with all 12 permits free, so calling
        // it PARTS_BUSY sent every reader (and every bug report) at the pool.
        let stalled = crate::telegram::GramErr {
            message: format!("{PART_STALL_PREFIX}: no part in 12000ms with 12 of 12 permits free"),
            transport: true,
            ..Default::default()
        };
        assert_eq!(giveup_status(&stalled), (503, "UPSTREAM_STALL", Some(2)));
        // A pool that really was empty must never be labelled a wire stall.
        let busy = crate::telegram::GramErr {
            message: format!("{GATE_BUSY_PREFIX}: waited 12000ms of a 12s window for a part permit (0 free)"),
            ..Default::default()
        };
        assert_ne!(giveup_status(&busy).1, "UPSTREAM_STALL");
    }

    /// A torn-down sender-pool runner is the WIRE, not the file.
    ///
    /// MEASURED 2026-11-22 on a MiTV (`short_code 5F6YHj`, `libmpv`, seek to
    /// 79 MB): grammers answered `SenderPoolRunner was dropped during retry at
    /// send`, `is_transport_reset()` matched none of its TCP phrasings, so the
    /// part ladder stopped after the first attempt and the pre-flight gave up
    /// with `500 DOWNLOAD_FAILED` after 5.2 s ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the one status a player never
    /// retries, which reads to the user as "this file is broken".
    #[test]
    fn a_dropped_sender_pool_runner_is_a_retryable_stall() {
        let dropped = crate::telegram::GramErr {
            message: "request error: dropped: SenderPoolRunner was dropped during retry at send"
                .to_string(),
            transport: true,
            ..Default::default()
        };
        assert_eq!(giveup_status(&dropped), (503, "UPSTREAM_STALL", Some(2)));
    }

    /// A stall extends the attempt budget; a saturated pool must not.
    #[test]
    fn a_stalled_part_earns_more_attempts_than_a_busy_pool() {
        // First attempt stalls: the budget grows past the original 4.
        assert_eq!(stall_attempt_budget(1, 4), 1 + PRIME_STALL_EXTRA_ATTEMPTS);
        assert!(stall_attempt_budget(1, 4) > 4, "a stall must buy more tries");
        // It only ever grows ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â a later stall cannot shrink it.
        assert_eq!(stall_attempt_budget(9, 4), 9 + PRIME_STALL_EXTRA_ATTEMPTS);
        // An already-generous budget is left alone.
        assert_eq!(stall_attempt_budget(1, 20), 20);
    }

    /// On a one-bot pool a repeated stall must evict and re-boot the bot.
    ///
    /// MEASURED 2026-11-25 (`short_code 96wp5L`, `pool_size: 1`): rotating the
    /// worker re-picked the same dead session nine times, at 12 s each, while all
    /// 12 permits were free ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â the player hung instead of playing.
    #[test]
    fn a_stalled_part_on_a_one_bot_pool_needs_a_reconnect() {
        assert!(stall_needs_reconnect(true, 2, 1));
        // A long stall only makes the case stronger.
        assert!(stall_needs_reconnect(true, 9, 1));
        // The FIRST stall still earns the ordinary rotate-and-retry: one blip is
        // not worth dropping the session.
        assert!(!stall_needs_reconnect(true, 1, 1));
        // With a second bot there is somewhere to rotate to, so nothing is
        // evicted ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â that path must keep behaving exactly as it did.
        assert!(!stall_needs_reconnect(true, 2, 2));
        assert!(!stall_needs_reconnect(true, 9, 8));
        // A saturated pool is not a dead session and must never evict a bot.
        assert!(!stall_needs_reconnect(false, 2, 1));
        assert!(!stall_needs_reconnect(false, 9, 1));
    }

    /// The two prefixes must never collapse into one string.
    ///
    /// `starts_with` is what routes every one of these decisions, so a prefix that
    /// is a prefix of the other would send a stalled part down the "wait, the pool
    /// is saturated" arm ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â which is exactly the confusion this pair exists to end.
    #[test]
    fn a_stalled_part_and_an_empty_pool_are_different_errors() {
        assert_ne!(GATE_BUSY_PREFIX, PART_STALL_PREFIX);
        assert!(!PART_STALL_PREFIX.starts_with(GATE_BUSY_PREFIX));
        assert!(!GATE_BUSY_PREFIX.starts_with(PART_STALL_PREFIX));
    }

    #[test]
    fn a_short_code_with_no_id_is_busy_not_missing() {
        let (status, stage, _) = empty_resolve_refusal(20);
        assert_eq!((status, stage), (503, "ORIGIN_BUSY"));
        let (status, stage, _) = empty_resolve_refusal(0);
        assert_eq!((status, stage), (503, "ORIGIN_BUSY"));
    }

    #[test]
    fn download_candidates_round_robin_unbound_shortcodes() {
        let usable = |_id: &str| true;
        let pool = vec!["bot_1".to_string(), "bot_2".to_string(), "bot_3".to_string()];

        // Request 1: short_code provided, bot_id empty (unbound).
        // pick_pool_bot returns bot_1.
        let (chosen1, cands1) = plan_download_candidates("", "short1", "bot_active", Some("bot_1"), &pool, usable);
        assert_eq!(chosen1, "bot_1");
        assert_eq!(cands1[0], "bot_1");

        // Request 2: next round-robin pick is bot_2.
        let (chosen2, cands2) = plan_download_candidates("", "short2", "bot_active", Some("bot_2"), &pool, usable);
        assert_eq!(chosen2, "bot_2");
        assert_eq!(cands2[0], "bot_2");

        // Request 3: next round-robin pick is bot_3.
        let (chosen3, cands3) = plan_download_candidates("", "short3", "bot_active", Some("bot_3"), &pool, usable);
        assert_eq!(chosen3, "bot_3");
        assert_eq!(cands3[0], "bot_3");
    }

    #[test]
    fn download_candidates_preserves_bound_bot() {
        let usable = |_id: &str| true;
        let pool = vec!["bot_1".to_string(), "bot_2".to_string(), "bot_3".to_string()];

        // Bound request: bot_id is already fixed to "bot_2" because the payload carries a minted file_id.
        // Even if pick_pool_bot would suggest "bot_1", it must NOT rotate away from the bound bot.
        let (chosen, cands) = plan_download_candidates("bot_2", "short1", "bot_active", Some("bot_1"), &pool, usable);
        assert_eq!(chosen, "bot_2");
        // Other pool bots are not added to candidates to prevent 410 FILE_REFERENCE_EXPIRED
        assert!(!cands.contains(&"bot_1".to_string()));
        assert!(!cands.contains(&"bot_3".to_string()));
    }

    /// A bot with no session file must never be the SERVING candidate while a
    /// login flood is armed: it cannot stream, it cannot be logged in either, and
    /// choosing it spends an attempt that re-arms the wait (measured:
    /// `retry_after: 2421`). The logged-in bot has to win.
    #[test]
    fn a_sessionless_bot_is_not_a_candidate_during_a_login_flood() {
        let pool = vec!["bot_no_session".to_string(), "bot_logged_in".to_string()];
        let flood = true;
        let usable = |id: &str| id == "bot_logged_in" || (!flood && id == "bot_no_session");

        // Unbound: `pick_pool_bot()` suggested the session-less bot.
        let (chosen, cands) = plan_download_candidates(
            "",
            "short1",
            "bot_no_session",
            Some("bot_no_session"),
            &pool,
            usable,
        );
        assert_eq!(chosen, "bot_logged_in", "the session-backed bot must win");
        assert_eq!(cands, vec!["bot_logged_in".to_string()]);
    }

    /// With no flood recorded, an env-supplied bot that has not logged in yet is
    /// still a legitimate candidate ÃƒÆ’Ã†â€™Ãƒâ€šÃ‚Â¢ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã…Â¡Ãƒâ€šÃ‚Â¬ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬Ãƒâ€šÃ‚Â a fresh dyno must be able to boot one.
    #[test]
    fn a_sessionless_env_bot_is_usable_when_no_flood_is_armed() {
        let pool = vec!["bot_env".to_string()];
        let flood = false;
        let usable = |id: &str| id == "bot_env" && !flood;
        let (chosen, cands) =
            plan_download_candidates("", "short1", "bot_env", Some("bot_env"), &pool, usable);
        assert_eq!(chosen, "bot_env");
        assert!(cands.contains(&"bot_env".to_string()));
    }

    #[test]
    fn disguised_executable_detection() {
        // 1. Valid MP4 (ftyp at offset 4) must NOT be flagged
        let valid_mp4 = [0x00, 0x00, 0x00, 0x20, b'f', b't', b'y', b'p', b'i', b's', b'o', b'm'];
        assert!(!is_disguised_executable(&valid_mp4, "movie.mp4", "video/mp4"));

        // 2. Valid MKV (EBML ID \x1A\x45\xDF\xA3) must NOT be flagged
        let valid_mkv = [0x1A, 0x45, 0xDF, 0xA3, 0x93, 0x42, 0x86];
        assert!(!is_disguised_executable(&valid_mkv, "movie.mkv", "video/x-matroska"));

        // 3. Legitimate EXE file with MZ header must NOT be flagged (no false positive for apps)
        let mut pe_exe = vec![0u8; 512];
        pe_exe[0] = b'M';
        pe_exe[1] = b'Z';
        pe_exe[0x3C] = 0x80;
        pe_exe[0x80] = b'P';
        pe_exe[0x81] = b'E';
        pe_exe[0x82] = 0;
        pe_exe[0x83] = 0;
        assert!(!is_disguised_executable(&pe_exe, "setup.exe", "application/octet-stream"));
        assert!(!is_disguised_executable(&pe_exe, "app.apk", "application/vnd.android.package-archive"));
        assert!(!is_disguised_executable(&pe_exe, "archive.zip", "application/zip"));

        // 4. Disguised Windows PE executable claiming to be .mp4 MUST be flagged
        assert!(is_disguised_executable(&pe_exe, "Resident.Evil.2026.mp4", "video/mp4"));
        assert!(is_disguised_executable(&pe_exe, "movie.mkv", ""));

        // 5. DOS executable with "This program cannot be run in DOS mode" claiming to be .avi MUST be flagged
        let mut dos_exe = vec![0u8; 128];
        dos_exe[0] = b'M';
        dos_exe[1] = b'Z';
        dos_exe[0x20..0x20 + 12].copy_from_slice(b"This program");
        assert!(is_disguised_executable(&dos_exe, "video.avi", "video/x-msvideo"));

        // 6. Linux ELF binary claiming to be .mp4 MUST be flagged
        let elf = [0x7F, b'E', b'L', b'F', 0x02, 0x01, 0x01, 0x00];
        assert!(is_disguised_executable(&elf, "movie.mp4", "video/mp4"));
        // But legitimate ELF without media extension must NOT be flagged
        assert!(!is_disguised_executable(&elf, "my_binary.bin", "application/octet-stream"));

        // 7. Short buffers must NOT panic and return false
        assert!(!is_disguised_executable(&[b'M', b'Z'], "movie.mp4", "video/mp4"));
        assert!(!is_disguised_executable(&[], "movie.mp4", "video/mp4"));
    }

    /* learned per-bot part window -------------------------------------------- */

    /// A window starts at ONE part (MadelineProto's `$fileWindow = 1.0`): the
    /// second part waits, and the first release admits exactly one more.
    #[test]
    fn a_file_window_starts_at_one_and_makes_the_second_part_wait() {
        let mut w = FileWindow::new();
        assert_eq!(w.limit(), 1, "MP starts the file window at one request");
        assert!(w.try_acquire());
        assert!(!w.try_acquire(), "a second part must wait for a release");
        w.release();
        assert!(w.try_acquire(), "the freed slot admits the queued part");
        assert!(!w.try_acquire());
    }

    /// Growth is `1/window` per saturated window of answers, and only while the
    /// window is saturated ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â so an idle bot does not creep to the cap, and a busy
    /// one takes many windows to reach it.
    ///
    /// The curve is the point: additive growth (what this replaced) jumped
    /// 2 ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â ÃƒÂ¢Ã¢â€šÂ¬Ã¢â€žÂ¢ 20 in about seventeen seconds and let one response own every part the
    /// DC would take.
    #[test]
    fn a_file_window_grows_by_one_over_the_window_not_by_one() {
        // One answer against a half-empty window proves nothing about demand: at
        // a window of 4.0 a single in-flight part is clearly not saturation.
        let mut idle = FileWindow::with_cap(8);
        idle.window = 4.0;
        assert!(idle.try_acquire());
        idle.on_answer();
        assert_eq!(idle.limit(), 4, "an unsaturated window must not grow");

        // A saturating answer at window 1.0 admits 1.0 -> 2.0.
        let mut w = FileWindow::new();
        assert!(w.try_acquire());
        w.on_answer();
        assert_eq!(w.limit(), 2, "1 + 1/1 = 2.0");

        // Saturate window 2.0: two answers, landing on 2.5 ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â still TWO parts of
        // gateway, because the limit truncates.
        assert!(w.try_acquire());
        w.on_answer();
        assert_eq!(w.limit(), 2, "one answer is not a 2-wide window");
        w.on_answer();
        assert!((w.window - 2.5).abs() < 1e-4, "2 + 1/2 = 2.5, got {}", w.window);
        assert_eq!(w.limit(), 2, "2.5 truncates to 2, so the extra slot is headroom");

        // Two more saturated answers: 2.5 + 0.4 = 2.9, still two parts.
        w.on_answer();
        w.on_answer();
        assert!((w.window - 2.9).abs() < 1e-3, "2.5 + 1/2.5 = 2.9, got {}", w.window);
        assert_eq!(w.limit(), 2, "2.9 still truncates to 2");

        // And two more: 2.9 + 0.345 = 3.24 ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â an integer after four full windows.
        w.on_answer();
        w.on_answer();
        assert_eq!(w.limit(), 3, "3.24 truncates to 3");

        // Growth stops at the cap, never above it.
        for _ in 0..400 {
            while w.try_acquire() {}
            w.on_answer();
            w.release();
        }
        assert_eq!(w.limit(), FILE_WINDOW_MAX, "the cap holds");

        // `--inflight` below the cap is a hard ceiling, not a starting point.
        let mut small = FileWindow::with_cap(3);
        for _ in 0..400 {
            while small.try_acquire() {}
            small.on_answer();
            small.release();
        }
        assert_eq!(small.limit(), 3, "the process inflight wins over the cap");
    }

    /// A rejection halves the window with a floor of ONE part, at most once per
    /// window of answers ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â MP's guard, so one burst of twenty rejections cannot
    /// collapse the ceiling in a single tick.
    #[test]
    fn a_file_window_halves_on_a_reject_at_most_once_per_window_of_answers() {
        let mut w = FileWindow::new();
        for _ in 0..400 {
            while w.try_acquire() {}
            w.on_answer();
            w.release();
        }
        assert_eq!(w.limit(), FILE_WINDOW_MAX);

        // The first rejection is always allowed to halve (MP starts the counter
        // at INF) ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â and it halves the IN-FLIGHT count, not the window alone.
        w.on_reject();
        assert!(w.window <= 4.0, "min(window, in_flight) / 2, got {}", w.window);
        let after_first = w.window;

        // A second rejection in the same window of answers must NOT halve again.
        w.on_reject();
        assert!((w.window - after_first).abs() < 1e-4, "the guard holds the window");

        // The floor is one part, never zero.
        for _ in 0..64 {
            w.answers_since_decrease = f32::INFINITY;
            w.on_reject();
        }
        assert_eq!(w.limit(), 1, "the floor is one part");

        // A halving below the parts already out must not corrupt the count.
        let mut held = FileWindow::with_cap(8);
        held.window = 4.0;
        held.answers_since_decrease = f32::INFINITY;
        assert!(held.try_acquire());
        assert!(held.try_acquire());
        held.on_reject();
        assert_eq!(held.limit(), 1, "min(4, 2) / 2 = 1");
        assert!(!held.try_acquire(), "two parts are still out");
        held.release();
        assert!(!held.try_acquire(), "one part is still out");
        held.release();
        assert!(held.try_acquire());
    }

    /// A body fills the window MINUS the reserve, and a pre-flight may take the
    /// reserve: that is the whole point of keeping it.
    #[test]
    fn a_body_cannot_take_the_slots_reserved_for_a_seek() {
        let mut w = FileWindow::with_cap(20);
        w.window = 12.0;
        assert_eq!(w.limit(), 12, "the window the DC tolerates");
        assert_eq!(w.body_limit(), 10, "12/4 = 3, capped at 2, so two are free");

        let mut taken = 0;
        while w.try_acquire_body() {
            taken += 1;
        }
        assert_eq!(taken, 10, "the read-ahead stops two short");

        // The pre-flight still gets in Ã¢â‚¬â€ twice Ã¢â‚¬â€ and no further.
        assert!(w.try_acquire(), "a first byte may use the reserve");
        assert!(w.try_acquire(), "both reserved slots");
        assert!(!w.try_acquire(), "but never past the learned window");

        // A small window is not gutted: below 8 the reserve is under two slots.
        let mut small = FileWindow::with_cap(8);
        small.window = 2.0;
        assert_eq!(small.body_limit(), 2, "2/4 = 0, so nothing is withheld");
        small.window = 8.0;
        assert_eq!(small.body_limit(), 6, "8/4 = 2");
        small.window = 1.0;
        assert_eq!(small.body_limit(), 1, "a window of one still admits the body");
    }

    /// A window that is full AND motionless is wedged, and freeing it is the
    /// only recovery a `parts busy` answer can reach: no rejection halves it, the
    /// part timeout only RELEASES, and the lane is never judged sick for it.
    #[test]
    fn a_full_window_is_wedged_only_after_it_stops_moving() {
        let mut w = FileWindow::with_cap(8);
        w.window = 2.0;
        assert_eq!(w.limit(), 2);
        assert!(w.try_acquire());
        assert!(w.try_acquire());
        assert!(
            !w.stuck(FILE_WINDOW_STUCK_SECS),
            "a window that just moved is busy, not wedged"
        );
        w.last_progress = std::time::Instant::now()
            .checked_sub(std::time::Duration::from_secs(FILE_WINDOW_STUCK_SECS + 1))
            .expect("an Instant this recent can always be aged");
        assert!(w.stuck(FILE_WINDOW_STUCK_SECS), "full and silent past the deadline");

        w.reset_stuck();
        assert_eq!(w.in_flight, 0, "the old epoch no longer counts");
        assert_eq!(w.limit(), 1, "2.0 / 2 = 1.0, and it backs off like a rejection");
        assert!(!w.stuck(FILE_WINDOW_STUCK_SECS), "a reset window is fresh");
        assert!(w.try_acquire(), "the waiter that healed it gets in");
    }

    /// A part that outlives its own deadline has to look like a WIRE fault, or
    /// neither learner reacts: `window_rejects` decides whether the window
    /// halves, and the same `transport` flag is what parks the connection.
    ///
    /// That is the whole point of moving the deadline inside the fetch ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â when
    /// the caller owned it, the dropped future only released its slot, so a DC
    /// stalling every part halved nothing and parked nothing.
    #[test]
    fn a_part_deadline_is_a_transport_reject() {
        let e = part_timeout_error();
        assert!(e.transport, "retryable, and parkable");
        assert!(window_rejects(&e), "the window must halve on it");
        assert!(!e.file_reference, "the file is not the fault");
        assert!(e.flood_wait.is_none(), "nor the account");
        assert!(
            e.message.contains(&PART_FETCH_TIMEOUT_SECS.to_string()),
            "the message must name the deadline: {}",
            e.message
        );
        // It is not a stall-prefix error: a stall says the pool was FREE and the
        // wire was dead, while this one says the fetch was still outstanding.
        assert!(!e.message.starts_with(PART_STALL_PREFIX));
        assert!(!e.message.starts_with(GATE_BUSY_PREFIX));
    }

    /// The shared-map heal fires once, not once per waiter: the second one must    /// find a fresh window rather than halving it again.
    #[test]
    fn the_shared_map_heals_a_wedged_window_exactly_once() {
        let key = "wedged-window-heal-test";
        let mut filled = 0;
        while file_window_try(key, true) {
            filled += 1;
        }
        assert!(filled >= 1, "the window admitted at least one part");
        {
            let mut map = file_windows();
            let w = map
                .get_mut(&file_window_key(key))
                .expect("the fill above created the window");
            w.last_progress = std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(FILE_WINDOW_STUCK_SECS + 1))
                .expect("an Instant this recent can always be aged");
        }
        let (held, from, to) = file_window_reset_stuck(key).expect("it was wedged");
        assert_eq!(held, filled, "it reports what it freed");
        assert_eq!(to, (from / 2).max(1), "halved, like a reject");
        assert!(
            file_window_reset_stuck(key).is_none(),
            "the second waiter must not halve it again"
        );
        assert!(file_window_try(key, true), "and the freed slot is usable");
    }

    #[test]
    fn a_slot_from_before_a_wedge_reset_cannot_change_the_new_window() {
        let key = "issue24-wedged-epoch-test";
        let old_epoch = file_window_try_epoch(key, true).expect("old body slot");
        {
            let mut map = file_windows();
            let w = map.get_mut(&file_window_key(key)).unwrap();
            w.last_progress = std::time::Instant::now()
                .checked_sub(std::time::Duration::from_secs(FILE_WINDOW_STUCK_SECS + 1))
                .expect("an Instant this recent can always be aged");
        }
        assert!(file_window_reset_stuck(key).is_some());
        let new_epoch = file_window_try_epoch(key, true).expect("new body slot");
        assert_ne!(old_epoch, new_epoch, "a reset must start a new epoch");

        file_window_answer(key, old_epoch);
        file_window_release(key, old_epoch);
        {
            let map = file_windows();
            let w = map.get(&file_window_key(key)).unwrap();
            assert_eq!(w.in_flight, 1, "the new holder is still counted");
            assert_eq!(w.answers_since_grow, 0, "an old answer cannot grow it");
        }
        file_window_release(key, new_epoch);
        assert_eq!(file_windows().get(&file_window_key(key)).unwrap().in_flight, 0);
    }

    /// The window's ceiling is the PROCESS part budget, not one connection's.    ///
    /// This is the whole reason a read-ahead can work at all: with
    /// `min(FILE_WINDOW_MAX, inflight)` a bot was pinned to `--inflight` (2)
    /// parts, so a response asking for 20 got 2 and 14 of the 16 sockets stayed
    /// idle.
    #[test]
    fn the_file_window_cap_is_the_whole_process_budget() {
        let shipped = window_cap_from(crate::DEFAULT_WORKERS, crate::DEFAULT_INFLIGHT);
        assert_eq!(
            shipped,
            (crate::DEFAULT_WORKERS * crate::DEFAULT_INFLIGHT) as u32,
            "16 sockets x 2 parts = 32 parts, the advertised total"
        );
        assert!(
            shipped > crate::DEFAULT_INFLIGHT as u32,
            "a per-bot ceiling equal to the per-CONNECTION count is the bug"
        );
        assert_eq!(window_cap_from(16, 3), 48);
        assert_eq!(window_cap_from(4, 8), 32);
        assert_eq!(window_cap_from(1, 2), 2, "one socket really is 2 parts");
        // Degenerate configurations still get a usable window.
        assert_eq!(window_cap_from(0, 0), 1);
        assert_eq!(window_cap_from(1, 0), 1);
    }

    /* per-response read-ahead ------------------------------------------------- */

    /// The knob's contract: default 20, `1` is the sequential escape hatch, and
    /// nothing above 32 (the process budget's shape) is believed.
    #[test]
    fn the_stream_prefetch_depth_is_clamped_to_the_supported_range() {
        assert_eq!(DEFAULT_STREAM_PREFETCH, 12, "measured 2026-12-01: 20 left a seek nothing to take");
        assert_eq!(MAX_STREAM_PREFETCH, 32);
        assert_eq!(clamp_prefetch(0), 1, "0 would stop the body");
        assert_eq!(clamp_prefetch(1), 1, "1 = one part at a time");
        assert_eq!(clamp_prefetch(20), 20);
        assert_eq!(clamp_prefetch(32), 32);
        assert_eq!(clamp_prefetch(33), MAX_STREAM_PREFETCH);
        assert_eq!(clamp_prefetch(usize::MAX), MAX_STREAM_PREFETCH);
    }

    /// A 1 MB window becomes exactly the parts `upload.getFile` will be asked
    /// for: same bytes, same order, each one legal on its own.
    #[test]
    fn a_one_mb_window_plan_is_cut_into_its_parts() {
        let mb = crate::telegram::MB;
        let chunk = crate::telegram::MAX_CHUNK;
        let parts = plan_parts(vec![(0, mb), (mb, mb), (2 * mb, 700 * 1024)]);

        // Two 512 KB parts per whole window; a 700 KB tail is 512 KB + 188 KB,
        // exactly as `fetch_range_core()` would have asked for it.
        assert_eq!(
            &parts[..4],
            &[(0, chunk), (chunk, chunk), (mb, chunk), (mb + chunk, chunk)],
            "a 1 MB window is two 512 KB parts, in file order"
        );
        assert_eq!(parts.len(), 6);
        assert_eq!(parts[4], (2 * mb, chunk));
        assert_eq!(parts[5], (2 * mb + chunk, 700 * 1024 - chunk));

        // Contiguous, in order, and not one byte more or less than the plan.
        let mut cursor = 0u64;
        for (pos, want) in &parts {
            assert_eq!(*pos, cursor, "the part plan must not leave a gap or overlap");
            assert!(*want > 0);
            assert!(*want <= chunk, "512 KB is grammers' ceiling");
            assert_eq!(
                pos / mb,
                (pos + want - 1) / mb,
                "a part must never cross a 1 MB boundary"
            );
            // A FULL part is exactly ONE `upload.getFile`: handing it to
            // `fetch_range_core()` cannot collapse it into several 4 KB chunks.
            // A partial tail (the window's last bytes) may need two aligned
            // requests ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â the same two the old window-level code asked for, because
            // Telegram's limit must be a power-of-two multiple of 4096.
            let one_request = crate::telegram::plan_limit(*pos, *want);
            assert!(one_request > 0);
            if *want == chunk {
                assert_eq!(one_request, chunk, "a full part must be one request at {pos}");
            } else {
                assert!(
                    want.div_ceil(one_request) <= 2,
                    "a tail part must not cost more requests than before ({pos} want {want})"
                );
            }
            cursor += want;
        }
        assert_eq!(cursor, 2 * mb + 700 * 1024);
    }

    /// The split plan splits the same way, and the 4096-alignment `skip` belongs
    /// to the first part of a window only.
    #[test]
    fn a_split_window_is_cut_into_parts_and_keeps_its_skip_first() {
        let chunk = crate::telegram::MAX_CHUNK;
        let mb = crate::telegram::MB;
        let plan = vec![
            SplitWindow { part: 0, pos: 0, want: mb, skip: 4096 },
            SplitWindow { part: 1, pos: 0, want: 512 * 1024, skip: 0 },
        ];
        let parts = split_plan_parts(plan);
        assert_eq!(parts.len(), 3);
        assert_eq!((parts[0].part, parts[0].pos, parts[0].want, parts[0].skip), (0, 0, chunk, 4096));
        assert_eq!(parts[1].skip, 0, "the skip is not repeated on the second part");
        assert_eq!((parts[1].pos, parts[1].want), (chunk, chunk));
        assert_eq!((parts[2].part, parts[2].pos), (1, 0), "the next split part starts at 0");
        assert_eq!(parts[2].want, chunk);
        // The client's bytes are the sum of (want - skip), exactly as before.
        let delivered: u64 = parts.iter().map(|w| w.want - w.skip).sum();
        assert_eq!(delivered, mb + chunk - 4096);
    }

    /// A rejection discards the growth count: answers counted against the old,
    /// larger window must not grow the new one early.
    #[test]
    fn a_reject_restarts_the_growth_window() {
        let mut w = FileWindow::with_cap(8);
        w.window = 4.0;
        assert_eq!(w.limit(), 4);
        for _ in 0..3 {
            assert!(w.try_acquire());
        }
        // Halving needs a window of answers since the last one (MP's guard), so
        // this is the full window it is allowed to act on.
        w.answers_since_decrease = f32::INFINITY;
        w.on_reject();
        assert_eq!(w.limit(), 1, "min(4, 3) / 2 = 1.5, truncated to 1");
        assert_eq!(w.answers_since_grow, 0, "the stale count is discarded");

        // One saturated answer on the new 1.5-wide window grows it again ÃƒÆ’Ã‚Â¢ÃƒÂ¢Ã¢â‚¬Å¡Ã‚Â¬ÃƒÂ¢Ã¢â€šÂ¬Ã‚Â from
        // 1.5, not from the old 4.0.
        while w.try_acquire() {}
        w.on_answer();
        assert!(
            (w.window - 2.1667).abs() < 1e-3,
            "1.5 + 1/1.5 = 2.17, got {}",
            w.window
        );
        assert_eq!(w.limit(), 2);
    }

    /// Only the server's "too much" answers may shrink a window; our own busy
    /// refusal and a dead reference are not rate signals.
    #[test]
    fn only_a_stall_flood_or_dropped_socket_shrinks_the_window() {
        let stall = crate::telegram::GramErr {
            message: format!("{PART_STALL_PREFIX}: no part in 12000ms with 12 of 12 permits free"),
            transport: true,
            ..Default::default()
        };
        assert!(window_rejects(&stall));
        let flood = crate::telegram::GramErr {
            message: "FLOOD_WAIT (420)".to_string(),
            flood_wait: Some(30),
            ..Default::default()
        };
        assert!(window_rejects(&flood));
        let dropped = crate::telegram::GramErr {
            message: "request error: connection reset by peer (os error 104)".to_string(),
            transport: true,
            ..Default::default()
        };
        assert!(window_rejects(&dropped));
        let busy = crate::telegram::GramErr {
            message: format!("{GATE_BUSY_PREFIX}: waited 12000ms for this bot's part window"),
            ..Default::default()
        };
        assert!(!window_rejects(&busy), "our own queue must not halve the window");
        let dead = crate::telegram::GramErr {
            message: "FILE_REFERENCE_EXPIRED (400)".to_string(),
            file_reference: true,
            ..Default::default()
        };
        assert!(!window_rejects(&dead));

        // OUR QUEUE IS NOT THE WIRE. A part that never got a slot is this
        // process's own window talking, and treating it as a wire fault is what
        // collapsed the window to one under a reset storm (381 `part never
        // started` lines in one 1500-line window of live traffic).
        let queued = queue_wait_error();
        assert!(is_local_queue_error(&queued.message), "{}", queued.message);
        assert!(
            !window_rejects(&queued),
            "a queue wait must not halve the window"
        );
        let backstop = crate::telegram::GramErr {
            message: "part never started: queued 35s for a part slot".to_string(),
            transport: true,
            ..Default::default()
        };
        assert!(is_local_queue_error(&backstop.message));
        assert!(!window_rejects(&backstop));
        // …while the wire keeps its full weight.
        assert!(!is_local_queue_error(&stall.message));
        assert!(!is_local_queue_error(&dropped.message));
        assert!(!is_local_queue_error(&flood.message));
    }

    #[test]
    fn a_body_can_grow_the_learned_window_past_four() {
        let mut w = FileWindow::with_cap(20);
        for _ in 0..20_000 {
            while w.try_acquire_body() {}
            assert!(w.in_flight > 0, "a body must get at least one slot");
            w.on_answer();
            w.release();
        }
        assert!(
            w.limit() > 4,
            "a full body window must keep probing instead of pinning at 4"
        );
        assert_eq!(
            w.limit(),
            w.cap,
            "the window should reach the configured cap under sustained body load"
        );
        assert_eq!(w.body_limit(), w.cap - 2, "the cap keeps its pre-flight reserve");
    }

    #[test]
    fn a_verified_refresh_keeps_metadata_and_is_cached_again() {
        let short_code = "issue24-verified-cache-row";
        let bot_id = "issue24-test-bot";
        mark_reference_verified(short_code, bot_id, "fresh-verified-id", 12_345, "episode.mkv");
        let hit = crate::resolve::resolve_shortcode_cached(short_code, bot_id)
            .expect("the verified refresh must be a usable cached row");
        assert_eq!(jstr(&hit, "file_id_mt"), "fresh-verified-id");
        assert_eq!(hit["file_size"], 12_345);
        assert_eq!(jstr(&hit, "file_name"), "episode.mkv");
        assert!(hit["verified_at"].as_i64().unwrap_or(0) > 0);
    }

    #[test]
    fn refreshed_ids_are_tracked_per_bot() {
        let slot = std::sync::Mutex::new(HashMap::new());
        remember_refreshed_id(&slot, "bot-a", "id-a");
        remember_refreshed_id(&slot, "bot-b", "id-b");
        remember_refreshed_id(&slot, "bot-a", "id-a-new");
        let current = slot.lock().unwrap();
        assert_eq!(current.get("bot-a").map(String::as_str), Some("id-a-new"));
        assert_eq!(current.get("bot-b").map(String::as_str), Some("id-b"));
    }

    #[test]
    fn the_body_stall_guard_outwaits_the_part_deadline_and_retry_queue() {
        assert!(
            STREAM_STALL_TIMEOUT_SECS
                > PART_FETCH_TIMEOUT_SECS + FILE_WINDOW_QUEUE_WAIT_SECS,
            "the outer abort must not cut off the inner deadline and its retry"
        );
    }
}
