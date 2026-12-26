//! Origin-owned, editable matching policy — client side.
//!
//! `GET {wp_api_base}/client-policy` returns one versioned snapshot:
//!
//! ```json
//! {
//!   "schema": 1,
//!   "revision": 7,
//!   "release_groups": ["SomeGroup"],
//!   "profiles": [
//!     {"title": "Yunchu's Vengeance", "year": 2026, "aliases": ["Yunchus Vengeance"]}
//!   ]
//! }
//! ```
//!
//! The origin owns the editable data; this module only validates it, keeps the
//! last-known-good snapshot, and exposes PURE lookups. Nothing here reads the
//! network except [`snapshot()`] / [`refresh()`], so tests never need HTTP.
//!
//! Rules that keep the policy additive:
//!
//! * an empty policy (schema 1, revision 0, no groups, no profiles) is the
//!   fresh-install default and changes no matcher decision;
//! * a failed fetch (404, transport error, malformed JSON, bad schema) keeps
//!   the previous snapshot, so an endpoint that does not exist yet is harmless;
//! * one [`snapshot()`] per `/stream` request fixes the revision used for the
//!   response cache key and every match/search in that request (no mixing).
//!
//! The only background work is a TTL refresh (300 s) kicked off by a stream
//! request; the request itself never waits on it. Nothing is logged per
//! request: log lines are written for state transitions only (absent → active,
//! revision N → N+1, active → unavailable).

use std::sync::atomic::{AtomicBool, Ordering};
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
        }
        Ok(())
    }

    /// Trim, drop empties, dedupe (case-insensitively) and drop aliases that
    /// add nothing over the title they belong to.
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
            let title_key = title_lookup_key(title);
            let mut aliases: Vec<String> = Vec::new();
            let mut seen_aliases: std::collections::HashSet<String> =
                std::collections::HashSet::new();
            for alias in profile.aliases {
                let a = alias.trim();
                if a.is_empty() {
                    continue;
                }
                let key = title_lookup_key(a);
                if key.is_empty() || key == title_key || !seen_aliases.insert(key) {
                    continue;
                }
                aliases.push(a.to_string());
            }
            profiles.push(MatchProfile {
                title: title.to_string(),
                year: profile.year.max(0),
                aliases,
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

/* ── process snapshot (TTL refresh + last-known-good) ─────────────────────── */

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
}

fn state_cell() -> &'static Mutex<PolicyState> {
    static CELL: OnceLock<Mutex<PolicyState>> = OnceLock::new();
    CELL.get_or_init(|| {
        Mutex::new(PolicyState {
            active: Arc::new(MatchPolicy::default()),
            last_attempt: None,
            outcome: Outcome::Never,
        })
    })
}

fn lock_state() -> std::sync::MutexGuard<'static, PolicyState> {
    state_cell().lock().unwrap_or_else(|e| e.into_inner())
}

static REFRESH_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
/// One background refresh task at a time: `refresh_if_due()`'s lock + re-check
/// still coalesce concurrent attempts into a single origin fetch.
static REFRESH_SCHEDULED: AtomicBool = AtomicBool::new(false);

/// The currently active snapshot WITHOUT a refresh attempt. Cheap; used by
/// code that already holds a request snapshot or runs outside a stream request.
pub fn active() -> Arc<MatchPolicy> {
    lock_state().active.clone()
}

fn refresh_due(state: &PolicyState) -> bool {
    match state.last_attempt {
        Some(t) => t.elapsed() >= REFRESH_TTL,
        None => true,
    }
}

/// Take ONE snapshot for a request WITHOUT waiting on origin.
///
/// Returns the currently active `Arc` immediately; when the TTL elapsed it
/// only kicks off a background [`refresh_if_due()`] (single-flight through the
/// same lock + re-check). A slow or absent `/client-policy` therefore adds no
/// latency to a stream request — the next request sees the new revision. The
/// caller must use the returned `Arc` for the cache key and every decision of
/// that request; a newer revision published meanwhile only affects later
/// requests.
pub async fn snapshot() -> Arc<MatchPolicy> {
    if refresh_due(&lock_state()) && !REFRESH_SCHEDULED.swap(true, Ordering::AcqRel) {
        match tokio::runtime::Handle::try_current() {
            Ok(handle) => {
                handle.spawn(async {
                    refresh_if_due().await;
                    REFRESH_SCHEDULED.store(false, Ordering::Release);
                });
            }
            Err(_) => {
                // No Tokio runtime to host the background task: do not block;
                // the next request with a runtime will retry the refresh.
                REFRESH_SCHEDULED.store(false, Ordering::Release);
            }
        }
    }
    active()
}

/// Attempt a refresh if the TTL elapsed. Exposed for callers that only want to
/// make the snapshot current without consuming it (e.g. background warm-up).
pub async fn refresh_if_due() {
    if !refresh_due(&lock_state()) {
        return;
    }
    let _guard = REFRESH_LOCK.lock().await;
    // Re-check after waiting: another request may have refreshed while we
    // waited for the single-flight lock.
    if !refresh_due(&lock_state()) {
        return;
    }
    let fetched = fetch_remote().await;
    let now = Instant::now();
    let mut state = lock_state();
    state.last_attempt = Some(now);
    match fetched {
        FetchResult::Policy(policy) => {
            let new_revision = policy.revision;
            let previous_revision = state.active.revision;
            let was_active = state.outcome == Outcome::Active;
            state.active = Arc::new(policy);
            state.outcome = Outcome::Active;
            if !was_active || new_revision != previous_revision {
                crate::log::log(
                    "origin match policy active",
                    &serde_json::json!({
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
                        "why": label,
                        "active_revision": state.active.revision,
                    }),
                );
            }
        }
    }
}

enum FetchResult {
    Policy(MatchPolicy),
    /// `Unavailable` carries a STABLE label, e.g. "absent: HTTP 404",
    /// "invalid: schema", "timeout".
    Unavailable(String),
}

async fn fetch_remote() -> FetchResult {
    let url = format!(
        "{}/client-policy",
        crate::config::wp_api_base().trim_end_matches('/')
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
            // Expected until the origin ships the endpoint: keep the previous
            // snapshot (empty revision 0 on a fresh install) and stay quiet.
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
        // Deduped case-insensitively; the alias normalized-equal to the title
        // adds nothing and is dropped; the genuinely different one stays.
        assert_eq!(p.profiles[0].aliases, vec!["Alias"]);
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
}
