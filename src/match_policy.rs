//! Origin-owned, editable matching policy — client side.
//!
//! `GET {wp_api_base}/client-policy?id=<base item id>` returns the versioned
//! snapshot for ONE item (the origin returns only that item's profile(s);
//! `release_groups` are small and global):
//!
//! ```json
//! {
//!   "schema": 1,
//!   "revision": 7,
//!   "release_groups": ["SomeGroup"],
//!   "profiles": [
//!     {"title": "Yunchu's Vengeance", "year": 2026, "aliases": ["Yunchus Vengeance"],
//!      "episodes": [
//!        {"season": 0, "episode": 1, "media_type": "movie",
//!         "aliases": ["Finding Harry: The Craft Behind the Magic"]}
//!      ]}
//!   ]
//! }
//! ```
//!
//! The origin owns the editable data; this module only validates it, keeps the
//! last-known-good snapshot PER ITEM KEY, and exposes PURE lookups. Nothing
//! here reads the network except the `snapshot*` functions, so tests never need
//! HTTP.
//!
//! Rules that keep the policy additive:
//!
//! * an empty policy (schema 1, revision 0, no groups, no profiles) is the
//!   fresh-install default and changes no matcher decision;
//! * a failed fetch (404, transport error, malformed JSON, bad schema) keeps
//!   that key's previous snapshot, so an endpoint that does not exist yet is
//!   harmless;
//! * one `snapshot_for()` per `/stream` request fixes the revision used for the
//!   response cache key and every match/search in that request (no mixing).
//!   The revision is a content hash for THAT item, so editing one title never
//!   invalidates another title's cached list;
//! * the map of item keys is capped (LRU eviction) so per-item snapshots can
//!   never grow without bound.
//!
//! A key's FIRST fetch (fresh install or after LRU eviction) is awaited by the
//! request, bounded by [`FETCH_TIMEOUT`] (3 s) and single-flighted across
//! concurrent cold callers, so an episode-pinned special never answers from
//! the empty revision-0 default. TTL refreshes (300 s) after a successful load
//! stay background/non-blocking and keep the last-known-good snapshot. Nothing
//! is logged per request: log lines are written for state transitions only
//! (absent → active, revision N → N+1, active → unavailable).

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

/// The only policy schema this client understands.
pub const SCHEMA: u32 = 1;
/// How long a snapshot (or a failed attempt) is reused before re-asking origin.
pub const REFRESH_TTL: Duration = Duration::from_secs(300);
/// Bound on the whole policy fetch (connect + headers + body).
pub const FETCH_TIMEOUT: Duration = Duration::from_secs(3);
/// Hard ceilings so one origin payload cannot balloon the matcher.
pub const MAX_RELEASE_GROUPS: usize = 64;
pub const MAX_PROFILES: usize = 512;
pub const MAX_ALIASES_PER_PROFILE: usize = 32;
pub const MAX_EPISODES_PER_PROFILE: usize = 64;
pub const MAX_ALIASES_PER_EPISODE: usize = 32;
/// Cap on the per-item snapshot map; least-recently-used keys are evicted.
pub const MAX_POLICY_KEYS: usize = 64;

/// One canonical catalogue title and the extra spellings origin knows for it.
///
/// `year` is the release year the profile applies to; `0` (the serde default)
/// means any year. `title` is the canonical catalogue title.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct MatchProfile {
    pub title: String,
    pub year: i32,
    pub aliases: Vec<String>,
    /// Per-episode overrides. Missing on schema-1 payloads from before v2, so
    /// the serde default keeps every older payload valid.
    pub episodes: Vec<EpisodeAliases>,
}

/// A per-episode alias entry: for THIS requested (season, episode) the origin
/// pins a different spelling — and possibly a different media type.
///
/// `media_type` is `"movie"` or `"series"`; a `movie` entry means the special
/// is a film even though the client asked under a series item id, so the
/// caller must use the movie matcher with season/episode zero semantics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
pub struct EpisodeAliases {
    /// `0` is allowed (Stremio specials are S0E1).
    pub season: i32,
    /// Must be >= 1.
    pub episode: i32,
    /// `"movie"` or `"series"`.
    pub media_type: String,
    pub aliases: Vec<String>,
}

/// One origin policy snapshot. Unknown JSON fields are ignored by serde.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MatchPolicy {
    /// Required: a missing `schema` is a serde error, a wrong one is rejected
    /// by [`MatchPolicy::validate()`].
    pub schema: u32,
    #[serde(default)]
    pub revision: u64,
    #[serde(default)]
    pub release_groups: Vec<String>,
    #[serde(default)]
    pub profiles: Vec<MatchProfile>,
}

impl Default for MatchPolicy {
    /// The fresh-install / last-resort policy: revision 0, nothing to add.
    fn default() -> Self {
        Self {
            schema: SCHEMA,
            revision: 0,
            release_groups: Vec::new(),
            profiles: Vec::new(),
        }
    }
}

impl MatchPolicy {
    /// Fresh-install default policy (revision 0). Behaves exactly like no
    /// policy at all: no aliases, no release groups. Kept as the named
    /// counterpart of [`MatchPolicy::default()`] for embedders/tests.
    #[allow(dead_code)]
    pub fn empty() -> Self {
        Self::default()
    }

    /// Pure parse + validate + normalize. No HTTP, no global state.
    ///
    /// * malformed JSON / missing `schema` → `Err`;
    /// * `schema != 1` → `Err`;
    /// * absurd list sizes → `Err`;
    /// * everything else is trimmed/deduplicated, empty aliases/groups are
    ///   dropped, and a profile with an empty canonical title is dropped.
    pub fn parse(bytes: &[u8]) -> Result<MatchPolicy, String> {
        let policy: MatchPolicy =
            serde_json::from_slice(bytes).map_err(|e| format!("invalid client-policy JSON: {e}"))?;
        policy.validate()?;
        Ok(policy.normalized())
    }

    /// Structural validation of an already-deserialized snapshot.
    pub fn validate(&self) -> Result<(), String> {
        if self.schema != SCHEMA {
            return Err(format!(
                "unsupported client-policy schema {} (want {SCHEMA})",
                self.schema
            ));
        }
        if self.release_groups.len() > MAX_RELEASE_GROUPS {
            return Err(format!(
                "client-policy has {} release_groups (max {MAX_RELEASE_GROUPS})",
                self.release_groups.len()
            ));
        }
        if self.profiles.len() > MAX_PROFILES {
            return Err(format!(
                "client-policy has {} profiles (max {MAX_PROFILES})",
                self.profiles.len()
            ));
        }
        for (i, profile) in self.profiles.iter().enumerate() {
            if profile.aliases.len() > MAX_ALIASES_PER_PROFILE {
                return Err(format!(
                    "client-policy profiles[{i}] has {} aliases (max {MAX_ALIASES_PER_PROFILE})",
                    profile.aliases.len()
                ));
            }
            if profile.episodes.len() > MAX_EPISODES_PER_PROFILE {
                return Err(format!(
                    "client-policy profiles[{i}] has {} episodes (max {MAX_EPISODES_PER_PROFILE})",
                    profile.episodes.len()
                ));
            }
            for (j, episode) in profile.episodes.iter().enumerate() {
                if episode.aliases.len() > MAX_ALIASES_PER_EPISODE {
                    return Err(format!(
                        "client-policy profiles[{i}].episodes[{j}] has {} aliases (max {MAX_ALIASES_PER_EPISODE})",
                        episode.aliases.len()
                    ));
                }
            }
        }
        Ok(())
    }

    /// Trim, drop empties and dedupe (case-insensitively). An alias equal to
    /// the title is kept: legacy `aka` data can contain it and it still feeds
    /// the matcher's alternate-title prefix rules (the origin alias search
    /// skips duplicate primary spellings separately).
    ///
    /// Episode entries are normalized too: `media_type` is lowercased and must
    /// be `movie` or `series`; `season` must be >= 0 and `episode` >= 1; empty
    /// or invalid entries are DROPPED (one bad optional entry must not throw
    /// away the rest of the item's policy); aliases are trimmed/deduped.
    fn normalized(self) -> MatchPolicy {
        let mut groups: Vec<String> = Vec::new();
        let mut seen_groups: std::collections::HashSet<String> = std::collections::HashSet::new();
        for group in self.release_groups {
            let g = group.trim();
            if g.is_empty() || !seen_groups.insert(g.to_lowercase()) {
                continue;
            }
            groups.push(g.to_string());
        }
        let mut profiles: Vec<MatchProfile> = Vec::new();
        for profile in self.profiles {
            let title = profile.title.trim();
            if title.is_empty() {
                continue;
            }
            let mut aliases: Vec<String> = Vec::new();
            let mut seen_aliases: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for alias in profile.aliases {
                let a = alias.trim();
                if a.is_empty() {
                    continue;
                }
                let key = title_lookup_key(a);
                if key.is_empty() || !seen_aliases.insert(key) {
                    continue;
                }
                aliases.push(a.to_string());
            }
            let mut episodes: Vec<EpisodeAliases> = Vec::new();
            for episode in profile.episodes {
                let media_type = episode.media_type.trim().to_ascii_lowercase();
                if episode.season < 0
                    || episode.episode < 1
                    || !matches!(media_type.as_str(), "movie" | "series")
                {
                    continue;
                }
                let mut episode_aliases: Vec<String> = Vec::new();
                let mut seen_episode_aliases: std::collections::HashSet<String> =
                    std::collections::HashSet::new();
                for alias in episode.aliases {
                    let a = alias.trim();
                    if a.is_empty() {
                        continue;
                    }
                    let key = title_lookup_key(a);
                    if key.is_empty() || !seen_episode_aliases.insert(key) {
                        continue;
                    }
                    episode_aliases.push(a.to_string());
                }
                if episode_aliases.is_empty() {
                    continue;
                }
                episodes.push(EpisodeAliases {
                    season: episode.season,
                    episode: episode.episode,
                    media_type,
                    aliases: episode_aliases,
                });
            }
            profiles.push(MatchProfile {
                title: title.to_string(),
                year: profile.year.max(0),
                aliases,
                episodes,
            });
        }
        MatchPolicy {
            schema: self.schema,
            revision: self.revision,
            release_groups: groups,
            profiles,
        }
    }

    /// The aliases configured for a canonical title, respecting the year.
    ///
    /// Canonical-title comparison ignores decorations (`2026 • TvSeries`), a
    /// trailing type word and punctuation via [`title_lookup_key()`]. A profile
    /// with `year == 0` applies to any year; a dated profile only applies when
    /// the requested year (argument, else a year token in the title) equals it.
    /// An unknown requested year therefore never activates a dated profile.
    pub fn aliases_for(&self, title: &str, year: &str) -> Vec<String> {
        let key = title_lookup_key(title);
        if key.is_empty() {
            return Vec::new();
        }
        let mut requested_year = parse_year(year);
        if requested_year == 0 {
            requested_year = last_year_in_text(title);
        }
        let mut out: Vec<String> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        for profile in &self.profiles {
            if title_lookup_key(&profile.title) != key {
                continue;
            }
            if profile.year != 0 && profile.year != requested_year {
                continue;
            }
            for alias in &profile.aliases {
                let key = title_lookup_key(alias);
                if key.is_empty() || !seen.insert(key) {
                    continue;
                }
                out.push(alias.clone());
            }
        }
        out
    }

    /// Episode-alias entries matching the requested `(season, episode)`.
    ///
    /// Deliberately does NOT compare the profile title: the origin only returns
    /// the profile(s) for the requested base item id, so the per-item profile
    /// is already pinned. `season == 0` is a real season (Stremio specials).
    pub fn episode_aliases_for(&self, season: i32, episode: i32) -> Vec<&EpisodeAliases> {
        self.profiles
            .iter()
            .flat_map(|profile| profile.episodes.iter())
            .filter(|entry| entry.season == season && entry.episode == episode)
            .collect()
    }

    /// First matching episode entry plus the owning profile's `year` (0 = any
    /// year, so the caller falls back to the item's own year).
    pub fn episode_alias_lookup(
        &self,
        season: i32,
        episode: i32,
    ) -> Option<(i32, &EpisodeAliases)> {
        self.profiles.iter().find_map(|profile| {
            profile
                .episodes
                .iter()
                .find(|entry| entry.season == season && entry.episode == episode)
                .map(|entry| (profile.year, entry))
        })
    }
}

/// Normalised key used to compare canonical titles: decorations, release years,
/// trailing type words and punctuation are ignored.
///
/// `"Yunchu's Vengeance 2026 • TvSeries"` and `"Yunchu's Vengeance"` both give
/// `"yunchu s vengeance"`. This is deliberately the matcher's own title
/// normaliser (the same one its movie/series rules use), not a second dialect.
pub fn title_lookup_key(title: &str) -> String {
    crate::matcher::norm_title_for_match(title)
}

/// First 4-digit year in `text`, or `0`. Accepts `"2026"`, `"2026–"`,
/// `"2019-03-01"` and numeric-looking strings.
pub fn parse_year(text: &str) -> i32 {
    let chars: Vec<char> = text.chars().collect();
    if chars.len() < 4 {
        return 0;
    }
    for i in 0..=(chars.len() - 4) {
        if chars[i..i + 4].iter().all(|c| c.is_ascii_digit()) {
            let before_is_digit = i > 0 && chars[i - 1].is_ascii_digit();
            let after_is_digit = i + 4 < chars.len() && chars[i + 4].is_ascii_digit();
            if !before_is_digit && !after_is_digit {
                if let Ok(y) = chars[i..i + 4].iter().collect::<String>().parse::<i32>() {
                    return y;
                }
            }
        }
    }
    0
}

/// Last 4-digit year token in a title (`"Yunchu's Vengeance 2026 • TvSeries"`
/// → 2026). The last one is the release year when a title embeds another year.
fn last_year_in_text(text: &str) -> i32 {
    let chars: Vec<char> = text.chars().collect();
    let mut found = 0;
    if chars.len() < 4 {
        return 0;
    }
    for i in 0..=(chars.len() - 4) {
        if !chars[i..i + 4].iter().all(|c| c.is_ascii_digit()) {
            continue;
        }
        let before_is_digit = i > 0 && chars[i - 1].is_ascii_digit();
        let after_is_digit = i + 4 < chars.len() && chars[i + 4].is_ascii_digit();
        if before_is_digit || after_is_digit {
            continue;
        }
        if let Ok(y) = chars[i..i + 4].iter().collect::<String>().parse::<i32>() {
            found = y;
        }
    }
    found
}

/* ── release-group prefix stripping ───────────────────────────────────────── */

fn is_group_separator(c: char) -> bool {
    matches!(c, '.' | '_' | '-' | ' ' | '\t' | '[' | ']' | '(' | ')')
}

fn strip_separators(s: &str) -> &str {
    s.trim_start_matches(is_group_separator)
}

fn eq_ci(a: &str, b: &str) -> bool {
    a.to_lowercase() == b.to_lowercase()
}

/// Match ONE configured group at the very start of `text`.
///
/// Accepted shapes: `Group.`, `Group - `, `Group[`, `[Group] `, `(Group)_`.
/// The group must be followed by a separator; `Grouped...` does not match.
fn strip_one_group<'a>(text: &'a str, group: &str) -> Option<&'a str> {
    let glen = group.chars().count();
    // Bracketed form first: "[Group] Title" / "(Group) Title".
    if let Some(open) = text.chars().next() {
        let close = match open {
            '[' => Some(']'),
            '(' => Some(')'),
            _ => None,
        };
        if let Some(close) = close {
            if let Some(inner) = text.get(open.len_utf8()..) {
                let head: String = inner.chars().take(glen).collect();
                if eq_ci(&head, group) {
                    if let Some(after) = inner.get(head.len()..) {
                        if after.starts_with(close) {
                            let rest = &after[close.len_utf8()..];
                            return Some(strip_separators(rest));
                        }
                    }
                }
            }
        }
    }
    let head: String = text.chars().take(glen).collect();
    if !eq_ci(&head, group) {
        return None;
    }
    let rest = text.get(head.len()..)?;
    // Only a separator proves the prefix ENDS here: "XYZGrouped.Title" is a
    // different word and must not lose its first letters.
    if !rest.chars().next().is_some_and(is_group_separator) {
        return None;
    }
    Some(strip_separators(rest))
}

/// Strip configured `release_groups` prefixes from the START of a file title.
///
/// Case-insensitive, only at the start, and only when the group is followed by
/// a separator (`.`, `_`, `-`, whitespace or a bracket). A group name that
/// appears later inside the title is never removed. Stacked prefixes peel off
/// one at a time, bounded by the configured group count.
pub fn strip_release_group_prefix<'a>(file_title: &'a str, release_groups: &[String]) -> &'a str {
    if file_title.is_empty() || release_groups.is_empty() {
        return file_title;
    }
    let mut current = file_title;
    for _ in 0..release_groups.len() {
        let mut matched = false;
        for group in release_groups {
            let g = group.trim();
            if g.is_empty() {
                continue;
            }
            if let Some(rest) = strip_one_group(current, g) {
                current = rest;
                matched = true;
                break;
            }
        }
        if !matched {
            break;
        }
    }
    current
}

/* ── per-item snapshots (TTL refresh + last-known-good, bounded LRU) ──────── */

#[derive(Debug, Clone, PartialEq, Eq)]
enum Outcome {
    Never,
    Active,
    /// Stable label for the failure class (e.g. "absent: HTTP 404"), so the
    /// transition log does not repeat for every refresh of the same state.
    Unavailable(String),
}

struct PolicyState {
    active: Arc<MatchPolicy>,
    last_attempt: Option<Instant>,
    outcome: Outcome,
    last_used: u64,
    refreshing: bool,
    /// True once a valid policy payload has loaded at least once. Sticky across
    /// a later failed TTL refresh (the active Arc is then last-known-good).
    has_snapshot: bool,
}

impl PolicyState {
    fn new(last_used: u64) -> Self {
        Self {
            active: Arc::new(MatchPolicy::default()),
            last_attempt: None,
            outcome: Outcome::Never,
            last_used,
            refreshing: false,
            has_snapshot: false,
        }
    }
}

struct PolicyCache {
    keys: HashMap<String, PolicyState>,
    tick: u64,
}

fn cache_cell() -> &'static Mutex<PolicyCache> {
    static CELL: OnceLock<Mutex<PolicyCache>> = OnceLock::new();
    CELL.get_or_init(|| {
        Mutex::new(PolicyCache {
            keys: HashMap::new(),
            tick: 0,
        })
    })
}

fn lock_cache() -> std::sync::MutexGuard<'static, PolicyCache> {
    cache_cell().lock().unwrap_or_else(|e| e.into_inner())
}

/// Serializes background policy fetches. The double-check under it keeps one
/// in-flight fetch per key; different keys also share this small bound so a
/// burst of cold items cannot avalanche the origin.
static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// The stable base item key used for the per-item policy: a trailing `:S:E` is
/// stripped (`tt13918446:0:1` → `tt13918446`, `pm:post:9000012553:0:1` →
/// `pm:post:9000012553`, `tmdb:224377:1:1` → `tmdb:224377`). Every episode of
/// one item therefore shares a single snapshot and a single policy fetch.
pub fn policy_item_key(item_id: &str) -> String {
    crate::upstream::strip_episode_suffix(item_id)
}

fn refresh_due(state: &PolicyState) -> bool {
    match state.last_attempt {
        Some(t) => t.elapsed() >= REFRESH_TTL,
        None => true,
    }
}

/// How one snapshot lookup should load/refresh its key.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SnapshotDecision {
    /// TTL still fresh: return the active snapshot, no fetch.
    Fresh,
    /// No policy has ever loaded for this key and the first attempt is due:
    /// the caller MUST wait for the refresh, because the empty revision-0
    /// default could pick the wrong normal season substitution (a special
    /// movie pinned by an episode alias would become S01E01).
    AwaitCold,
    /// Last-known-good exists and its TTL elapsed: refresh in the background
    /// and return the active snapshot immediately.
    Background,
}

/// Pure cold/warm decision used by [`snapshot_for_key()`].
fn snapshot_decision(due: bool, has_snapshot: bool) -> SnapshotDecision {
    if !due {
        SnapshotDecision::Fresh
    } else if has_snapshot {
        SnapshotDecision::Background
    } else {
        SnapshotDecision::AwaitCold
    }
}

/// Wakes callers waiting on a cold key's first fetch. A watch channel is used
/// instead of a bare `Notify` so a completion that happens between the state
/// check and the wait cannot be missed.
fn refresh_done_sender() -> &'static tokio::sync::watch::Sender<u64> {
    static DONE: OnceLock<tokio::sync::watch::Sender<u64>> = OnceLock::new();
    DONE.get_or_init(|| tokio::sync::watch::channel(0u64).0)
}

/// The currently active snapshot for `key` WITHOUT a refresh attempt. Cheap;
/// used by code that already holds a request snapshot or runs outside a request.
pub fn active_for_key(key: &str) -> Arc<MatchPolicy> {
    lock_cache()
        .keys
        .get(key)
        .map(|state| state.active.clone())
        .unwrap_or_else(|| Arc::new(MatchPolicy::default()))
}

/// Compatibility alias for callers that have no item key (the empty-key slot).
#[allow(dead_code)]
pub fn active() -> Arc<MatchPolicy> {
    active_for_key("")
}

/// Take ONE snapshot for a request.
///
/// `item_id` may carry a trailing `:S:E`; the fetch is keyed by its base id
/// ([`policy_item_key()`]) so every episode of the same item shares one
/// snapshot and one policy fetch.
///
/// * **Cold key (no successful snapshot yet — fresh or evicted):** the first
///   fetch is AWAITED, bounded by [`FETCH_TIMEOUT`] (3 s). The empty revision-0
///   default is never returned for a cold key while its first fetch is in
///   flight, so a policy-pinned special cannot fall back to the wrong normal
///   season substitution. Concurrent cold callers wait on the same fetch.
/// * **Warm key (has a last-known-good snapshot):** returns the active `Arc`
///   immediately and, when its TTL elapsed, only schedules a background
///   refresh (single-flight per key through [`REFRESH_LOCK`] + re-check), so
///   TTL refreshes add no latency and a failed refresh keeps last-known-good.
///
/// The caller must use the returned `Arc` for the cache key and every decision
/// of that request; a newer revision published meanwhile only affects later
/// requests. The per-item revision is a content hash, so one title's edit never
/// invalidates another title's cached list.
pub async fn snapshot_for(item_id: &str) -> Arc<MatchPolicy> {
    snapshot_for_key(item_id).await
}

/// [`snapshot_for()`] for a base item key. Normalisation ([`policy_item_key()`])
/// is idempotent, so passing an item id with a trailing `:S:E` is also safe.
pub async fn snapshot_for_key(key: &str) -> Arc<MatchPolicy> {
    let key = policy_item_key(key);
    loop {
        let mut schedule = false;
        let mut wait_cold = false;
        let active = {
            let mut cache = lock_cache();
            cache.tick = cache.tick.wrapping_add(1);
            let tick = cache.tick;
            if !cache.keys.contains_key(&key) && cache.keys.len() >= MAX_POLICY_KEYS {
                // LRU eviction BEFORE insertion: a burst of distinct ids can never
                // grow the map past the cap.
                if let Some(oldest) = cache
                    .keys
                    .iter()
                    .min_by_key(|(_, state)| state.last_used)
                    .map(|(k, _)| k.clone())
                {
                    cache.keys.remove(&oldest);
                }
            }
            let entry = cache
                .keys
                .entry(key.clone())
                .or_insert_with(|| PolicyState::new(tick));
            entry.last_used = tick;
            let due = refresh_due(entry);
            match snapshot_decision(due, entry.has_snapshot) {
                SnapshotDecision::Fresh => entry.active.clone(),
                SnapshotDecision::Background => {
                    let active = entry.active.clone();
                    if !entry.refreshing {
                        entry.refreshing = true;
                        schedule = true;
                    }
                    active
                }
                SnapshotDecision::AwaitCold => {
                    wait_cold = true;
                    if !entry.refreshing {
                        entry.refreshing = true;
                        schedule = true;
                    }
                    entry.active.clone()
                }
            }
        };
        if schedule {
            let spawned = schedule_refresh(key.clone());
            if !spawned && wait_cold {
                // No Tokio runtime to run/await the refresh: keep the old
                // non-blocking fallback rather than spinning.
                return active;
            }
        }
        if !wait_cold {
            return active;
        }
        // Cold key: never return the empty default while the first fetch is
        // still in flight. Wait for its completion (success OR failure) and
        // re-evaluate: success returns the new policy, failure returns the
        // empty default as the fallback.
        let mut done = refresh_done_sender().subscribe();
        let still_refreshing = {
            let cache = lock_cache();
            cache.keys.get(&key).map(|state| state.refreshing).unwrap_or(false)
        };
        if !still_refreshing {
            // Completed already (or the key was evicted): re-evaluate.
            continue;
        }
        let _ = done.changed().await;
    }
}

/// Compatibility shim for callers without an item key (empty-key slot).
#[allow(dead_code)]
pub async fn snapshot() -> Arc<MatchPolicy> {
    snapshot_for_key("").await
}

/// Spawn the single refresh task for `key`. Returns false when there is no
/// Tokio runtime to host it (the refreshing flag is then cleared).
fn schedule_refresh(key: String) -> bool {
    match tokio::runtime::Handle::try_current() {
        Ok(handle) => {
            handle.spawn(async move {
                refresh_key_if_due(&key).await;
            });
            true
        }
        Err(_) => {
            // No Tokio runtime to host the background task: do not block; the
            // next request with a runtime will retry the refresh.
            let mut cache = lock_cache();
            if let Some(state) = cache.keys.get_mut(&key) {
                state.refreshing = false;
            }
            false
        }
    }
}

/// Attempt a refresh of ONE key if its TTL elapsed. Runs as a spawned task
/// (never inline on the request future, so a cancelled request cannot leave a
/// key stuck); [`REFRESH_LOCK`] + the re-check coalesce duplicate schedules.
/// Always clears `refreshing` for a key that still exists and then wakes cold
/// waiters — whether the fetch succeeded, failed, or was skipped.
async fn refresh_key_if_due(key: &str) {
    {
        let _guard = REFRESH_LOCK.lock().await;
        let need_fetch = {
            let cache = lock_cache();
            match cache.keys.get(key) {
                Some(state) => refresh_due(state),
                None => false, // evicted before this task ran
            }
        };
        if need_fetch {
            let fetched = fetch_remote(key).await;
            let now = Instant::now();
            let mut cache = lock_cache();
            // Evicted while the fetch was in flight: do not resurrect it.
            if let Some(state) = cache.keys.get_mut(key) {
                state.refreshing = false;
                state.last_attempt = Some(now);
                match fetched {
                    FetchResult::Policy(policy) => {
                        let new_revision = policy.revision;
                        let previous_revision = state.active.revision;
                        let was_active = state.outcome == Outcome::Active;
                        state.active = Arc::new(policy);
                        state.outcome = Outcome::Active;
                        state.has_snapshot = true;
                        if !was_active || new_revision != previous_revision {
                            crate::log::log(
                                "origin match policy active",
                                &serde_json::json!({
                                    "item_key": key,
                                    "revision": new_revision,
                                    "previous_revision": previous_revision,
                                    "profiles": state.active.profiles.len(),
                                    "release_groups": state.active.release_groups.len(),
                                }),
                            );
                        }
                    }
                    FetchResult::Unavailable(label) => {
                        let changed = state.outcome != Outcome::Unavailable(label.clone());
                        state.outcome = Outcome::Unavailable(label.clone());
                        if changed {
                            crate::log::log(
                                "origin match policy unavailable - keeping last-known-good",
                                &serde_json::json!({
                                    "item_key": key,
                                    "why": label,
                                    "active_revision": state.active.revision,
                                }),
                            );
                        }
                    }
                }
            }
        } else {
            let mut cache = lock_cache();
            if let Some(state) = cache.keys.get_mut(key) {
                state.refreshing = false;
            }
        }
    }
    // Wake every cold-key waiter; each re-checks its own key's state.
    let _ = refresh_done_sender().send_modify(|version| {
        *version = version.wrapping_add(1);
    });
}

enum FetchResult {
    Policy(MatchPolicy),
    /// `Unavailable` carries a STABLE label, e.g. "absent: HTTP 404",
    /// "invalid: schema", "timeout".
    Unavailable(String),
}

async fn fetch_remote(key: &str) -> FetchResult {
    let query = url::form_urlencoded::Serializer::new(String::new())
        .append_pair("id", key)
        .finish();
    let url = format!(
        "{}/client-policy?{}",
        crate::config::wp_api_base().trim_end_matches('/'),
        query
    );
    // ONE deadline covers connect + headers + body. Splitting `send` and
    // `bytes` into two `timeout(FETCH_TIMEOUT, …)` calls doubled the worst
    // case to 6 s while the background refresh lock was held.
    let fetched = tokio::time::timeout(FETCH_TIMEOUT, async {
        let request = crate::httpc::client()
            .get(&url)
            .header(reqwest::header::ACCEPT, "application/json");
        let response = request
            .send()
            .await
            .map_err(|_| "transport error".to_string())?;
        let status = response.status().as_u16();
        if status == 404 {
            // Expected until the origin ships the endpoint: keep this key's
            // previous snapshot (empty revision 0 on a fresh install).
            return Err("absent: HTTP 404".to_string());
        }
        if !response.status().is_success() {
            return Err(format!("absent: HTTP {status}"));
        }
        let bytes = response
            .bytes()
            .await
            .map_err(|_| "transport error reading body".to_string())?;
        MatchPolicy::parse(&bytes).map_err(|_| "invalid payload".to_string())
    })
    .await;
    match fetched {
        Err(_) => FetchResult::Unavailable("timeout".to_string()),
        Ok(Ok(policy)) => FetchResult::Policy(policy),
        Ok(Err(label)) => FetchResult::Unavailable(label),
    }
}

/* ── tests ────────────────────────────────────────────────────────────────── */

#[cfg(test)]
mod tests {
    use super::*;

    fn policy_from(json: &str) -> MatchPolicy {
        MatchPolicy::parse(json.as_bytes()).expect("valid policy")
    }

    #[test]
    fn parse_accepts_the_contract_and_defaults_everything_but_schema() {
        let full = policy_from(
            r#"{
                "schema": 1,
                "revision": 7,
                "release_groups": ["SomeGroup"],
                "profiles": [
                    {"title": "Yunchu's Vengeance", "year": 2026, "aliases": ["Yunchus Vengeance"]}
                ],
                "unknown_future_field": {"ignored": true}
            }"#,
        );
        assert_eq!(full.revision, 7);
        assert_eq!(full.release_groups, vec!["SomeGroup"]);
        assert_eq!(full.profiles.len(), 1);
        assert_eq!(full.profiles[0].title, "Yunchu's Vengeance");
        assert_eq!(full.profiles[0].year, 2026);
        assert_eq!(full.profiles[0].aliases, vec!["Yunchus Vengeance"]);

        // All fields except schema are optional.
        let minimal = policy_from(r#"{"schema": 1}"#);
        assert_eq!(minimal.revision, 0);
        assert!(minimal.release_groups.is_empty());
        assert!(minimal.profiles.is_empty());
        assert_eq!(minimal, MatchPolicy::default());

        // A profile without a year is an any-year profile; aliases default to [].
        let bare_profile = policy_from(r#"{"schema": 1, "profiles": [{"title": "Some Show"}]}"#);
        assert_eq!(bare_profile.profiles[0].year, 0);
        assert!(bare_profile.profiles[0].aliases.is_empty());
    }

    #[test]
    fn parse_rejects_malformed_json_missing_schema_and_unknown_schema() {
        assert!(MatchPolicy::parse(b"not json").is_err());
        assert!(MatchPolicy::parse(b"[]").is_err());
        assert!(MatchPolicy::parse(br#"{"revision": 7}"#).is_err(), "schema is required");
        assert!(MatchPolicy::parse(br#"{"schema": 0}"#).is_err());
        assert!(MatchPolicy::parse(br#"{"schema": 2}"#).is_err());
        assert!(MatchPolicy::parse(br#"{"schema": "1"}"#).is_err());
    }

    #[test]
    fn parse_normalizes_empty_and_duplicate_entries() {
        let p = policy_from(
            r#"{
                "schema": 1,
                "release_groups": [" Group ", "group", ""],
                "profiles": [
                    {"title": "  ", "aliases": ["Nope"]},
                    {"title": "Some Title", "aliases": [" Some Title ", "some title", "Alias", "alias", ""]}
                ]
            }"#,
        );
        assert_eq!(p.release_groups, vec!["Group"]);
        assert_eq!(p.profiles.len(), 1);
        assert_eq!(p.profiles[0].title, "Some Title");
        // Deduped case-insensitively. The title-equal alias is kept because the
        // legacy aka data contains such rows and the movie matcher uses it for
        // alternate-title prefix rules; the genuinely different one stays.
        assert_eq!(p.profiles[0].aliases, vec!["Some Title", "Alias"]);
    }

    #[test]
    fn decorated_title_and_year_find_the_profile_alias() {
        let p = policy_from(
            r#"{
                "schema": 1,
                "revision": 7,
                "profiles": [
                    {"title": "Yunchu's Vengeance", "year": 2026, "aliases": ["Yunchus Vengeance"]}
                ]
            }"#,
        );
        // The catalogue title as decorated by a client row (+ its year).
        assert_eq!(
            p.aliases_for("Yunchu's Vengeance 2026 • TvSeries", "2026"),
            vec!["Yunchus Vengeance"]
        );
        // The year can come from the decorated title when the caller has none.
        assert_eq!(
            p.aliases_for("Yunchu's Vengeance 2026 • TvSeries", ""),
            vec!["Yunchus Vengeance"]
        );
        assert_eq!(p.aliases_for("Yunchu's Vengeance", "2026"), vec!["Yunchus Vengeance"]);
        // Right title, wrong year: a dated profile must not apply.
        assert!(p.aliases_for("Yunchu's Vengeance", "2025").is_empty());
        assert!(p.aliases_for("Yunchu's Vengeance", "2027").is_empty());
        // Unknown requested year cannot activate a dated profile.
        assert!(p.aliases_for("Yunchu's Vengeance", "").is_empty());
        // Other titles never see it.
        assert!(p.aliases_for("Some Other Show", "2026").is_empty());
    }

    #[test]
    fn year_zero_profile_applies_to_any_year_and_title_normalization_is_symmetric() {
        let p = policy_from(
            r#"{
                "schema": 1,
                "profiles": [
                    {"title": "Yunchu's Vengeance 2026 • TvSeries", "year": 0, "aliases": ["Yunchus Vengeance"]}
                ]
            }"#,
        );
        assert_eq!(p.aliases_for("Yunchu's Vengeance", "1999"), vec!["Yunchus Vengeance"]);
        assert_eq!(p.aliases_for("Yunchu's Vengeance", ""), vec!["Yunchus Vengeance"]);
        assert_eq!(p.aliases_for("YUNCHU'S VENGEANCE (2026) • Movie", "2030"), vec!["Yunchus Vengeance"]);
    }

    #[test]
    fn empty_policy_has_no_aliases_and_no_groups() {
        let empty = MatchPolicy::default();
        assert_eq!(empty.revision, 0);
        assert!(empty.aliases_for("Yunchu's Vengeance", "2026").is_empty());
        assert!(empty.release_groups.is_empty());
        assert_eq!(
            strip_release_group_prefix("XYZGroup.Yunchus.Vengeance.2026.S01E01.mkv", &empty.release_groups),
            "XYZGroup.Yunchus.Vengeance.2026.S01E01.mkv"
        );
    }

    #[test]
    fn release_group_prefix_strips_only_at_start_with_a_separator() {
        let groups = vec!["XYZGroup".to_string()];
        // Leading, case-insensitive, all common separators.
        for title in [
            "XYZGroup.Yunchus.Vengeance.2026.S01E01.720p.mkv",
            "xyzgroup_Yunchus.Vengeance.2026.S01E01.720p.mkv",
            "XYZGroup - Yunchus.Vengeance.2026.S01E01.720p.mkv",
            "XYZGroup Yunchus.Vengeance.2026.S01E01.720p.mkv",
            "XYZGroup[Yunchus.Vengeance.2026.S01E01.720p.mkv",
            "[XYZGroup] Yunchus.Vengeance.2026.S01E01.720p.mkv",
            "(xyzgroup).Yunchus.Vengeance.2026.S01E01.720p.mkv",
        ] {
            let stripped = strip_release_group_prefix(title, &groups);
            assert!(
                stripped.starts_with("Yunchus.Vengeance") || stripped.starts_with("yunchus"),
                "{title:?} -> {stripped:?}"
            );
            assert!(!stripped.to_lowercase().contains("xyzgroup"), "{title:?} -> {stripped:?}");
        }
        // A group that appears INSIDE the title is never removed.
        let inside = "Yunchus.Vengeance.XYZGroup.2026.S01E01.720p.mkv";
        assert_eq!(strip_release_group_prefix(inside, &groups), inside);
        let inside_space = "Yunchus Vengeance XYZGroup 2026 S01E01.mkv";
        assert_eq!(strip_release_group_prefix(inside_space, &groups), inside_space);
        // Without a separator the prefix is part of a different word.
        let word = "XYZGrouped.Yunchus.Vengeance.2026.S01E01.mkv";
        assert_eq!(strip_release_group_prefix(word, &groups), word);
        // A group name longer than the title / unmatched groups are no-ops.
        let short = "XYZ";
        assert_eq!(strip_release_group_prefix(short, &groups), short);
        assert_eq!(
            strip_release_group_prefix(inside, &["SomeOtherGroup".to_string()]),
            inside
        );
    }

    #[test]
    fn release_group_prefix_peels_stacked_configured_groups_only() {
        let groups = vec!["GroupA".to_string(), "GroupB".to_string()];
        assert_eq!(
            strip_release_group_prefix("GroupA.GroupB.Yunchus.Vengeance.2026.mkv", &groups),
            "Yunchus.Vengeance.2026.mkv"
        );
        // An unconfigured prefix in front stops the peel: nothing after it is
        // touched (only the START may be stripped).
        assert_eq!(
            strip_release_group_prefix("Unknown.GroupA.Yunchus.Vengeance.2026.mkv", &groups),
            "Unknown.GroupA.Yunchus.Vengeance.2026.mkv"
        );
    }

    #[test]
    fn episode_aliases_parse_and_lookup_without_a_title_key() {
        let p = policy_from(
            r#"{
                "schema": 1,
                "revision": 42,
                "profiles": [{
                    "title": "Harry Potter",
                    "year": 2026,
                    "aliases": ["Harry Potter and the Sorcerer's Stone"],
                    "episodes": [
                        {"season": 0, "episode": 1, "media_type": "movie",
                         "aliases": ["Finding Harry: The Craft Behind the Magic"]},
                        {"season": 1, "episode": 1, "media_type": "series",
                         "aliases": ["HP S1"]}
                    ]
                }]
            }"#,
        );
        assert_eq!(p.profiles[0].episodes.len(), 2);
        let entries = p.episode_aliases_for(0, 1);
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].media_type, "movie");
        assert_eq!(
            entries[0].aliases,
            vec!["Finding Harry: The Craft Behind the Magic"]
        );
        let (year, entry) = p.episode_alias_lookup(0, 1).expect("S0E1 entry");
        assert_eq!(year, 2026);
        assert_eq!(entry.media_type, "movie");
        // Different season/episode are not overridden.
        assert!(p.episode_aliases_for(0, 2).is_empty());
        let s1 = p.episode_aliases_for(1, 1);
        assert_eq!(s1.len(), 1);
        assert_eq!(s1[0].media_type, "series");
        assert_eq!(s1[0].aliases, vec!["HP S1"]);
        // No title-key requirement: the lookup is purely per-item (season, episode).
        assert!(p.episode_alias_lookup(2, 3).is_none());
    }

    #[test]
    fn old_payload_without_episodes_still_parses() {
        let p = policy_from(
            r#"{"schema": 1, "profiles": [{"title": "Yunchu's Vengeance", "year": 2026, "aliases": ["Yunchus Vengeance"]}]}"#,
        );
        assert!(p.profiles[0].episodes.is_empty());
        assert!(p.episode_aliases_for(0, 1).is_empty());
        assert!(p.episode_alias_lookup(0, 1).is_none());
    }

    #[test]
    fn episode_entries_are_normalized_and_invalid_entries_dropped() {
        let p = policy_from(
            r#"{
                "schema": 1,
                "profiles": [{
                    "title": "Show",
                    "episodes": [
                        {"season": -1, "episode": 1, "media_type": "movie", "aliases": ["Bad Season"]},
                        {"season": 0, "episode": 0, "media_type": "movie", "aliases": ["Bad Episode"]},
                        {"season": 0, "episode": 1, "media_type": "anime", "aliases": ["Bad Type"]},
                        {"season": 0, "episode": 2, "media_type": "movie", "aliases": []},
                        {"season": 0, "episode": 3, "media_type": " Movie ", "aliases": [" Good ", "good", ""]},
                        {"season": 1, "episode": 2, "media_type": "SERIES", "aliases": ["Other"]}
                    ]
                }]
            }"#,
        );
        let episodes = &p.profiles[0].episodes;
        assert_eq!(episodes.len(), 2, "invalid episode entries must be dropped");
        assert_eq!(episodes[0].season, 0);
        assert_eq!(episodes[0].episode, 3);
        assert_eq!(episodes[0].media_type, "movie");
        assert_eq!(episodes[0].aliases, vec!["Good"]);
        assert_eq!(episodes[1].episode, 2);
        assert_eq!(episodes[1].media_type, "series");
        assert!(p.episode_aliases_for(0, 1).is_empty());
        assert!(p.episode_aliases_for(0, 2).is_empty());
    }

    #[test]
    fn oversized_episode_arrays_are_rejected() {
        let aliases: Vec<String> = (0..=MAX_ALIASES_PER_EPISODE)
            .map(|i| format!("Alias {i}"))
            .collect();
        let body = serde_json::json!({
            "schema": 1,
            "profiles": [{"title": "Show", "episodes": [
                {"season": 0, "episode": 1, "media_type": "movie", "aliases": aliases}
            ]}]
        });
        assert!(MatchPolicy::parse(body.to_string().as_bytes()).is_err());

        let episodes: Vec<serde_json::Value> = (0..=MAX_EPISODES_PER_PROFILE)
            .map(|i| {
                serde_json::json!({
                    "season": 0,
                    "episode": i + 1,
                    "media_type": "movie",
                    "aliases": ["A"]
                })
            })
            .collect();
        let body = serde_json::json!({
            "schema": 1,
            "profiles": [{"title": "Show", "episodes": episodes}]
        });
        assert!(MatchPolicy::parse(body.to_string().as_bytes()).is_err());
    }

    #[test]
    fn policy_item_key_strips_only_a_trailing_season_episode_pair() {
        assert_eq!(policy_item_key("tt13918446:0:1"), "tt13918446");
        assert_eq!(
            policy_item_key("pm:post:9000012553:0:1"),
            "pm:post:9000012553"
        );
        assert_eq!(policy_item_key("tmdb:224377:1:1"), "tmdb:224377");
        assert_eq!(policy_item_key("tvdb:433637:1:1"), "tvdb:433637");
        assert_eq!(policy_item_key("tt13918446"), "tt13918446");
        assert_eq!(policy_item_key("pm:post:9000012553"), "pm:post:9000012553");
    }

    #[test]
    fn cold_key_awaits_first_policy_but_warm_ttl_refresh_is_background() {
        // Fresh/evicted key: never serve the empty rev0 default before its
        // first policy exists (the S0E1 special must not become S01E01).
        assert_eq!(snapshot_decision(true, false), SnapshotDecision::AwaitCold);
        // After a successful load: TTL refresh is background/non-blocking and
        // the caller immediately uses last-known-good.
        assert_eq!(snapshot_decision(true, true), SnapshotDecision::Background);
        // Not due: return whatever is active (including the empty fallback
        // after a failed first fetch); no fetch is started.
        assert_eq!(snapshot_decision(false, false), SnapshotDecision::Fresh);
        assert_eq!(snapshot_decision(false, true), SnapshotDecision::Fresh);
        // A fresh PolicyState is cold; only a loaded one is warm.
        assert!(!PolicyState::new(0).has_snapshot);
        assert!(refresh_due(&PolicyState::new(0)), "a cold key is due at once");
        let mut warm = PolicyState::new(0);
        warm.has_snapshot = true;
        assert!(warm.has_snapshot);
    }
}
