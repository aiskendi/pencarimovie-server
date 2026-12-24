//! Jellyfin-compatible facade driven by the live Stremio addon manifest.
//!
//! A stock Jellyfin client can point at this server with the generated
//! username/password. The facade exposes:
//!   * Movies / TV Shows views built from the manifest's movie and series rows
//!   * Featured BoxSets mirroring every manifest catalog row
//!   * Movie / Series / Season / Episode items
//!   * PlaybackInfo MediaSources built from the live `/stream` list (already
//!     filtered and ranked by the existing addon logic)
//!   * `/Videos/{id}/stream` backed by the existing `/api/download` streamer
//!
//! It is intentionally a facade, not a full Jellyfin server: users, sessions,
//! playback progress and configuration remain Jellyfin client-side concerns.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, OnceLock};

use axum::body::Body;
use axum::http::{StatusCode, header};
use axum::response::Response;
use base64::Engine;
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};

use crate::auth::ReqCtx;
use crate::respond::{json_response, not_found_json, redirect, text_response};
use crate::storage::{now, storage_path};
use crate::AppState;

const JF_VERSION: &str = "12.4.0";
const DEFAULT_USERNAME: &str = "pencarimovie";

/* ── generated connection credentials ─────────────────────────────────────── */

#[derive(Clone, Serialize, Deserialize)]
struct Creds {
    username: String,
    password: String,
    user_id: String,
    server_id: String,
}

static CREDS: OnceLock<Mutex<Option<Creds>>> = OnceLock::new();

fn creds_path() -> std::path::PathBuf {
    storage_path("jellyfin.json")
}

fn random_bytes(n: usize) -> Vec<u8> {
    let mut buf = vec![0u8; n];
    rand::RngCore::fill_bytes(&mut rand::rng(), &mut buf);
    buf
}

fn random_hex(n: usize) -> String {
    hex::encode(random_bytes(n))
}

fn random_password() -> String {
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes(18))
}

fn new_creds() -> Creds {
    Creds {
        username: DEFAULT_USERNAME.to_string(),
        password: random_password(),
        user_id: random_hex(16),
        server_id: random_hex(16),
    }
}

/// Earlier builds generated `pencari-<6 hex>` usernames. Keep the password,
/// user id and server id when moving those installs to the readable default.
fn migrate_username(c: &mut Creds) -> bool {
    if c.username.starts_with("pencari-") {
        c.username = DEFAULT_USERNAME.to_string();
        return true;
    }
    false
}

fn save_creds(c: &Creds) {
    if let Ok(text) = serde_json::to_string_pretty(c) {
        let _ = std::fs::write(creds_path(), text);
    }
    if let Ok(mut g) = CREDS.get_or_init(|| Mutex::new(None)).lock() {
        *g = Some(c.clone());
    }
}

fn load_creds(create: bool) -> Option<Creds> {
    let slot = CREDS.get_or_init(|| Mutex::new(None));
    if let Ok(g) = slot.lock() {
        if let Some(c) = g.as_ref() {
            return Some(c.clone());
        }
    }
    if let Ok(text) = std::fs::read_to_string(creds_path()) {
        if let Ok(mut c) = serde_json::from_str::<Creds>(&text) {
            let migrated = migrate_username(&mut c);
            if migrated {
                save_creds(&c);
            }
            if let Ok(mut g) = slot.lock() {
                *g = Some(c.clone());
            }
            return Some(c);
        }
    }
    if !create {
        return None;
    }
    let c = new_creds();
    save_creds(&c);
    Some(c)
}

fn clear_creds() {
    let _ = std::fs::remove_file(creds_path());
    if let Ok(mut g) = CREDS.get_or_init(|| Mutex::new(None)).lock() {
        *g = None;
    }
    if let Ok(mut s) = sessions().lock() {
        s.clear();
    }
    let _ = std::fs::remove_file(storage_path("jellyfin_sessions.json"));
}

/* ── sessions ──────────────────────────────────────────────────────────────── */

#[derive(Clone, Serialize, Deserialize)]
struct JfSession {
    token: String,
    user_id: String,
    #[serde(default)]
    username: String,
    #[serde(default)]
    profile_code: Option<String>,
    device_id: String,
    device_name: String,
    client: String,
    version: String,
    created: i64,
}

static SESSIONS: OnceLock<Mutex<HashMap<String, JfSession>>> = OnceLock::new();

fn sessions() -> &'static Mutex<HashMap<String, JfSession>> {
    SESSIONS.get_or_init(|| {
        let mut map = std::fs::read_to_string(storage_path("jellyfin_sessions.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<HashMap<String, JfSession>>(&t).ok())
            .unwrap_or_default();
        let cutoff = now() - 30 * 24 * 3600;
        map.retain(|_, v| v.created >= cutoff);
        Mutex::new(map)
    })
}

fn save_sessions() {
    if let Ok(s) = sessions().lock() {
        if let Ok(text) = serde_json::to_string(&*s) {
            let _ = std::fs::write(storage_path("jellyfin_sessions.json"), text);
        }
    }
}

fn create_session(ctx: &ReqCtx, user_id: &str, username: &str, profile_code: Option<String>) -> JfSession {
    let auth = {
        let a = ctx.hdr("x-emby-authorization");
        if a.is_empty() { ctx.hdr("authorization") } else { a }
    };
    let auth_low = auth.to_ascii_lowercase();
    let device_id = extract_quoted(&auth, "DeviceId").unwrap_or_else(|| random_hex(8));
    let device_name = extract_quoted(&auth, "Device").unwrap_or_else(|| "Jellyfin Client".into());
    let client = extract_quoted(&auth, "Client").unwrap_or_else(|| "Jellyfin".into());
    let version = extract_quoted(&auth, "Version").unwrap_or_else(|| "10".into());
    let _ = auth_low;
    let sess = JfSession {
        token: random_hex(20),
        user_id: user_id.to_string(),
        username: username.to_string(),
        profile_code,
        device_id,
        device_name,
        client,
        version,
        created: now(),
    };
    if let Ok(mut s) = sessions().lock() {
        let cutoff = now() - 30 * 24 * 3600;
        s.retain(|_, v| v.created >= cutoff);
        if s.len() >= 128 {
            if let Some(old) = s.iter().min_by_key(|(_, v)| v.created).map(|(k, _)| k.clone()) {
                s.remove(&old);
            }
        }
        s.insert(sess.token.clone(), sess.clone());
    }
    save_sessions();
    sess
}

fn extract_quoted(header: &str, key: &str) -> Option<String> {
    let lower = header.to_ascii_lowercase();
    let key_low = format!("{}=", key.to_ascii_lowercase());
    let mut from = 0usize;
    while let Some(rel) = lower[from..].find(&key_low) {
        let start = from + rel + key_low.len();
        let rest = header[start..].trim_start();
        if let Some(stripped) = rest.strip_prefix('"') {
            if let Some(end) = stripped.find('"') {
                return Some(stripped[..end].to_string());
            }
        } else {
            let end = rest.find([',', ' ', ';']).unwrap_or(rest.len());
            if end > 0 {
                return Some(rest[..end].to_string());
            }
        }
        from = start;
    }
    None
}

fn token_from_ctx(ctx: &ReqCtx) -> String {
    for name in ["x-emby-token", "x-mediabrowser-token"] {
        let v = ctx.hdr(name);
        if !v.is_empty() {
            return v;
        }
    }
    for name in ["x-emby-authorization", "authorization"] {
        let v = ctx.hdr(name);
        if !v.is_empty() {
            if let Some(t) = extract_quoted(&v, "Token") {
                if !t.is_empty() {
                    return t;
                }
            }
        }
    }
    for key in ["api_key", "ApiKey", "apikey", "apiKey"] {
        let q = ctx.qs(key);
        if !q.is_empty() {
            return q;
        }
    }
    ctx.qs("token")
}

fn session_from_ctx(ctx: &ReqCtx) -> Option<JfSession> {
    let token = token_from_ctx(ctx);
    if token.is_empty() {
        return None;
    }
    let s = sessions().lock().ok()?;
    s.get(&token).cloned()
}

fn unauthorized() -> Response {
    json_response(401, &json!({"error": "Unauthorized"}))
}

fn require_session(ctx: &ReqCtx) -> Result<JfSession, Response> {
    session_from_ctx(ctx).ok_or_else(unauthorized)
}

/* ── deterministic ids + item index ────────────────────────────────────────── */

fn oid(parts: &[&str]) -> String {
    let input = format!("pencari-jellyfin|{}", parts.join("|"));
    crate::fileid::md5_hex(input.as_bytes())
}

#[derive(Clone, Serialize, Deserialize)]
struct Entry {
    kind: String,        // movie | series | season | episode
    source_id: String,   // Stremio item id used for /meta and /stream
    series_source: String,
    name: String,
    overview: String,
    year: String,
    genres: Vec<String>,
    poster: String,
    background: String,
    thumb: String,
    series_id: String,   // Jellyfin id for series/season/episode
    series_name: String,
    season: i32,
    episode: i32,
    released: String,
}

impl Default for Entry {
    fn default() -> Self {
        Entry {
            kind: String::new(),
            source_id: String::new(),
            series_source: String::new(),
            name: String::new(),
            overview: String::new(),
            year: String::new(),
            genres: Vec::new(),
            poster: String::new(),
            background: String::new(),
            thumb: String::new(),
            series_id: String::new(),
            series_name: String::new(),
            season: 0,
            episode: 0,
            released: String::new(),
        }
    }
}

static INDEX: OnceLock<Mutex<Option<HashMap<String, Entry>>>> = OnceLock::new();

fn index_slot() -> &'static Mutex<Option<HashMap<String, Entry>>> {
    INDEX.get_or_init(|| Mutex::new(None))
}

fn index_path() -> std::path::PathBuf {
    storage_path("jellyfin_index.json")
}

fn index_load(slot: &mut Option<HashMap<String, Entry>>) -> &mut HashMap<String, Entry> {
    if slot.is_none() {
        let map = std::fs::read_to_string(index_path())
            .ok()
            .and_then(|t| serde_json::from_str::<HashMap<String, Entry>>(&t).ok())
            .unwrap_or_default();
        *slot = Some(map);
    }
    slot.as_mut().unwrap()
}

fn index_put_many(items: Vec<(String, Entry)>) {
    if items.is_empty() {
        return;
    }
    let mut guard = match index_slot().lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    {
        let map = index_load(&mut guard);
        for (id, e) in items {
            map.insert(id, e);
        }
        if map.len() > 50_000 {
            // keep the newest-looking tail rather than growing without bound
            let mut keys: Vec<String> = map.keys().cloned().collect();
            keys.sort();
            for k in keys.into_iter().take(map.len() - 40_000) {
                map.remove(&k);
            }
        }
        if let Ok(text) = serde_json::to_string(map) {
            let _ = std::fs::write(index_path(), text);
        }
    }
}

fn normalize_id(id: &str) -> String {
    let s = id.trim().to_ascii_lowercase();
    let b = s.as_bytes();
    if b.len() == 36
        && b[8] == b'-'
        && b[13] == b'-'
        && b[18] == b'-'
        && b[23] == b'-'
        && s.chars().filter(|c| *c != '-').all(|c| c.is_ascii_hexdigit())
    {
        s.chars().filter(|c| *c != '-').collect()
    } else {
        s
    }
}

fn index_get(id: &str) -> Option<Entry> {
    let id = normalize_id(id);
    let mut guard = match index_slot().lock() {
        Ok(g) => g,
        Err(e) => e.into_inner(),
    };
    let map = index_load(&mut guard);
    map.get(&id).cloned()
}

fn user_data(_uid: &str, id: &str) -> Value {
    json!({
        "PlaybackPositionTicks": 0,
        "PlayCount": 0,
        "IsFavorite": false,
        "Played": false,
        "Key": id,
        "ItemId": id,
        "LastPlayedDate": null,
        "UnplayedItemCount": 0,
    })
}

fn item_image_tag(url: &str) -> String {
    crate::fileid::md5_hex(format!("img|{}", url).as_bytes())
}

fn first_four_digits(v: &Value, keys: &[&str]) -> String {
    for k in keys {
        let s = v
            .get(*k)
            .map(|x| {
                if let Some(s) = x.as_str() {
                    s.to_string()
                } else {
                    x.to_string()
                }
            })
            .unwrap_or_default();
        let digits: String = s.chars().filter(|c| c.is_ascii_digit()).collect();
        if digits.len() >= 4 {
            return digits[..4].to_string();
        }
    }
    String::new()
}

fn str_field(v: &Value, key: &str) -> String {
    v.get(key).and_then(|x| x.as_str()).unwrap_or("").trim().to_string()
}

fn genres_of(meta: &Value) -> Vec<String> {
    meta.get("genres")
        .and_then(|g| g.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|x| x.as_str())
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect()
        })
        .unwrap_or_default()
}

fn provider_ids(meta: &Value, source_id: &str) -> Value {
    let mut map = serde_json::Map::new();
    if let Some(imdb) = meta.get("imdb_id").and_then(|x| x.as_str()) {
        if !imdb.trim().is_empty() {
            map.insert("Imdb".into(), json!(imdb.trim()));
        }
    }
    if let Some(obj) = meta.get("providerIds").and_then(|x| x.as_object()) {
        for (k, v) in obj {
            if let Some(s) = v.as_str() {
                if !s.trim().is_empty() {
                    map.insert(k.clone(), json!(s.trim()));
                }
            }
        }
    }
    if map.is_empty() {
        if let Some(rest) = source_id.strip_prefix("tt") {
            if !rest.is_empty() && rest.chars().all(|c| c.is_ascii_digit()) {
                map.insert("Imdb".into(), json!(source_id));
            }
        }
        if let Some(rest) = source_id.strip_prefix("tmdb:") {
            if !rest.is_empty() {
                map.insert("Tmdb".into(), json!(rest));
            }
        }
    }
    Value::Object(map)
}

fn resolve_url(base: &str, raw: &str) -> String {
    let t = raw.trim();
    if t.is_empty() {
        return t.to_string();
    }
    if t.starts_with("http://") || t.starts_with("https://") {
        t.to_string()
    } else if t.starts_with('/') {
        format!("{}{}", base.trim_end_matches('/'), t)
    } else {
        t.to_string()
    }
}

/* ── request helpers / internal addon calls ────────────────────────────────── */

fn url_quote(s: &str) -> String {
    let mut out = String::new();
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => out.push(b as char),
            _ => out.push_str(&format!("%{:02X}", b)),
        }
    }
    out
}

fn internal_ctx(ctx: &ReqCtx, path: String, query: Vec<(String, String)>, addon_open: bool) -> ReqCtx {
    ReqCtx {
        method: "GET".into(),
        raw_path: path.clone(),
        path,
        query,
        headers: ctx.headers.clone(),
        cookies: ctx.cookies.clone(),
        remote: ctx.remote.clone(),
        local: ctx.local.clone(),
        base_url: ctx.base_url.clone(),
        settings: ctx.settings.clone(),
        global_settings: ctx.global_settings.clone(),
        addon_open,
        public_code: None,
        public_error: None,
        config_fp: ctx.config_fp.clone(),
    }
}

async fn body_json(resp: Response) -> (u16, Value) {
    let status = resp.status().as_u16();
    let bytes = match axum::body::to_bytes(resp.into_body(), 64 * 1024 * 1024).await {
        Ok(b) => b,
        Err(_) => return (status, Value::Null),
    };
    let v = serde_json::from_slice(&bytes).unwrap_or(Value::Null);
    (status, v)
}

async fn fetch_meta(ctx: &ReqCtx, item_type: &str, id: &str) -> Value {
    let path = format!("/meta/{}/{}.json", item_type, url_quote(id));
    let c = internal_ctx(ctx, path.clone(), Vec::new(), true);
    let (_, body) = body_json(crate::routes::handle_meta(&c, &path).await).await;
    body.get("meta").cloned().unwrap_or(Value::Null)
}

async fn fetch_streams(state: &Arc<AppState>, ctx: &ReqCtx, item_type: &str, id: &str) -> Vec<Value> {
    let path = format!("/stream/{}/{}.json", item_type, url_quote(id));
    let c = internal_ctx(ctx, path, Vec::new(), true);
    let (_, body) = body_json(crate::routes::handle_stream(state, &c, item_type, id).await).await;
    body.get("streams")
        .and_then(|s| s.as_array())
        .cloned()
        .unwrap_or_default()
}

/* ── manifest rows ─────────────────────────────────────────────────────────── */

#[derive(Clone)]
struct Row {
    jtype: String,
    cat_id: String,
    name: String,
    row_id: String,
}

fn has_required_extra(cat: &Value) -> bool {
    if let Some(arr) = cat.get("extraRequired").and_then(|x| x.as_array()) {
        if !arr.is_empty() {
            return true;
        }
    }
    if let Some(arr) = cat.get("extra").and_then(|x| x.as_array()) {
        for e in arr {
            if e.get("isRequired").and_then(|b| b.as_bool()).unwrap_or(false) {
                return true;
            }
        }
    }
    false
}

async fn manifest_rows(ctx: &ReqCtx) -> Vec<Row> {
    let c = internal_ctx(ctx, "/manifest.json".into(), Vec::new(), true);
    let doc = crate::routes::manifest(&c).await;
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    let catalogs = doc.get("catalogs").and_then(|c| c.as_array()).cloned().unwrap_or_default();
    for cat in &catalogs {
        let jtype = str_field(cat, "type");
        if jtype != "movie" && jtype != "series" {
            continue;
        }
        if has_required_extra(cat) {
            continue;
        }
        let cat_id = str_field(cat, "id");
        if cat_id.is_empty() {
            continue;
        }
        let key = format!("{}|{}", jtype, cat_id);
        if !seen.insert(key.clone()) {
            continue;
        }
        let name = str_field(cat, "name");
        let name = if name.is_empty() { cat_id.clone() } else { name };
        out.push(Row {
            row_id: oid(&["row", &key]),
            jtype,
            cat_id,
            name,
        });
    }
    out
}

fn catalog_path(row: &Row, skip: usize) -> String {
    let base = format!("/catalog/{}/{}.json", row.jtype, url_quote(&row.cat_id));
    if skip == 0 {
        base
    } else {
        format!(
            "/catalog/{}/{}/skip={}.json",
            row.jtype,
            url_quote(&row.cat_id),
            skip
        )
    }
}

async fn fetch_catalog_page(ctx: &ReqCtx, row: &Row, skip: usize) -> Vec<Value> {
    let path = catalog_path(row, skip);
    let c = internal_ctx(ctx, path.clone(), Vec::new(), true);
    let (_, body) = body_json(crate::routes::handle_catalog(&c, &path).await).await;
    body.get("metas")
        .and_then(|m| m.as_array())
        .cloned()
        .unwrap_or_default()
}

/* ── item cards ────────────────────────────────────────────────────────────── */

fn meta_to_card(ctx: &ReqCtx, meta: &Value, jtype: &str, uid: &str) -> Option<(String, Value, Entry)> {
    let source_id = str_field(meta, "id");
    if source_id.is_empty() {
        return None;
    }
    let name = {
        let n = str_field(meta, "name");
        if n.is_empty() { source_id.clone() } else { n }
    };
    let year = first_four_digits(meta, &["releaseInfo", "year", "productionYear"]);
    let overview = str_field(meta, "description");
    let genres = genres_of(meta);
    let poster = resolve_url(&ctx.base_url, &str_field(meta, "poster"));
    let background = {
        let b = str_field(meta, "background");
        if b.is_empty() { poster.clone() } else { resolve_url(&ctx.base_url, &b) }
    };
    let id = oid(&["item", &format!("{}|{}", jtype, source_id)]);
    let is_series = jtype == "series";
    let mut card = json!({
        "Name": name,
        "OriginalTitle": name,
        "ServerId": load_creds(false).map(|c| c.server_id).unwrap_or_default(),
        "Id": id,
        "Etag": id,
        "DateCreated": "1970-01-01T00:00:00.0000000Z",
        "Path": format!("/library/items/{}", id),
        "FileName": format!("{}.strm", name.replace(['/', '\\'], "_")),
        "SortName": name,
        "ForcedSortName": name,
        "Type": if is_series { "Series" } else { "Movie" },
        "MediaType": "Video",
        "IsFolder": is_series,
        "LocationType": "Remote",
        "CanDownload": false,
        "PrimaryImageAspectRatio": 0.6666666666666666,
        "ImageTags": {},
        "BackdropImageTags": [],
        "Genres": genres,
        "Overview": overview,
        "ProviderIds": provider_ids(meta, &source_id),
        "UserData": user_data(uid, &id),
    });
    if !poster.is_empty() {
        card["ImageTags"] = json!({"Primary": item_image_tag(&poster)});
    }
    if !background.is_empty() {
        card["BackdropImageTags"] = json!([item_image_tag(&background)]);
    }
    if !year.is_empty() {
        if let Ok(y) = year.parse::<i64>() {
            card["ProductionYear"] = json!(y);
        }
    }
    if is_series {
        card["ChildCount"] = json!(0);
        card["RecursiveItemCount"] = json!(0);
        card["Status"] = json!("Continuing");
    } else {
        card["Container"] = json!("strm");
        card["RunTimeTicks"] = json!(0);
    }
    let entry = Entry {
        kind: jtype.to_string(),
        source_id: source_id.clone(),
        series_source: if is_series { source_id.clone() } else { String::new() },
        name: name.clone(),
        overview: overview.clone(),
        year: year.clone(),
        genres: genres.clone(),
        poster: poster.clone(),
        background: background.clone(),
        thumb: poster.clone(),
        series_id: if is_series { id.clone() } else { String::new() },
        series_name: if is_series { name.clone() } else { String::new() },
        season: 0,
        episode: 0,
        released: String::new(),
    };
    Some((id, card, entry))
}

fn metas_to_cards(ctx: &ReqCtx, metas: &[Value], jtype: &str, uid: &str) -> Vec<Value> {
    let mut cards = Vec::new();
    let mut entries = Vec::new();
    for meta in metas {
        if let Some((id, card, entry)) = meta_to_card(ctx, meta, jtype, uid) {
            entries.push((id, entry));
            cards.push(card);
        }
    }
    index_put_many(entries);
    cards
}

fn entry_card(entry: &Entry, uid: &str) -> Value {
    let server_id = load_creds(false).map(|c| c.server_id).unwrap_or_default();
    let id = match entry.kind.as_str() {
        "movie" => oid(&["item", &format!("movie|{}", entry.source_id)]),
        "series" => oid(&["item", &format!("series|{}", entry.source_id)]),
        "season" => oid(&["season", &format!("{}|{}", entry.series_source, entry.season)]),
        "episode" => oid(&["item", &format!("episode|{}", entry.source_id)]),
        _ => String::new(),
    };
    let mut card = json!({
        "Name": entry.name,
        "OriginalTitle": entry.name,
        "ServerId": server_id,
        "Id": id,
        "Etag": id,
        "DateCreated": "1970-01-01T00:00:00.0000000Z",
        "SortName": entry.name,
        "ForcedSortName": entry.name,
        "Overview": entry.overview,
        "Genres": entry.genres,
        "LocationType": "Remote",
        "CanDownload": false,
        "PrimaryImageAspectRatio": 0.6666666666666666,
        "ImageTags": {},
        "BackdropImageTags": [],
        "UserData": user_data(uid, &id),
    });
    match entry.kind.as_str() {
        "movie" => {
            card["Type"] = json!("Movie");
            card["MediaType"] = json!("Video");
            card["IsFolder"] = json!(false);
            card["Path"] = json!(format!("/library/items/{}", id));
            card["FileName"] = json!(format!("{}.strm", entry.name.replace(['/', '\\'], "_")));
            card["Container"] = json!("strm");
            card["RunTimeTicks"] = json!(0);
        }
        "series" => {
            card["Type"] = json!("Series");
            card["MediaType"] = json!("Video");
            card["IsFolder"] = json!(true);
            card["ChildCount"] = json!(0);
            card["RecursiveItemCount"] = json!(0);
            card["Status"] = json!("Continuing");
        }
        "season" => {
            card["Type"] = json!("Season");
            card["IsFolder"] = json!(true);
            card["ParentId"] = json!(entry.series_id);
            card["SeriesId"] = json!(entry.series_id);
            card["SeriesName"] = json!(entry.series_name);
            card["IndexNumber"] = json!(entry.season);
            card["Name"] = json!(format!("Season {}", entry.season));
            card["SortName"] = json!(format!("Season {}", entry.season));
        }
        "episode" => {
            card["Type"] = json!("Episode");
            card["MediaType"] = json!("Video");
            card["IsFolder"] = json!(false);
            let season_id = oid(&["season", &format!("{}|{}", entry.series_source, entry.season)]);
            card["ParentId"] = json!(season_id);
            card["SeriesId"] = json!(entry.series_id);
            card["SeasonId"] = json!(season_id);
            card["SeriesName"] = json!(entry.series_name);
            card["SeasonName"] = json!(format!("Season {}", entry.season));
            card["IndexNumber"] = json!(entry.episode);
            card["ParentIndexNumber"] = json!(entry.season);
            card["Path"] = json!(format!("/library/items/{}", id));
            card["Container"] = json!("strm");
            card["RunTimeTicks"] = json!(0);
        }
        _ => {}
    }
    if !entry.year.is_empty() {
        if let Ok(y) = entry.year.parse::<i64>() {
            card["ProductionYear"] = json!(y);
        }
    }
    if !entry.released.is_empty() && entry.kind == "episode" {
        card["PremiereDate"] = json!(entry.released);
    }
    let primary = if entry.kind == "episode" && !entry.thumb.is_empty() {
        entry.thumb.as_str()
    } else {
        entry.poster.as_str()
    };
    if !primary.is_empty() {
        card["ImageTags"] = json!({"Primary": item_image_tag(primary)});
    }
    if !entry.background.is_empty() {
        card["BackdropImageTags"] = json!([item_image_tag(&entry.background)]);
    }
    if entry.kind == "episode" && !entry.poster.is_empty() {
        card["SeriesPrimaryImageTag"] = json!(item_image_tag(&entry.poster));
    }
    card
}

async fn detail_card(state: &Arc<AppState>, ctx: &ReqCtx, entry: &Entry, sess: &JfSession) -> Value {
    let mut card = entry_card(entry, &sess.user_id);
    if entry.kind == "movie" || entry.kind == "episode" {
        if let Some(item_id) = card.get("Id").and_then(|v| v.as_str()).map(|s| s.to_string()) {
            let sources = build_media_sources(state, ctx, &item_id, sess).await;
            if !sources.is_empty() {
                card["MediaSources"] = json!(sources);
            }
        }
    }
    if entry.kind == "movie" {
        let meta = fetch_meta(ctx, "movie", &entry.source_id).await;
        if let Some(ticks) = media_runtime_ticks(&str_field(&meta, "runtime")) {
            card["RunTimeTicks"] = json!(ticks);
        }
    }
    card
}

async fn feed_for_type(ctx: &ReqCtx, jtype: &str, uid: &str) -> Vec<Value> {
    let cache_key = format!("feed_v1|{}|{}", jtype, uid);
    if let Some(hit) = crate::cache::get("jellyfin", &cache_key) {
        if let Some(arr) = hit.as_array() {
            return arr.clone();
        }
    }
    let rows = manifest_rows(ctx).await;
    let mut jobs: Vec<(Row, ReqCtx, String)> = Vec::new();
    for row in rows.into_iter().filter(|r| r.jtype == jtype) {
        let path = catalog_path(&row, 0);
        let c = internal_ctx(ctx, path.clone(), Vec::new(), true);
        jobs.push((row, c, path));
    }
    let mut pages: Vec<Vec<Value>> = Vec::new();
    let mut it = jobs.into_iter();
    loop {
        let batch: Vec<_> = it.by_ref().take(4).collect();
        if batch.is_empty() {
            break;
        }
        let futs: Vec<_> = batch
            .into_iter()
            .map(|(_row, c, path)| async move {
                let (_, body) = body_json(crate::routes::handle_catalog(&c, &path).await).await;
                body.get("metas")
                    .and_then(|m| m.as_array())
                    .cloned()
                    .unwrap_or_default()
            })
            .collect();
        for page in futures_util::future::join_all(futs).await {
            pages.push(page);
        }
    }
    let mut seen = HashSet::new();
    let mut all_metas: Vec<Value> = Vec::new();
    for page in pages {
        for meta in page {
            let sid = str_field(&meta, "id");
            if sid.is_empty() || !seen.insert(sid) {
                continue;
            }
            all_metas.push(meta);
        }
    }
    let cards = metas_to_cards(ctx, &all_metas, jtype, uid);
    crate::cache::put("jellyfin", &cache_key, &json!(cards), 300, 1800);
    cards
}

async fn boxset_cards(ctx: &ReqCtx, uid: &str) -> Vec<Value> {
    let rows = manifest_rows(ctx).await;
    let mut out = Vec::new();
    for row in rows {
        let card = json!({
            "Name": row.name,
            "OriginalTitle": row.name,
            "ServerId": load_creds(false).map(|c| c.server_id).unwrap_or_default(),
            "Id": row.row_id,
            "Etag": row.row_id,
            "DateCreated": "1970-01-01T00:00:00.0000000Z",
            "SortName": row.name,
            "Type": "BoxSet",
            "IsFolder": true,
            "CollectionType": "boxsets",
            "LocationType": "Remote",
            "ImageTags": {},
            "BackdropImageTags": [],
            "UserData": user_data(uid, &row.row_id),
        });
        out.push(card);
    }
    out
}

async fn items_for_boxset(ctx: &ReqCtx, row: &Row, uid: &str) -> Vec<Value> {
    let metas = fetch_catalog_page(ctx, row, 0).await;
    metas_to_cards(ctx, &metas, &row.jtype, uid)
}

/* ── views / users ─────────────────────────────────────────────────────────── */

fn view_id(kind: &str) -> String {
    oid(&["view", kind])
}

fn view_card(kind: &str, name: &str, server_id: &str, uid: &str) -> Value {
    let id = view_id(kind);
    json!({
        "Name": name,
        "ServerId": server_id,
        "Id": id,
        "Etag": id,
        "DateCreated": "1970-01-01T00:00:00.0000000Z",
        "Type": "CollectionFolder",
        "IsFolder": true,
        "CollectionType": kind,
        "LocationType": "Remote",
        "ImageTags": {},
        "BackdropImageTags": [],
        "UserData": user_data(uid, &id),
    })
}

fn user_object(c: &Creds) -> Value {
    let mut user = json!({
        "Name": "PencariMovie",
        "ServerId": c.server_id,
        "Id": c.user_id,
        "HasPassword": true,
        "PrimaryImageTag": null,
        "LastLoginDate": null,
        "LastActivityDate": null,
        "Policy": {
            "IsAdministrator": false,
            "IsHidden": false,
            "IsDisabled": false,
            "EnableUserPreferenceAccess": true,
            "EnableRemoteControlOfOtherUsers": false,
            "EnableSharedDeviceControl": false,
            "EnableRemoteAccess": true,
            "EnableLiveTvManagement": false,
            "EnableLiveTvAccess": false,
            "EnableMediaPlayback": true,
            "EnableAllFolders": true,
            "EnabledFolders": [],
            "EnableAudioPlaybackTranscoding": false,
            "EnableVideoPlaybackTranscoding": false,
            "EnablePlaybackRemuxing": false,
            "ForceRemoteSourceTranscoding": false,
            "EnableContentDeletion": false,
            "EnableContentDeletionFromFolders": [],
            "EnableContentDownloading": false,
            "EnableSyncTranscoding": false,
            "EnableMediaConversion": false,
            "EnableAllDevices": true,
            "EnabledDevices": [],
            "EnableAllChannels": true,
            "EnabledChannels": [],
            "InvalidLoginAttemptCount": 0,
            "LoginAttemptsBeforeLockout": 0,
            "MaxActiveSessions": 0,
            "EnablePublicSharing": false,
            "RemoteClientBitrateLimit": 0,
            "AuthenticationProviderId": "Default",
            "PasswordResetProviderId": "Default",
            "SyncPlayAccess": "None"
        }
    });
    user["HasConfiguredPassword"] = json!(true);
    user["HasConfiguredEasyPassword"] = json!(false);
    user["EnableAutoLogin"] = json!(false);
    user["ServerName"] = json!("PencariMovie");
    user["Configuration"] = json!({
        "AudioLanguagePreference": "",
        "PlayDefaultAudioTrack": true,
        "SubtitleLanguagePreference": "",
        "DisplayMissingEpisodes": false,
        "GroupedFolders": [],
        "SubtitleMode": "Default",
        "DisplayCollectionsView": false,
        "EnableLocalPassword": false,
        "OrderedViews": [],
        "LatestItemsExcludes": [],
        "MyMediaExcludes": [],
        "HidePlayedInLatest": false,
        "RememberAudioSelections": true,
        "RememberSubtitleSelections": true,
        "EnableNextEpisodeAutoPlay": true,
        "CastReceiverId": null
    });
    user
}

fn jf_passwordless(ctx: &ReqCtx) -> bool {
    crate::config::public_mode() || crate::auth::is_local_request(ctx)
}

fn public_user_object(ctx: &ReqCtx, c: &Creds) -> Value {
    let no_password = jf_passwordless(ctx);
    json!({
        "Name": "PencariMovie",
        "ServerId": c.server_id,
        "ServerName": "PencariMovie",
        "Id": c.user_id,
        "HasPassword": !no_password,
        "HasConfiguredPassword": !no_password,
        "HasConfiguredEasyPassword": false,
        "EnableAutoLogin": no_password,
        "LastLoginDate": null,
        "LastActivityDate": null,
        "PrimaryImageTag": null,
        "Configuration": {},
        "Policy": user_object(c)["Policy"]
    })
}

fn profile_code_from_username(username: &str) -> Option<String> {
    let u = username.trim();
    let candidate = u
        .strip_prefix("pencarimovie.")
        .or_else(|| u.strip_prefix("PencariMovie."))
        .or_else(|| u.strip_prefix("pencari."))
        .unwrap_or(u);
    if candidate.is_empty() {
        return None;
    }
    if crate::public_config::decode(candidate).is_ok() {
        Some(candidate.to_string())
    } else {
        None
    }
}

fn jf_user_id_for(c: &Creds, username: &str) -> String {
    let name = username.trim();
    if name.eq_ignore_ascii_case(&c.username) || name.eq_ignore_ascii_case(DEFAULT_USERNAME) {
        c.user_id.clone()
    } else {
        oid(&["user", &name.to_ascii_lowercase()])
    }
}

fn user_object_for(c: &Creds, uid: &str, name: &str, has_password: bool) -> Value {
    let mut user = user_object(c);
    user["Id"] = json!(uid);
    user["Name"] = json!(name);
    user["HasPassword"] = json!(has_password);
    user
}

fn session_user_object(ctx: &ReqCtx, c: &Creds, sess: &JfSession) -> Value {
    let name = if sess.username.is_empty() { c.username.as_str() } else { sess.username.as_str() };
    user_object_for(c, &sess.user_id, name, !jf_passwordless(ctx))
}

fn ctx_with_session_profile(ctx: &ReqCtx, sess: &JfSession) -> ReqCtx {
    let mut out = ReqCtx {
        method: ctx.method.clone(),
        path: ctx.path.clone(),
        raw_path: ctx.raw_path.clone(),
        query: ctx.query.clone(),
        headers: ctx.headers.clone(),
        cookies: ctx.cookies.clone(),
        remote: ctx.remote.clone(),
        local: ctx.local.clone(),
        base_url: ctx.base_url.clone(),
        settings: ctx.settings.clone(),
        global_settings: ctx.global_settings.clone(),
        addon_open: ctx.addon_open,
        public_code: ctx.public_code.clone(),
        public_error: ctx.public_error.clone(),
        config_fp: ctx.config_fp.clone(),
    };
    if let Some(code) = sess.profile_code.as_deref() {
        if let Ok(cfg) = crate::public_config::decode(code) {
            let merged = crate::public_config::merge(&ctx.global_settings, &cfg);
            out.config_fp = crate::public_config::response_fingerprint(&merged);
            out.settings = Arc::new(merged);
        }
    }
    out
}

/* ── series expansion ──────────────────────────────────────────────────────── */

struct SeriesTree {
    series: Value,
    seasons: Vec<(i32, Value)>,
    episodes: Vec<(i32, Value)>,
}

async fn series_tree(ctx: &ReqCtx, entry: &Entry, uid: &str) -> SeriesTree {
    let meta = fetch_meta(ctx, "series", &entry.source_id).await;
    let series_name = {
        let n = str_field(&meta, "name");
        if n.is_empty() { entry.name.clone() } else { n }
    };
    let year = {
        let y = first_four_digits(&meta, &["releaseInfo", "year"]);
        if y.is_empty() { entry.year.clone() } else { y }
    };
    let overview = {
        let o = str_field(&meta, "description");
        if o.is_empty() { entry.overview.clone() } else { o }
    };
    let poster = {
        let p = str_field(&meta, "poster");
        if p.is_empty() { entry.poster.clone() } else { resolve_url(&ctx.base_url, &p) }
    };
    let background = {
        let b = str_field(&meta, "background");
        if b.is_empty() { poster.clone() } else { resolve_url(&ctx.base_url, &b) }
    };
    let server_id = load_creds(false).map(|c| c.server_id).unwrap_or_default();
    let series_id = oid(&["item", &format!("series|{}", entry.source_id)]);

    let videos = meta
        .get("videos")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let mut seasons_map: std::collections::BTreeMap<i32, Vec<Value>> = std::collections::BTreeMap::new();
    let mut seen_ep: HashSet<(i32, i32)> = HashSet::new();
    let mut entries: Vec<(String, Entry)> = Vec::new();
    for v in &videos {
        let season = v.get("season").and_then(|x| x.as_i64()).unwrap_or(1).max(0) as i32;
        let ep_raw = v
            .get("episode")
            .and_then(|x| x.as_i64())
            .or_else(|| v.get("number").and_then(|x| x.as_i64()))
            .unwrap_or(1);
        let ep = ep_raw.max(0) as i32;
        if !seen_ep.insert((season, ep)) {
            continue;
        }
        let vid = {
            let s = str_field(v, "id");
            if !s.is_empty() {
                s
            } else {
                format!("{}:{}:{}", entry.source_id, season, ep)
            }
        };
        let ep_name = {
            let n = str_field(v, "title");
            if !n.is_empty() {
                n
            } else {
                let n = str_field(v, "name");
                if !n.is_empty() { n } else { format!("Episode {}", ep) }
            }
        };
        let thumb = resolve_url(&ctx.base_url, &str_field(v, "thumbnail"));
        let released = str_field(v, "released");
        let season_id = oid(&["season", &format!("{}|{}", entry.source_id, season)]);
        let ep_id = oid(&["item", &format!("episode|{}", vid)]);
        let season_entry = Entry {
            kind: "season".into(),
            source_id: entry.source_id.clone(),
            series_source: entry.source_id.clone(),
            name: format!("Season {}", season),
            overview: String::new(),
            year: year.clone(),
            genres: Vec::new(),
            poster: poster.clone(),
            background: background.clone(),
            thumb: String::new(),
            series_id: series_id.clone(),
            series_name: series_name.clone(),
            season,
            episode: 0,
            released: String::new(),
        };
        entries.push((season_id.clone(), season_entry));
        let ep_entry = Entry {
            kind: "episode".into(),
            source_id: vid.clone(),
            series_source: entry.source_id.clone(),
            name: ep_name.clone(),
            overview: overview.clone(),
            year: year.clone(),
            genres: Vec::new(),
            poster: poster.clone(),
            background: background.clone(),
            thumb: thumb.clone(),
            series_id: series_id.clone(),
            series_name: series_name.clone(),
            season,
            episode: ep,
            released: released.clone(),
        };
        entries.push((ep_id.clone(), ep_entry));
        let mut ep_card = json!({
            "Name": ep_name,
            "OriginalTitle": ep_name,
            "ServerId": server_id,
            "Id": ep_id,
            "Etag": ep_id,
            "DateCreated": "1970-01-01T00:00:00.0000000Z",
            "SortName": ep_name,
            "Overview": overview,
            "LocationType": "Remote",
            "CanDownload": false,
            "ImageTags": {},
            "BackdropImageTags": [],
            "Type": "Episode",
            "MediaType": "Video",
            "IsFolder": false,
            "ParentId": season_id,
            "SeriesId": series_id,
            "SeasonId": season_id,
            "SeriesName": series_name,
            "SeasonName": format!("Season {}", season),
            "IndexNumber": ep,
            "ParentIndexNumber": season,
            "Path": format!("/library/items/{}", ep_id),
            "Container": "strm",
            "RunTimeTicks": 0,
            "UserData": user_data(uid, &ep_id),
            "SeriesPrimaryImageTag": if poster.is_empty() { Value::Null } else { json!(item_image_tag(&poster)) },
        });
        if !thumb.is_empty() {
            ep_card["ImageTags"] = json!({"Primary": item_image_tag(&thumb)});
        }
        if !released.is_empty() {
            ep_card["PremiereDate"] = json!(released);
        }
        if !year.is_empty() {
            if let Ok(y) = year.parse::<i64>() {
                ep_card["ProductionYear"] = json!(y);
            }
        }
        seasons_map.entry(season).or_default().push(ep_card);
    }
    index_put_many(entries);

    let mut seasons = Vec::new();
    let mut episodes: Vec<(i32, Value)> = Vec::new();
    let mut total_eps = 0usize;
    for (season, eps) in &seasons_map {
        let sid = oid(&["season", &format!("{}|{}", entry.source_id, season)]);
        let mut sc = json!({
            "Name": format!("Season {}", season),
            "OriginalTitle": format!("Season {}", season),
            "ServerId": server_id,
            "Id": sid,
            "Etag": sid,
            "DateCreated": "1970-01-01T00:00:00.0000000Z",
            "SortName": format!("Season {}", season),
            "Type": "Season",
            "IsFolder": true,
            "ParentId": series_id,
            "SeriesId": series_id,
            "SeriesName": series_name,
            "IndexNumber": season,
            "LocationType": "Remote",
            "CanDownload": false,
            "ImageTags": {},
            "BackdropImageTags": [],
            "UserData": user_data(uid, &sid),
            "ChildCount": eps.len(),
        });
        if !poster.is_empty() {
            sc["ImageTags"] = json!({"Primary": item_image_tag(&poster)});
        }
        if !year.is_empty() {
            if let Ok(y) = year.parse::<i64>() {
                sc["ProductionYear"] = json!(y);
            }
        }
        seasons.push((*season, sc));
        total_eps += eps.len();
        for ep in eps {
            episodes.push((*season, ep.clone()));
        }
    }

    let mut series = json!({
        "Name": series_name,
        "OriginalTitle": series_name,
        "ServerId": server_id,
        "Id": series_id,
        "Etag": series_id,
        "DateCreated": "1970-01-01T00:00:00.0000000Z",
        "SortName": series_name,
        "ForcedSortName": series_name,
        "Overview": overview,
        "Genres": if meta.get("genres").is_some() { genres_of(&meta) } else { entry.genres.clone() },
        "ProviderIds": provider_ids(&meta, &entry.source_id),
        "Type": "Series",
        "MediaType": "Video",
        "IsFolder": true,
        "LocationType": "Remote",
        "CanDownload": false,
        "ChildCount": seasons.len(),
        "RecursiveItemCount": total_eps,
        "Status": "Continuing",
        "PrimaryImageAspectRatio": 0.6666666666666666,
        "ImageTags": {},
        "BackdropImageTags": [],
        "UserData": user_data(uid, &series_id),
    });
    if !poster.is_empty() {
        series["ImageTags"] = json!({"Primary": item_image_tag(&poster)});
    }
    if !background.is_empty() {
        series["BackdropImageTags"] = json!([item_image_tag(&background)]);
    }
    if !year.is_empty() {
        if let Ok(y) = year.parse::<i64>() {
            series["ProductionYear"] = json!(y);
        }
    }
    SeriesTree { series, seasons, episodes }
}

/* ── listing / search ──────────────────────────────────────────────────────── */

fn parse_csv(s: &str) -> Vec<String> {
    s.split(',')
        .map(|x| x.trim().to_string())
        .filter(|x| !x.is_empty())
        .collect()
}

fn matches_search(card: &Value, term: &str) -> bool {
    if term.is_empty() {
        return true;
    }
    let t = term.to_lowercase();
    let mut hay = String::new();
    for k in ["Name", "OriginalTitle", "Overview"] {
        if let Some(s) = card.get(k).and_then(|v| v.as_str()) {
            hay.push_str(&s.to_lowercase());
            hay.push(' ');
        }
    }
    if let Some(arr) = card.get("Genres").and_then(|v| v.as_array()) {
        for g in arr {
            if let Some(s) = g.as_str() {
                hay.push_str(&s.to_lowercase());
                hay.push(' ');
            }
        }
    }
    hay.contains(&t)
}

fn sort_cards(cards: &mut [Value], sort_by: &str, desc: bool) {
    let key = |c: &Value| -> String {
        match sort_by.to_lowercase().as_str() {
            "productionyear" | "premieredate" => {
                let y = c.get("ProductionYear").and_then(|v| v.as_i64()).unwrap_or(0);
                let d = c.get("PremiereDate").and_then(|v| v.as_str()).unwrap_or("");
                format!("{:010}|{}", y, d)
            }
            "datecreated" => c.get("DateCreated").and_then(|v| v.as_str()).unwrap_or("").to_string(),
            "sortname" | "name" => c.get("SortName").and_then(|v| v.as_str()).unwrap_or("").to_lowercase(),
            _ => c.get("SortName").and_then(|v| v.as_str()).unwrap_or("").to_lowercase(),
        }
    };
    if sort_by.to_lowercase().starts_with("sortname") || sort_by.to_lowercase() == "name" {
        cards.sort_by(|a, b| key(a).cmp(&key(b)));
    } else {
        cards.sort_by(|a, b| {
            let ka = key(a);
            let kb = key(b);
            ka.cmp(&kb)
        });
    }
    if desc {
        cards.reverse();
    }
}

async fn collect_parent_items(
    ctx: &ReqCtx,
    uid: &str,
    parent: &str,
    recursive: bool,
    include: &[String],
    search: &str,
) -> Vec<Value> {
    let parent = normalize_id(parent);
    let movies_view = view_id("movies");
    let tv_view = view_id("tvshows");
    let feat_view = view_id("boxsets");
    let mut out: Vec<Value> = Vec::new();
    if parent.is_empty() {
        // Global search / root listing: aggregate both media types.
        let mut movies = feed_for_type(ctx, "movie", uid).await;
        let series = feed_for_type(ctx, "series", uid).await;
        movies.extend(series);
        out = movies;
    } else if parent == movies_view {
        out = feed_for_type(ctx, "movie", uid).await;
    } else if parent == tv_view {
        out = feed_for_type(ctx, "series", uid).await;
    } else if parent == feat_view {
        out = boxset_cards(ctx, uid).await;
    } else if let Some(entry) = index_get(&parent) {
        match entry.kind.as_str() {
            "series" => {
                let tree = series_tree(ctx, &entry, uid).await;
                if recursive {
                    let wants_seasons = include
                        .iter()
                        .any(|x| x.eq_ignore_ascii_case("season"));
                    let wants_episodes = include
                        .iter()
                        .any(|x| x.eq_ignore_ascii_case("episode"));
                    if wants_seasons && !wants_episodes {
                        out = tree.seasons.into_iter().map(|(_, v)| v).collect();
                    } else {
                        out = tree.episodes.into_iter().map(|(_, v)| v).collect();
                    }
                } else {
                    out = tree.seasons.into_iter().map(|(_, v)| v).collect();
                }
            }
            "season" => {
                let s_entry = Entry {
                    kind: "series".into(),
                    source_id: entry.series_source.clone(),
                    series_source: entry.series_source.clone(),
                    name: entry.series_name.clone(),
                    poster: entry.poster.clone(),
                    background: entry.background.clone(),
                    year: entry.year.clone(),
                    ..Default::default()
                };
                let tree = series_tree(ctx, &s_entry, uid).await;
                out = tree
                    .episodes
                    .into_iter()
                    .filter(|(season, _)| *season == entry.season)
                    .map(|(_, v)| v)
                    .collect();
            }
            _ => {}
        }
    } else {
        // A BoxSet row id.
        let rows = manifest_rows(ctx).await;
        if let Some(row) = rows.iter().find(|r| r.row_id == parent) {
            out = items_for_boxset(ctx, row, uid).await;
        }
    }
    if !include.is_empty() {
        let set: HashSet<String> = include.iter().map(|x| x.to_lowercase()).collect();
        out.retain(|c| {
            c.get("Type")
                .and_then(|v| v.as_str())
                .map(|t| set.contains(&t.to_lowercase()))
                .unwrap_or(false)
        });
    }
    if !search.is_empty() {
        out.retain(|c| matches_search(c, search));
    }
    out
}

fn paged(items: Vec<Value>, start: usize, limit: usize) -> (Value, usize, usize) {
    let total = items.len();
    let start = start.min(total);
    let end = if limit == 0 { total } else { (start + limit).min(total) };
    let page: Vec<Value> = items.into_iter().skip(start).take(end - start).collect();
    (json!(page), total, start)
}

/* ── images / playback ─────────────────────────────────────────────────────── */

fn image_response(entry: &Entry, image_type: &str) -> Response {
    let url = match image_type.to_lowercase().as_str() {
        "backdrop" => {
            if entry.background.is_empty() { entry.poster.as_str() } else { entry.background.as_str() }
        }
        "thumb" => {
            if !entry.thumb.is_empty() { entry.thumb.as_str() } else { entry.poster.as_str() }
        }
        _ => entry.poster.as_str(),
    };
    if url.is_empty() {
        return Response::builder()
            .status(StatusCode::NOT_FOUND)
            .body(Body::empty())
            .unwrap_or_else(|_| unauthorized());
    }
    let mut resp = redirect(url);
    resp.headers_mut().insert(
        header::CACHE_CONTROL,
        header::HeaderValue::from_static("public, max-age=3600"),
    );
    resp
}

#[derive(Clone)]
struct MediaEntry {
    url: String,
    name: String,
    added: i64,
    owner_id: String,
    display_title: String,
}

static MEDIA: OnceLock<Mutex<HashMap<String, MediaEntry>>> = OnceLock::new();
static MEDIA_OWNERS: OnceLock<Mutex<HashMap<String, String>>> = OnceLock::new();

fn media_slot() -> &'static Mutex<HashMap<String, MediaEntry>> {
    MEDIA.get_or_init(|| Mutex::new(HashMap::new()))
}

fn media_owners() -> &'static Mutex<HashMap<String, String>> {
    MEDIA_OWNERS.get_or_init(|| {
        let map = std::fs::read_to_string(storage_path("jellyfin_media_owners.json"))
            .ok()
            .and_then(|t| serde_json::from_str::<HashMap<String, String>>(&t).ok())
            .unwrap_or_default();
        Mutex::new(map)
    })
}

fn save_media_owners() {
    if let Ok(map) = media_owners().lock() {
        if let Ok(text) = serde_json::to_string(&*map) {
            let _ = std::fs::write(storage_path("jellyfin_media_owners.json"), text);
        }
    }
}

fn media_source_owner(ms_id: &str) -> Option<Entry> {
    let ms_id = normalize_id(ms_id);
    let owner = media_slot()
        .lock()
        .ok()
        .and_then(|m| m.get(&ms_id).map(|e| e.owner_id.clone()))
        .or_else(|| media_owners().lock().ok().and_then(|m| m.get(&ms_id).cloned()))?;
    if owner.is_empty() {
        None
    } else {
        index_get(&owner)
    }
}

fn has_any(hay: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| hay.contains(n))
}

fn guess_media_kind(filename: &str, name: &str, desc: &str) -> (String, String, String, Option<u32>, Option<u32>, String, u16) {
    let f = filename.to_ascii_lowercase();
    let all = format!("{} {} {}", filename, name, desc).to_ascii_lowercase();
    let ext = filename
        .rsplit_once('.')
        .map(|(_, e)| e.trim().to_ascii_lowercase())
        .filter(|e| !e.is_empty() && e.len() <= 5 && e.chars().all(|c| c.is_ascii_alphanumeric()))
        .unwrap_or_else(|| "mp4".to_string());
    let container = ext.clone();
    let video_codec = if has_any(&all, &["hevc", "x265", "h265", "h.265"]) {
        "hevc"
    } else if has_any(&all, &["av1"]) {
        "av1"
    } else if has_any(&all, &["vp9"]) {
        "vp9"
    } else {
        "h264"
    };
    let (w, h) = if has_any(&all, &["2160p", "4k", "uhd"]) {
        (Some(3840), Some(2160))
    } else if has_any(&all, &["1080p", "1080i"]) {
        (Some(1920), Some(1080))
    } else if has_any(&all, &["720p"]) {
        (Some(1280), Some(720))
    } else if has_any(&all, &["480p"]) {
        (Some(854), Some(480))
    } else {
        (None, None)
    };
    let audio_codec = if has_any(&all, &["flac"]) {
        "flac"
    } else if has_any(&all, &["eac3", "ddp", "dd+5", "dd+2"]) {
        "eac3"
    } else if has_any(&all, &["ac3", "dd5.1", "dd 5.1"]) {
        "ac3"
    } else if has_any(&all, &["opus"]) {
        "opus"
    } else {
        "aac"
    };
    let channels = if has_any(&all, &["5.1", "6ch", "6 ch", "5ch"]) { 6 } else { 2 };
    let _ = f;
    (container, video_codec.to_string(), audio_codec.to_string(), w, h, "Audio".into(), channels)
}

fn media_runtime_ticks(text: &str) -> Option<i64> {
    let bytes = text.to_ascii_lowercase().into_bytes();
    let mut i = 0usize;
    let mut secs = 0i64;
    let mut found = false;
    while i < bytes.len() {
        if !bytes[i].is_ascii_digit() {
            i += 1;
            continue;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_digit() {
            i += 1;
        }
        let n = std::str::from_utf8(&bytes[start..i])
            .ok()
            .and_then(|v| v.parse::<i64>().ok())
            .unwrap_or(0);
        while i < bytes.len() && bytes[i] == b' ' {
            i += 1;
        }
        if i < bytes.len() {
            match bytes[i] {
                b'h' => {
                    secs += n * 3600;
                    found = true;
                    i += 1;
                }
                b'm' => {
                    let next = bytes.get(i + 1).copied().unwrap_or(0);
                    if next != b'b' && next != b'i' {
                        secs += n * 60;
                        found = true;
                        i += 1;
                    }
                }
                b's' => {
                    let next = bytes.get(i + 1).copied().unwrap_or(0);
                    if next != b'b' && next != b'i' {
                        secs += n;
                        found = true;
                        i += 1;
                    }
                }
                _ => {}
            }
        }
    }
    if found && secs > 0 {
        Some(secs * 10_000_000)
    } else {
        None
    }
}

fn append_media_tag(label: &mut String, tag: &str) {
    let tag = tag.trim();
    if tag.is_empty() || tag.eq_ignore_ascii_case("unknown") || tag.eq_ignore_ascii_case("null") {
        return;
    }
    let tag_key: String = tag.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect();
    let label_key: String = label.chars().filter(|c| c.is_ascii_alphanumeric()).map(|c| c.to_ascii_lowercase()).collect();
    if !label_key.contains(&tag_key) {
        label.push_str(" · ");
        label.push_str(tag);
    }
}

fn has_media_pattern(text: &str, pattern: &str) -> bool {
    fancy_regex::Regex::new(pattern)
        .ok()
        .and_then(|r| r.is_match(text).ok())
        .unwrap_or(false)
}

fn clean_media_title(title: &str) -> String {
    let cleaned: String = title
        .chars()
        .map(|c| {
            let cp = c as u32;
            if (0x1F300..=0x1F9FF).contains(&cp)
                || (0x2600..=0x26FF).contains(&cp)
                || (0x2700..=0x27BF).contains(&cp)
            {
                ' '
            } else {
                c
            }
        })
        .collect();
    cleaned
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(|c: char| c.is_whitespace() || "._-=|\t\n\r".contains(c))
        .to_string()
}

fn media_format_size(bytes: u64) -> String {
    let units = ["B", "KB", "MB", "GB", "TB"];
    let mut output = bytes as f64;
    let mut index = 0usize;
    while output >= 1024.0 && index < units.len() - 1 {
        output /= 1024.0;
        index += 1;
    }
    if output >= 10.0 || index == 0 {
        format!("{:.0} {}", output, units[index])
    } else {
        format!("{:.1} {}", output, units[index])
    }
}

fn extract_media_badges(text: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let resolution = if has_media_pattern(text, r"(?i)\b(2160p|4k|uhd)\b") {
        "4K"
    } else if has_media_pattern(text, r"(?i)\b(1080p|fhd)\b") {
        "1080p"
    } else if has_media_pattern(text, r"(?i)\b(720p|hd)\b") {
        "720p"
    } else if has_media_pattern(text, r"(?i)\b540p\b") {
        "540p"
    } else if has_media_pattern(text, r"(?i)\b(480p|sd)\b") {
        "480p"
    } else if has_media_pattern(text, r"(?i)\b360p\b") {
        "360p"
    } else {
        ""
    };
    if !resolution.is_empty() {
        out.push(resolution.to_string());
    }
    let platform = if has_media_pattern(text, r"(?i)\b(nf|netflix)\b") {
        "NF"
    } else if has_media_pattern(text, r"(?i)\b(amzn|primevideo|prime)\b") {
        "AMZN"
    } else if has_media_pattern(text, r"(?i)\b(dsnp|disney\+?|disney)\b") {
        "DSNP"
    } else if has_media_pattern(text, r"(?i)\b(atvp|apple\s*tv\+?)\b") {
        "ATVP"
    } else if has_media_pattern(text, r"(?i)\b(hmax|hbo\s*max)\b") {
        "HMAX"
    } else if has_media_pattern(text, r"(?i)\b(zee5)\b") {
        "ZEE5"
    } else if has_media_pattern(text, r"(?i)\b(hotstar)\b") {
        "Hotstar"
    } else if has_media_pattern(text, r"(?i)\b(viki)\b") {
        "Viki"
    } else if has_media_pattern(text, r"(?i)\b(wetv)\b") {
        "WeTV"
    } else if has_media_pattern(text, r"(?i)\b(iqiyi)\b") {
        "iQIYI"
    } else if has_media_pattern(text, r"(?i)\b(starzplay)\b") {
        "StarzPlay"
    } else {
        ""
    };
    if !platform.is_empty() {
        out.push(platform.to_string());
    }
    let source = if has_media_pattern(text, r"(?i)\b(remux)\b") {
        "REMUX"
    } else if has_media_pattern(text, r"(?i)\b(bluray|blu-ray|bdrip|brrip)\b") {
        "BluRay"
    } else if has_media_pattern(text, r"(?i)\b(web-?dl|webrip|web)\b") {
        "WEB-DL"
    } else if has_media_pattern(text, r"(?i)\b(hdrip)\b") {
        "HDRip"
    } else if has_media_pattern(text, r"(?i)\b(hdtv|tvrip|pdtv)\b") {
        "HDTV"
    } else if has_media_pattern(text, r"(?i)\b(dvdrip|dvd)\b") {
        "DVDRip"
    } else if has_media_pattern(text, r"(?i)\b(hdcam|camrip|cam|telesync|ts|tc)\b") {
        "CAM"
    } else {
        ""
    };
    if !source.is_empty() {
        out.push(source.to_string());
    }
    if has_media_pattern(text, r"(?i)\b(hdr10\+|hdr10|hdr)\b") {
        out.push("HDR".to_string());
    }
    if has_media_pattern(text, r"(?i)\b(dolby\s*vision|dovi|dv)\b") {
        out.push("DV".to_string());
    }
    if has_media_pattern(text, r"(?i)\b(10bit|10-bit|hi10p?)\b") {
        out.push("10bit".to_string());
    }
    if has_media_pattern(text, r"(?i)\b(imax)\b") {
        out.push("IMAX".to_string());
    }
    let codec = if has_media_pattern(text, r"(?i)\b(hevc|x265|h\.?265)\b") {
        "HEVC"
    } else if has_media_pattern(text, r"(?i)\b(avc|x264|h\.?264)\b") {
        "H.264"
    } else if has_media_pattern(text, r"(?i)\b(av1)\b") {
        "AV1"
    } else if has_media_pattern(text, r"(?i)\b(xvid|divx)\b") {
        "XviD"
    } else {
        ""
    };
    if !codec.is_empty() {
        out.push(codec.to_string());
    }
    let audio = if has_media_pattern(text, r"(?i)\b(atmos)\b") {
        "Atmos"
    } else if has_media_pattern(text, r"(?i)\b(ddp\s*5\.1|dd\+\s*5\.1|eac3\s*5\.1)\b") {
        "DDP5.1"
    } else if has_media_pattern(text, r"(?i)\b(ddp\s*2\.0|dd\+\s*2\.0|eac3\s*2\.0)\b") {
        "DDP2.0"
    } else if has_media_pattern(text, r"(?i)\b(ddp|dd\+|eac3)\b") {
        "DDP"
    } else if has_media_pattern(text, r"(?i)\b(dd\s*5\.1|ac3\s*5\.1)\b") {
        "DD5.1"
    } else if has_media_pattern(text, r"(?i)\b(ac3|dd)\b") {
        "AC3"
    } else if has_media_pattern(text, r"(?i)\b(dts-hd\s*ma)\b") {
        "DTS-HD MA"
    } else if has_media_pattern(text, r"(?i)\b(dts-hd)\b") {
        "DTS-HD"
    } else if has_media_pattern(text, r"(?i)\b(dts)\b") {
        "DTS"
    } else if has_media_pattern(text, r"(?i)\b(truehd)\b") {
        "TrueHD"
    } else if has_media_pattern(text, r"(?i)\b(aac\s*5\.1|5\.1\s*aac)\b") {
        "AAC5.1"
    } else if has_media_pattern(text, r"(?i)\b(aac\s*2\.0|2\.0\s*aac|aac2)\b") {
        "AAC2.0"
    } else if has_media_pattern(text, r"(?i)\b(aac)\b") {
        "AAC"
    } else if has_media_pattern(text, r"(?i)\b(flac)\b") {
        "FLAC"
    } else if has_media_pattern(text, r"(?i)\b(opus)\b") {
        "Opus"
    } else {
        ""
    };
    if !audio.is_empty() {
        out.push(audio.to_string());
    }
    let edition = if has_media_pattern(text, r"(?i)\b(remastered)\b") {
        "Remastered"
    } else if has_media_pattern(text, r"(?i)\b(extended)\b") {
        "Extended"
    } else if has_media_pattern(text, r"(?i)\b(uncut)\b") {
        "Uncut"
    } else if has_media_pattern(text, r"(?i)\b(repack|proper)\b") {
        "Proper"
    } else {
        ""
    };
    if !edition.is_empty() {
        out.push(edition.to_string());
    }
    out
}

fn make_media_source(
    base_url: &str,
    token: &str,
    ms_id: &str,
    stream: &Value,
    entry: &MediaEntry,
) -> Value {
    let name = str_field(stream, "name");
    let desc = str_field(stream, "description");
    let hints = stream.get("behaviorHints").cloned().unwrap_or(Value::Null);
    let filename = {
        let f = str_field(&hints, "filename");
        if !f.is_empty() {
            f
        } else {
            desc.lines().next().unwrap_or(&entry.name).trim().to_string()
        }
    };
    let size = hints.get("videoSize").and_then(|v| v.as_u64()).unwrap_or(0);
    let (container, video_codec, audio_codec, w, h, _, channels) = guess_media_kind(&filename, &name, &desc);
    let all = format!("{} {} {}", filename, name, desc).to_ascii_lowercase();
    let video_range = if has_any(&all, &["dolby vision", "dv", "dovi"]) {
        "DOVI"
    } else if has_any(&all, &["hdr10+", "hdr10", "hdr"]) {
        "HDR10"
    } else {
        "SDR"
    };
    let bit_depth = if has_any(&all, &["10bit", "10-bit", "10 bit", "hi10"]) { 10 } else { 8 };
    let resolution = match h {
        Some(h) if h >= 2160 => "4K",
        Some(h) if h >= 1080 => "1080p",
        Some(h) if h >= 720 => "720p",
        _ => "SD",
    };
    let video_title = format!("{} {}", resolution, video_codec.to_ascii_uppercase());
    let audio_layout = match channels {
        8 => "7.1",
        6 => "5.1",
        2 => "2.0",
        _ => "",
    };
    let audio_title = if audio_layout.is_empty() {
        audio_codec.to_ascii_uppercase()
    } else {
        format!("{} {}", audio_codec.to_ascii_uppercase(), audio_layout)
    };
    let mut video = json!({
        "Type": "Video",
        "Codec": video_codec,
        "Index": 0,
        "IsDefault": true,
        "IsExternal": false,
        "IsTextSubtitleStream": false,
        "SupportsExternalStream": false,
        "VideoRangeType": video_range,
        "VideoRange": if video_range == "SDR" { "SDR" } else { "HDR" },
        "DisplayTitle": video_title,
        "BitDepth": bit_depth,
        "IsInterlaced": false,
        "IsAnamorphic": false,
        "PixelFormat": if bit_depth >= 10 { "yuv420p10le" } else { "yuv420p" },
    });
    if let (Some(w), Some(h)) = (w, h) {
        video["Width"] = json!(w);
        video["Height"] = json!(h);
    }
    let audio = json!({
        "Type": "Audio",
        "Codec": audio_codec,
        "Index": 1,
        "IsDefault": true,
        "IsExternal": false,
        "Channels": channels,
        "ChannelLayout": audio_layout,
        "Language": "und",
        "DisplayTitle": audio_title,
    });
    let direct = format!("/Videos/{}/stream?static=true&api_key={}", ms_id, token);
    let path = format!("{}{}", base_url.trim_end_matches('/'), direct);
    let clean_name = name.split_whitespace().collect::<Vec<_>>().join(" ");
    let raw_label = if clean_name.is_empty() { filename.clone() } else { clean_name };
    let mut label = if entry.display_title.is_empty() {
        raw_label
    } else {
        let stripped = raw_label.strip_prefix("PencariMovie").map(|s| s.trim()).unwrap_or(raw_label.as_str());
        if stripped.is_empty() {
            entry.display_title.clone()
        } else {
            format!("{} · {}", entry.display_title, stripped)
        }
    };
    let mut had_manifest_meta = false;
    if let Some(meta_line) = desc.lines().skip(1).find(|l| l.contains('•')) {
        for part in meta_line.split('•') {
            let token = part
                .trim()
                .trim_start_matches(|c: char| !c.is_alphanumeric())
                .trim();
            if token.is_empty() || token.eq_ignore_ascii_case("telegram") {
                continue;
            }
            append_media_tag(&mut label, token);
            had_manifest_meta = true;
        }
    }
    if let Some(h) = h {
        let res = if h >= 2160 { "4K" } else if h >= 1080 { "1080p" } else if h >= 720 { "720p" } else { "SD" };
        append_media_tag(&mut label, res);
    }
    if !had_manifest_meta {
        if let Some(bg) = hints.get("bingeGroup").and_then(|v| v.as_str()) {
            for part in bg.split('|').skip(1) {
                append_media_tag(&mut label, part);
            }
        }
    }
    append_media_tag(&mut label, &container.to_ascii_uppercase());
    append_media_tag(&mut label, &video_codec.to_ascii_uppercase());
    let file_name_label = filename.split_whitespace().collect::<Vec<_>>().join(" ");
    let clean_title = clean_media_title(&file_name_label);
    let version_name = if clean_title.is_empty() {
        label
    } else {
        let mut parts = vec![clean_title];
        let tags_text = format!("{} {} {}", filename, name, desc);
        let badges = extract_media_badges(&tags_text);
        let has_source = badges.iter().any(|b| {
            matches!(b.as_str(), "REMUX" | "BluRay" | "WEB-DL" | "HDRip" | "HDTV" | "DVDRip" | "CAM")
        });
        let has_codec = badges.iter().any(|b| matches!(b.as_str(), "HEVC" | "H.264" | "AV1" | "XviD"));
        parts.extend(badges);
        if !has_source && !has_codec && !container.is_empty() {
            parts.push(container.to_ascii_uppercase());
        }
        if size > 0 {
            parts.push(media_format_size(size));
        }
        parts.join(" · ")
    };
    let mut media = json!({
        "Name": version_name,
        "Id": ms_id,
        "Path": path,
        "Container": container,
        "Protocol": "Http",
        "Type": "Default",
        "IsRemote": true,
        "SupportsDirectPlay": true,
        "SupportsDirectStream": true,
        "SupportsTranscoding": false,
        "SupportsProbing": false,
        "HasSegments": false,
        "ETag": ms_id,
        "IsInfiniteStream": false,
        "ReadAtNativeFramerate": false,
        "IgnoreDts": false,
        "IgnoreIndex": false,
        "GenPtsInput": false,
        "RequiredHttpHeaders": {},
        "RequiresOpening": false,
        "RequiresClosing": false,
        "RequiresLooping": false,
        "DefaultAudioStreamIndex": 1,
        "DefaultSubtitleStreamIndex": -1,
        "MediaStreams": [video, audio],
        "DirectStreamUrl": direct,
    });
    if size > 0 {
        media["Size"] = json!(size);
    }
    if let Some(ticks) = media_runtime_ticks(&desc) {
        media["RunTimeTicks"] = json!(ticks);
        if size > 0 && ticks > 0 {
            media["BitRate"] = json!((size as f64 * 8.0 * 10_000_000.0 / ticks as f64) as i64);
        }
    }
    media
}

/* ── admin credentials API ─────────────────────────────────────────────────── */

async fn url_fields(ctx: &ReqCtx, port: u16) -> Value {
    let local_url = ctx.base_url.clone();
    let host = url::Url::parse(&local_url)
        .ok()
        .and_then(|u| u.host_str().map(|h| h.to_string()))
        .unwrap_or_default();
    let is_loopback = matches!(host.as_str(), "127.0.0.1" | "localhost" | "::1" | "[::1]");
    let lan_ip = crate::routes::lan_ip();
    let lan_url = if !lan_ip.is_empty() && lan_ip != "127.0.0.1" {
        format!("http://{}:{}", lan_ip, port)
    } else {
        String::new()
    };
    let ts = crate::tunnel::get_tunnel_status(port).await;
    let running = ts.get("running").and_then(|v| v.as_bool()).unwrap_or(false);
    let public_url = if running {
        let p = ts.get("public_url").and_then(|v| v.as_str()).unwrap_or("");
        if !p.is_empty() {
            p.to_string()
        } else {
            ts.get("tunnel_url").and_then(|v| v.as_str()).unwrap_or("").to_string()
        }
    } else {
        String::new()
    };
    let server_url = if is_loopback && !lan_url.is_empty() {
        lan_url.clone()
    } else {
        local_url.clone()
    };
    let mut urls = vec![json!({"label": "Local", "url": local_url})];
    if !lan_url.is_empty() && lan_url != local_url {
        urls.push(json!({"label": "LAN / Wi-Fi", "url": lan_url}));
    }
    if !public_url.is_empty() {
        urls.push(json!({"label": "Public HTTPS", "url": public_url}));
    }
    json!({
        "serverUrl": server_url,
        "localUrl": local_url,
        "lanUrl": lan_url,
        "publicUrl": public_url,
        "urls": urls,
    })
}

async fn handle_admin_api(ctx: &ReqCtx, method: &str, port: u16) -> Response {
    // Dashboard/admin only: same gate as the other privileged server APIs.
    if let Some(resp) = crate::auth::require_privileged(ctx) {
        return resp;
    }
    if method == "GET" {
        let Some(c) = load_creds(true) else {
            return json_response(500, &json!({"ok": 0, "error": "Could not create Jellyfin credentials"}));
        };
        let rows = manifest_rows(ctx).await;
        let mut names = Vec::new();
        for r in &rows {
            names.push(json!({"id": r.row_id, "name": r.name, "type": r.jtype, "catalog": r.cat_id}));
        }
        let urls = url_fields(ctx, port).await;
        let mut out = json!({
                "ok": 1,
                "username": c.username,
                "password": c.password,
                "credential": {"username": c.username, "password": c.password},
                "rows": rows.len(),
                "catalogs": names,
                "jellyfinVersion": JF_VERSION,
        });
        if let (Some(out_map), Some(url_map)) = (out.as_object_mut(), urls.as_object()) {
            for (k, v) in url_map {
                out_map.insert(k.clone(), v.clone());
            }
        }
        return json_response(200, &out);
    }
    if method == "POST" {
        let mut c = match load_creds(true) {
            Some(c) => c,
            None => return json_response(500, &json!({"ok": 0, "error": "Could not create Jellyfin credentials"})),
        };
        c.password = random_password();
        save_creds(&c);
        if let Ok(mut s) = sessions().lock() {
            s.clear();
        }
        let urls = url_fields(ctx, port).await;
        let mut out = json!({
                "ok": 1,
                "username": c.username,
                "password": c.password,
                "credential": {"username": c.username, "password": c.password},
                "rotated": true,
        });
        if let (Some(out_map), Some(url_map)) = (out.as_object_mut(), urls.as_object()) {
            for (k, v) in url_map {
                out_map.insert(k.clone(), v.clone());
            }
        }
        return json_response(200, &out);
    }
    if method == "DELETE" {
        clear_creds();
        return json_response(200, &json!({"ok": 1, "removed": true}));
    }
    json_response(405, &json!({"error": "Method not allowed"}))
}

/* ── login / system ────────────────────────────────────────────────────────── */

fn public_info(ctx: &ReqCtx, c: &Creds) -> Value {
    json!({
        "LocalAddress": ctx.base_url,
        "ServerName": "PencariMovie",
        "Version": JF_VERSION,
        "ProductName": "Jellyfin Server",
        "OperatingSystem": std::env::consts::OS,
        "OperatingSystemDisplayName": std::env::consts::OS,
        "HasUpdateAvailable": false,
        "Id": c.server_id,
        "CachePath": "",
        "StartupWizardCompleted": true,
    })
}

fn handle_login(ctx: &ReqCtx, body: &str) -> Response {
    let Some(c) = load_creds(true) else {
        return json_response(500, &json!({"error": "Credentials unavailable"}));
    };
    let input: Value = serde_json::from_str(body).unwrap_or(Value::Null);
    let mut username = input
        .get("Username")
        .or_else(|| input.get("username"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let password = input
        .get("Pw")
        .or_else(|| input.get("pw"))
        .or_else(|| input.get("Password"))
        .or_else(|| input.get("password"))
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    if username.is_empty() {
        username = c.username.clone();
    }
    if username.len() > 8192 {
        return json_response(400, &json!({"error": "Username is too long"}));
    }
    let node_public = jf_passwordless(ctx);
    let profile_code = profile_code_from_username(&username);
    if !node_public {
        let allowed_user = username.eq_ignore_ascii_case(&c.username) || profile_code.is_some();
        if !allowed_user || password != c.password {
            return json_response(401, &json!({"error": "Invalid username or password"}));
        }
    }
    let user_id = jf_user_id_for(&c, &username);
    let sess = create_session(ctx, &user_id, &username, profile_code);
    let user = user_object_for(&c, &user_id, &username, !node_public);
    let session_info = json!({
        "Id": random_hex(16),
        "UserId": user_id,
        "UserName": username,
        "DeviceId": sess.device_id,
        "DeviceName": sess.device_name,
        "Client": sess.client,
        "ApplicationVersion": sess.version,
        "ServerId": c.server_id,
        "AdditionalUsers": [],
        "LastActivityDate": "1970-01-01T00:00:00Z",
        "LastPlaybackCheckIn": "1970-01-01T00:00:00Z",
        "SupportsMediaControl": false,
        "SupportsRemoteControl": false,
        "HasCustomDeviceName": false,
        "SupportedCommands": [],
        "PlayableMediaTypes": ["Video"],
        "IsActive": true,
    });
    json_response(
        200,
        &json!({
            "AccessToken": sess.token,
            "ServerId": c.server_id,
            "SessionInfo": session_info,
            "User": user,
        }),
    )
}

async fn build_media_sources(state: &Arc<AppState>, ctx: &ReqCtx, item_id: &str, sess: &JfSession) -> Vec<Value> {
    let canonical_id = normalize_id(item_id);
    let item_id = canonical_id.as_str();
    let Some(entry) = index_get(item_id) else {
        return Vec::new();
    };
    let (item_type, source_id) = match entry.kind.as_str() {
        "movie" => ("movie", entry.source_id.clone()),
        "episode" => ("series", entry.source_id.clone()),
        _ => return Vec::new(),
    };
    let streams = fetch_streams(state, ctx, item_type, &source_id).await;
    let server = load_creds(false).map(|c| c.server_id).unwrap_or_default();
    let _ = server;
    let base_url = ctx.base_url.clone();
    let display_title = if entry.kind == "episode" && !entry.series_name.is_empty() {
        format!("{} S{:02}E{:02}", entry.series_name, entry.season, entry.episode)
    } else if entry.year.is_empty() {
        entry.name.clone()
    } else {
        format!("{} ({})", entry.name, entry.year)
    };
    let mut media_sources = Vec::new();
    let mut pending: Vec<(String, MediaEntry)> = Vec::new();
    for (idx, s) in streams.iter().enumerate() {
        let url = str_field(s, "url");
        if url.is_empty() {
            continue;
        }
        let name = str_field(s, "name");
        let filename = str_field(&s.get("behaviorHints").cloned().unwrap_or(Value::Null), "filename");
        let ms_id = oid(&["media", &format!("{}|{}|{}", item_id, idx, url)]);
        let me = MediaEntry {
            url: url.clone(),
            name: if name.is_empty() { filename.clone() } else { name.clone() },
            added: now(),
            owner_id: item_id.to_string(),
            display_title: display_title.clone(),
        };
        let ms = make_media_source(&base_url, &sess.token, &ms_id, s, &me);
        pending.push((ms_id, me));
        media_sources.push(ms);
    }
    let owner_pairs: Vec<(String, String)> = pending
        .iter()
        .map(|(id, e)| (id.clone(), e.owner_id.clone()))
        .collect();
    if !pending.is_empty() {
        if let Ok(mut m) = media_slot().lock() {
            let cutoff = now() - 6 * 3600;
            m.retain(|_, v| v.added >= cutoff);
            if m.len() > 20_000 {
                let excess = m.len() - 15_000;
                let keys: Vec<String> = m.iter().take(excess).map(|(k, _)| k.clone()).collect();
                for k in keys {
                    m.remove(&k);
                }
            }
            for (k, v) in pending {
                m.insert(k, v);
            }
        }
    }
    if !owner_pairs.is_empty() {
        if let Ok(mut owners) = media_owners().lock() {
            for (id, owner) in owner_pairs {
                owners.insert(id, owner);
            }
        }
        save_media_owners();
    }
    if entry.kind == "movie" {
        let meta = fetch_meta(ctx, "movie", &entry.source_id).await;
        if let Some(ticks) = media_runtime_ticks(&str_field(&meta, "runtime")) {
            for ms in &mut media_sources {
                if ms.get("RunTimeTicks").is_none() {
                    ms["RunTimeTicks"] = json!(ticks);
                    if let Some(size) = ms.get("Size").and_then(|v| v.as_u64()) {
                        if ticks > 0 {
                            ms["BitRate"] = json!((size as f64 * 8.0 * 10_000_000.0 / ticks as f64) as i64);
                        }
                    }
                }
            }
        }
    }
    media_sources
}

fn requested_media_source(ctx: &ReqCtx, body: &str) -> String {
    let from_query = ctx.first_param(&["MediaSourceId", "mediaSourceId", "MediaSourceID"]);
    if !from_query.is_empty() {
        return from_query;
    }
    serde_json::from_str::<Value>(body)
        .ok()
        .and_then(|v| v.get("MediaSourceId").and_then(|x| x.as_str()).map(|s| s.to_string()))
        .unwrap_or_default()
}

async fn media_sources_response(state: &Arc<AppState>, ctx: &ReqCtx, item_id: &str, sess: &JfSession, body: &str) -> Response {
    let mut media_sources = build_media_sources(state, ctx, item_id, sess).await;
    let selected = normalize_id(&requested_media_source(ctx, body));
    if !selected.is_empty() {
        if let Some(pos) = media_sources
            .iter()
            .position(|m| m.get("Id").and_then(|v| v.as_str()) == Some(selected.as_str()))
        {
            let chosen = media_sources.remove(pos);
            media_sources = vec![chosen];
        }
    }
    json_response(
        200,
        &json!({
            "MediaSources": media_sources,
            "PlaySessionId": oid(&["play", &format!("{}|{}", item_id, sess.token)]),
        }),
    )
}

async fn media_stream_response(
    state: &Arc<AppState>,
    ctx: &ReqCtx,
    ms_id: &str,
) -> Response {
    let _sess = match require_session(ctx) {
        Ok(s) => s,
        Err(r) => return r,
    };
    // Standard Jellyfin clients build `/Videos/{itemId}/stream?MediaSourceId=...`;
    // PenguPlay-style clients may use `/Videos/{mediaSourceId}/stream`. Accept
    // both, preferring the explicit MediaSourceId query parameter.
    let explicit = normalize_id(&ctx.first_param(&["MediaSourceId", "mediaSourceId"]));
    let ms_id = normalize_id(ms_id);
    let mut entry = media_slot()
        .lock()
        .ok()
        .and_then(|m| {
            if !explicit.is_empty() {
                m.get(&explicit).cloned()
            } else {
                None
            }
        })
                .or_else(|| media_slot().lock().ok().and_then(|m| m.get(ms_id.as_str()).cloned()));
    if entry.is_none() && !explicit.is_empty() && explicit != ms_id {
        entry = media_slot().lock().ok().and_then(|m| m.get(ms_id.as_str()).cloned());
    }
    let entry = match entry {
        Some(e) => e,
        None => {
            return json_response(
                404,
                &json!({"error": "MEDIA_SOURCE_NOT_FOUND", "message": "Open PlaybackInfo again to refresh the stream list."}),
            );
        }
    };
    let parsed = match url::Url::parse(&entry.url) {
        Ok(u) => u,
        Err(_) => return json_response(502, &json!({"error": "Bad internal stream URL"})),
    };
    let path = parsed.path().to_string();
    let Some(pos) = path.find("/api/download/") else {
        return json_response(502, &json!({"error": "Unsupported stream URL"}));
    };
    let download_path = path[pos..].to_string();
    let query: Vec<(String, String)> = parsed
        .query()
        .map(|q| {
            url::form_urlencoded::parse(q.as_bytes())
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect()
        })
        .unwrap_or_default();
    let dctx = ReqCtx {
        method: "GET".into(),
        raw_path: download_path.clone(),
        path: download_path,
        query,
        headers: ctx.headers.clone(),
        cookies: ctx.cookies.clone(),
        remote: ctx.remote.clone(),
        local: ctx.local.clone(),
        base_url: ctx.base_url.clone(),
        settings: ctx.settings.clone(),
        global_settings: ctx.global_settings.clone(),
        addon_open: true,
        public_code: None,
        public_error: None,
        config_fp: ctx.config_fp.clone(),
    };
    crate::download::handle_download(state, &dctx).await
}

/* ── main dispatcher ───────────────────────────────────────────────────────── */

fn segs(path: &str) -> Vec<String> {
    path.split('/')
        .filter(|s| !s.is_empty())
        .map(|s| crate::download::percent_decode(s))
        .collect()
}

fn method_not_allowed() -> Response {
    json_response(405, &json!({"error": "Method not allowed"}))
}

fn looks_jellyfin(p: &str) -> bool {
    const PREFIXES: [&str; 37] = [
        "/System", "/Users", "/UserViews", "/Items", "/Videos", "/Shows", "/Branding",
        "/DisplayPreferences", "/Sessions", "/Playlists", "/Packages", "/Plugins", "/ClientLog",
        "/Devices", "/ScheduledTasks", "/Library", "/LiveTv", "/Movies", "/MusicGenres",
        "/Audio", "/Artists", "/Albums", "/Genres", "/Persons", "/Search", "/Years",
        "/Studios", "/TvShows", "/Episode", "/Episodes", "/QuickConnect", "/Environment",
        "/Localization", "/Notifications", "/Images", "/UserData", "/Enrollment",
    ];
    PREFIXES.iter().any(|pref| {
        p == *pref || (p.len() > pref.len() && p.starts_with(pref) && p.as_bytes()[pref.len()] == b'/')
    })
}

fn jf_log(ctx: &ReqCtx, method: &str, path: &str, status: u16) {
    // Path only: never log the query string (it can carry api_key/token).
    let path_only = path.split('?').next().unwrap_or(path);
    let ua = ctx.hdr("user-agent");
    let entry = json!({
        "method": method,
        "path": path_only,
        "status": status,
        "remote": ctx.remote,
        "ua": ua.chars().take(100).collect::<String>(),
        "query": ctx
            .query
            .iter()
            .filter(|(k, _)| {
                let k = k.to_ascii_lowercase();
                !k.contains("key") && !k.contains("token") && !k.contains("password")
            })
            .map(|(k, v)| format!("{}={}", k, v))
            .collect::<Vec<_>>()
            .join("&"),
    });
    let path = storage_path("jellyfin.log");
    if let Ok(mut f) = std::fs::OpenOptions::new().create(true).append(true).open(path) {
        let line = format!("{} {}\n", now(), entry);
        let _ = std::io::Write::write_all(&mut f, line.as_bytes());
    }
    if status >= 400 {
        crate::log::stderr_log("jellyfin request", Some(&entry));
    }
}

static WEBCLIENT_EXTRACT: OnceLock<Mutex<()>> = OnceLock::new();

fn ensure_webclient() {
    let dir = storage_path("webclient");
    if dir.join("index.html").is_file() {
        return;
    }
    let guard = WEBCLIENT_EXTRACT.get_or_init(|| Mutex::new(())).lock();
    if dir.join("index.html").is_file() {
        return;
    }
    let Some(gz) = crate::assets::get("jellyfin-web.gz") else {
        return;
    };
    let mut raw = Vec::new();
    if std::io::Read::read_to_end(&mut flate2::read::GzDecoder::new(gz), &mut raw).is_err()
        || raw.len() < 8
    {
        return;
    }
    let mut mlen_bytes = [0u8; 8];
    mlen_bytes.copy_from_slice(&raw[..8]);
    let Some(meta_end) = 8usize.checked_add(u64::from_le_bytes(mlen_bytes) as usize) else {
        return;
    };
    if meta_end > raw.len() {
        return;
    }
    let entries: Vec<Value> = serde_json::from_slice(&raw[8..meta_end]).unwrap_or_default();
    let data = &raw[meta_end..];
    let _ = std::fs::create_dir_all(&dir);
    for entry in entries {
        let Some(rel) = entry.get("p").and_then(|v| v.as_str()) else {
            continue;
        };
        if rel.is_empty()
            || rel.starts_with('/')
            || rel.contains('\\')
            || rel.split('/').any(|part| part.is_empty() || part == "." || part == "..")
        {
            continue;
        }
        let off = entry.get("o").and_then(|v| v.as_u64()).unwrap_or(u64::MAX) as usize;
        let len = entry.get("n").and_then(|v| v.as_u64()).unwrap_or(u64::MAX) as usize;
        let Some(end) = off.checked_add(len) else {
            continue;
        };
        if end > data.len() {
            continue;
        }
        let target = dir.join(rel);
        if let Some(parent) = target.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::write(target, &data[off..end]);
    }
    drop(guard);
}

fn serve_web(ctx: &ReqCtx, method: &str) -> Response {
    ensure_webclient();
    let p = ctx.path.as_str();
    let rest = p.strip_prefix("/web").unwrap_or("");
    let decoded = crate::download::percent_decode(rest.trim_start_matches('/'));
    let mut parts: Vec<&str> = Vec::new();
    for part in decoded.split('/') {
        if part.is_empty() || part == "." {
            continue;
        }
        if part == ".." || part.contains('\\') || part.contains('\0') {
            return not_found_json();
        }
        parts.push(part);
    }
    let is_head = method.eq_ignore_ascii_case("HEAD");
    let mut path = storage_path("webclient");
    for part in &parts {
        path.push(part);
    }
    if path.is_dir() {
        path.push("index.html");
    }
    let (file, ctype, cache) = match std::fs::read(&path) {
        Ok(b) => {
            let ctype = crate::routes::content_type_for(&path);
            let last = parts.last().copied().unwrap_or("");
            let cache = if last.is_empty() || last == "index.html" || last == "config.json" {
                "no-cache"
            } else {
                "public, max-age=3600"
            };
            (b, ctype, cache)
        }
        Err(_) => {
            // SPA fallback for /web/ paths without a file extension.
            let has_ext = parts.last().map(|x| x.contains('.')).unwrap_or(false);
            let index = storage_path("webclient").join("index.html");
            match std::fs::read(&index) {
                Ok(b) if !has_ext => (b, "text/html; charset=utf-8", "no-cache"),
                _ => return not_found_json(),
            }
        }
    };
    let len = file.len();
    let body = if is_head { Body::empty() } else { Body::from(file) };
    Response::builder()
        .status(StatusCode::OK)
        .header(header::CONTENT_TYPE, ctype)
        .header(header::CACHE_CONTROL, cache)
        .header(header::CONTENT_LENGTH, len.to_string())
        .header("X-Content-Type-Options", "nosniff")
        .body(body)
        .unwrap_or_else(|_| not_found_json())
}

pub async fn handle(state: &Arc<AppState>, ctx: &ReqCtx, method: &str, body: &str) -> Option<Response> {
    let p = ctx.path.clone();
    let m = method.to_uppercase();
    // Jellyfin Desktop resolves a server by issuing HEAD on its root. Jellyfin
    // for Android is a WebView app and loads "/" after server discovery, so it
    // must get the web client too. Normal browser GET "/" stays the PencariMovie
    // dashboard.
    let android_webview = p == "/"
        && m == "GET"
        && {
            let ua = ctx.hdr("user-agent").to_ascii_lowercase();
            ua.contains("jellyfin")
                || (ua.contains("android")
                    && (ua.contains("; wv") || ua.contains("version/4.0")))
        };
    if p == "/" && (m == "HEAD" || android_webview) {
        ensure_webclient();
        if storage_path("webclient").join("index.html").is_file() {
            let resp = redirect("/web/index.html");
            jf_log(ctx, &m, &p, resp.status().as_u16());
            return Some(resp);
        }
    }
    if p == "/web" || p.starts_with("/web/") {
        let resp = serve_web(ctx, &m);
        jf_log(ctx, &m, &p, resp.status().as_u16());
        return Some(resp);
    }
    let session_ctx = session_from_ctx(ctx).map(|sess| ctx_with_session_profile(ctx, &sess));
    let ctx: &ReqCtx = session_ctx.as_ref().unwrap_or(ctx);
    let resp = handle_inner(state, ctx, &m, body).await;
    let status = resp.as_ref().map(|r| r.status().as_u16()).unwrap_or(404);
    let jf = p.starts_with("/api/jellyfin/") || looks_jellyfin(&p) || resp.is_some();
    let from_jf_web = ctx.hdr("referer").contains("/web/")
        || ctx.hdr("user-agent").to_ascii_lowercase().contains("jellyfin");
    if jf {
        jf_log(ctx, &m, &p, status);
        if resp.is_none() && looks_jellyfin(&p) {
            return Some(json_response(404, &json!({"error": "Not found"})));
        }
    } else if from_jf_web && !p.starts_with("/api/") {
        // Never let an unknown Jellyfin API call fall through to the
        // PencariMovie dashboard HTML: the Web client expects JSON and a
        // string body causes hard UI errors such as `U.forEach is not a function`.
        jf_log(ctx, &m, &p, 404);
        return Some(json_response(404, &json!({"error": "Not found"})));
    }
    resp
}

async fn handle_inner(state: &Arc<AppState>, ctx: &ReqCtx, method: &str, body: &str) -> Option<Response> {
    let p = ctx.path.as_str();
    let pl = p.to_ascii_lowercase();
    let m = method.to_uppercase();
    if p.starts_with("/api/jellyfin/") {
        return Some(handle_admin_api(ctx, &m, state.port).await);
    }
    let is_jf = pl.starts_with("/system")
        || pl.starts_with("/users")
        || pl.starts_with("/userviews")
        || pl.starts_with("/items")
        || pl.starts_with("/videos")
        || pl.starts_with("/shows")
        || pl.starts_with("/branding")
        || pl.starts_with("/displaypreferences")
        || pl.starts_with("/sessions")
        || pl.starts_with("/quickconnect")
        || pl.starts_with("/studios")
        || pl.starts_with("/artists")
        || pl.starts_with("/persons")
        || pl.starts_with("/syncplay")
        || pl.starts_with("/livetv")
        || pl.starts_with("/useritems");
    if !is_jf {
        return None;
    }

    if pl == "/system/ping" {
        return Some(text_response(200, "text/plain; charset=utf-8", "Jellyfin Server".into()));
    }
    if pl == "/quickconnect/enabled" && m == "GET" {
        return Some(json_response(200, &json!(false)));
    }
    if pl.starts_with("/shows/nextup") && m == "GET" {
        let sess = match require_session(ctx) {
            Ok(s) => s,
            Err(r) => return Some(r),
        };
        let series = ctx.first_param(&["seriesId", "SeriesId"]);
        let limit: usize = ctx
            .first_param(&["limit", "Limit"])
            .parse()
            .unwrap_or(10)
            .min(50);
        let mut items: Vec<Value> = Vec::new();
        if !series.is_empty() {
            if let Some(entry) = index_get(&series) {
                let tree = series_tree(ctx, &entry, &sess.user_id).await;
                if let Some((_, ep)) = tree.episodes.first() {
                    items.push(ep.clone());
                }
            }
        } else {
            for card in feed_for_type(ctx, "series", &sess.user_id).await {
                if items.len() >= limit {
                    break;
                }
                if let Some(entry) = card
                    .get("Id")
                    .and_then(|v| v.as_str())
                    .and_then(index_get)
                {
                    let tree = series_tree(ctx, &entry, &sess.user_id).await;
                    if let Some((_, ep)) = tree.episodes.first() {
                        items.push(ep.clone());
                    }
                }
            }
        }
        return Some(json_response(
            200,
            &json!({"Items": items, "TotalRecordCount": items.len(), "StartIndex": 0}),
        ));
    }
    if pl == "/branding/splashscreen" {
        return Some(crate::respond::allow_private_network(
            Response::builder()
                .status(StatusCode::NOT_FOUND)
                .body(Body::empty())
                .unwrap_or_else(|_| unauthorized()),
        ));
    }
    if pl.starts_with("/sessions/playing") && m == "POST" {
        if let Err(r) = require_session(ctx) {
            return Some(r);
        }
        return Some(crate::respond::allow_private_network(
            Response::builder()
                .status(StatusCode::NO_CONTENT)
                .body(Body::empty())
                .unwrap_or_else(|_| unauthorized()),
        ));
    }
    if pl == "/sessions/capabilities/full" && m == "POST" {
        if let Err(r) = require_session(ctx) {
            return Some(r);
        }
        return Some(crate::respond::allow_private_network(
            Response::builder()
                .status(StatusCode::NO_CONTENT)
                .body(Body::empty())
                .unwrap_or_else(|_| unauthorized()),
        ));
    }
    if pl == "/system/endpoint" && m == "GET" {
        return Some(json_response(200, &json!({"IsLocal": true, "IsInNetwork": true})));
    }
    if pl == "/studios" && m == "GET" {
        return Some(json_response(
            200,
            &json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0}),
        ));
    }
    if pl == "/sessions" && m == "GET" {
        if let Err(r) = require_session(ctx) {
            return Some(r);
        }
        return Some(json_response(200, &json!([])));
    }
    if pl == "/syncplay/list" && m == "GET" {
        if let Err(r) = require_session(ctx) {
            return Some(r);
        }
        return Some(json_response(200, &json!([])));
    }
    if pl.starts_with("/livetv/programs") && m == "GET" {
        if let Err(r) = require_session(ctx) {
            return Some(r);
        }
        return Some(json_response(
            200,
            &json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0}),
        ));
    }
    if pl.starts_with("/useritems/resume") && m == "GET" {
        if let Err(r) = require_session(ctx) {
            return Some(r);
        }
        return Some(json_response(
            200,
            &json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0}),
        ));
    }
    if (pl == "/artists" || pl == "/persons") && m == "GET" {
        if let Err(r) = require_session(ctx) {
            return Some(r);
        }
        return Some(json_response(
            200,
            &json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0}),
        ));
    }
    if pl == "/users" && m == "GET" {
        let sess = match require_session(ctx) {
            Ok(s) => s,
            Err(r) => return Some(r),
        };
        let Some(c) = load_creds(false) else {
            return Some(unauthorized());
        };
        return Some(json_response(200, &json!([session_user_object(ctx, &c, &sess)])));
    }
    if (pl == "/items/filters" || pl == "/items/filters2") && m == "GET" {
        return Some(json_response(
            200,
            &json!({
                "Genres": [],
                "Tags": [],
                "OfficialRatings": [],
                "Years": [],
                "Studios": [],
                "AudioLanguages": [],
                "SubtitleLanguages": [],
            }),
        ));
    }
    if (pl == "/items" || pl == "/items/latest" || pl == "/items/resume") && m == "GET" {
        let sess = match require_session(ctx) {
            Ok(s) => s,
            Err(r) => return Some(r),
        };
        let mut sub: Vec<String> = Vec::new();
        if pl == "/items/latest" {
            sub.push("Latest".into());
        } else if pl == "/items/resume" {
            sub.push("Resume".into());
        }
        return Some(handle_user_items(state, ctx, &m, &sess.user_id, &sub, body).await);
    }
    if pl == "/system/info/public" && m == "GET" {
        let c = load_creds(true)?;
        return Some(json_response(200, &public_info(ctx, &c)));
    }
    if pl == "/system/info" && m == "GET" {
        if let Err(r) = require_session(ctx) {
            return Some(r);
        }
        let Some(c) = load_creds(true) else {
            return Some(json_response(500, &json!({"error": "Credentials unavailable"})));
        };
        let mut info = public_info(ctx, &c);
        info["WebSocketPortNumber"] = json!(0);
        info["CompletedInstallations"] = json!([]);
        info["CanSelfRestart"] = json!(false);
        info["CanSelfUpdate"] = json!(false);
        info["CanLaunchWebBrowser"] = json!(false);
        info["HasPendingRestart"] = json!(false);
        info["IsShuttingDown"] = json!(false);
        info["SupportsLibraryMonitor"] = json!(false);
        info["EncoderLocation"] = json!("System");
        info["SystemUpdateLevel"] = json!("Release");
        info["PackageName"] = json!("");
        info["ProgramDataPath"] = json!("");
        info["WebPath"] = json!("/");
        info["ItemsByNamePath"] = json!("");
        info["LogPath"] = json!("");
        info["InternalMetadataPath"] = json!("");
        info["TranscodingTempPath"] = json!("");
        info["CastReceiverApplications"] = json!([]);
        info["SystemArchitecture"] = json!("X64");
        return Some(json_response(200, &info));
    }
    if pl == "/users/public" && m == "GET" {
        let Some(c) = load_creds(true) else {
            return Some(json_response(500, &json!({"error": "Credentials unavailable"})));
        };
        return Some(json_response(200, &json!([public_user_object(ctx, &c)])));
    }
    if pl == "/users/authenticatebyname" && m == "POST" {
        if let Some(key) = crate::ratelimit::client_key(ctx) {
            if let Err(wait) = state.limits.check_cold(&format!("jellyfin-login|{}", key), 20, 300) {
                let mut resp = json_response(
                    429,
                    &json!({"error": "Too many login attempts", "retryAfter": wait}),
                );
                if let Ok(value) = header::HeaderValue::from_str(&wait.to_string()) {
                    resp.headers_mut().insert(header::RETRY_AFTER, value);
                }
                return Some(resp);
            }
        }
        return Some(handle_login(ctx, body));
    }
    if pl.starts_with("/branding") && m == "GET" {
        return Some(json_response(
            200,
            &json!({"LoginDisclaimer": "", "CustomCss": "", "Splashscreen": false}),
        ));
    }
    if pl.starts_with("/displaypreferences") && m == "GET" {
        let client = ctx.qs("client");
        return Some(json_response(
            200,
            &json!({
                "Id": format!("usersettings_{}", client),
                "SortBy": "SortName",
                "RememberIndexing": false,
                "RememberSorting": true,
                "SortOrder": "Ascending",
                "ScrollDirection": "Horizontal",
                "PrimaryImageHeight": 250,
                "PrimaryImageWidth": 250,
                "ShowBackdrop": true,
                "ShowSidebar": false,
                "Client": client,
                "CustomPrefs": {},
            }),
        ));
    }

    let s = segs(p);
    if s.is_empty() {
        return None;
    }

    // `/UserViews` and `/Users/{uid}/Views`
    if s[0].eq_ignore_ascii_case("userViews") && m == "GET" {
        let sess = match require_session(ctx) {
            Ok(s) => s,
            Err(r) => return Some(r),
        };
        let Some(c) = load_creds(true) else {
            return Some(json_response(500, &json!({"error": "Credentials unavailable"})));
        };
        let uid = &sess.user_id;
        let items = vec![
            view_card("movies", "Movies", &c.server_id, uid),
            view_card("tvshows", "TV Shows", &c.server_id, uid),
            view_card("boxsets", "Featured", &c.server_id, uid),
        ];
        return Some(json_response(
            200,
            &json!({"Items": items, "TotalRecordCount": 3, "StartIndex": 0}),
        ));
    }

    if s[0].eq_ignore_ascii_case("users") {
        if s.len() >= 2 && s[1].eq_ignore_ascii_case("me") && m == "GET" {
            let sess = match require_session(ctx) {
                Ok(s) => s,
                Err(r) => return Some(r),
            };
            let Some(c) = load_creds(false) else {
                return Some(unauthorized());
            };
            return Some(json_response(200, &session_user_object(ctx, &c, &sess)));
        }
        if s.len() >= 2 && s[1].eq_ignore_ascii_case("configuration") && m == "GET" {
            return Some(json_response(
                200,
                &json!({"EnableCaseUnboxing": false, "MetadataCountryCode": "US", "PreferredMetadataLanguage": "en"}),
            ));
        }
        if s.len() >= 2
            && !s[1].eq_ignore_ascii_case("public")
            && !s[1].eq_ignore_ascii_case("authenticatebyname")
        {
            let uid = s[1].clone();
            let sess = match require_session(ctx) {
                Ok(s) => s,
                Err(r) => return Some(r),
            };
            if uid != sess.user_id && !uid.eq_ignore_ascii_case("me") {
                return Some(unauthorized());
            }
            // `/Users/{uid}` profile
            if s.len() == 2 && m == "GET" {
                let Some(c) = load_creds(false) else {
                    return Some(unauthorized());
                };
                return Some(json_response(200, &session_user_object(ctx, &c, &sess)));
            }
            if s.len() >= 3 && s[2].eq_ignore_ascii_case("views") && m == "GET" {
                let Some(c) = load_creds(false) else {
                    return Some(unauthorized());
                };
                let items = vec![
                    view_card("movies", "Movies", &c.server_id, &uid),
                    view_card("tvshows", "TV Shows", &c.server_id, &uid),
                    view_card("boxsets", "Featured", &c.server_id, &uid),
                ];
                return Some(json_response(
                    200,
                    &json!({"Items": items, "TotalRecordCount": 3, "StartIndex": 0}),
                ));
            }
            if s.len() >= 3 && s[2].eq_ignore_ascii_case("items") {
                return Some(
                    handle_user_items(state, ctx, &m, &uid, &s[3..], body).await,
                );
            }
            if s.len() >= 4
                && (s[2].eq_ignore_ascii_case("playeditems")
                    || s[2].eq_ignore_ascii_case("favoriteitems"))
            {
                if m == "POST" || m == "DELETE" {
                    let item_id = &s[3];
                    let mut data = user_data(&uid, item_id);
                    if s[2].eq_ignore_ascii_case("favoriteitems") {
                        data["IsFavorite"] = json!(m == "POST");
                    } else {
                        data["Played"] = json!(m == "POST");
                        if m == "POST" {
                            data["PlayCount"] = json!(1);
                        }
                    }
                    return Some(json_response(200, &data));
                }
                return Some(method_not_allowed());
            }
        }
    }

    // Direct `/Items/...`, `/Videos/...`, `/Shows/...`
    if s[0].eq_ignore_ascii_case("items")
        || s[0].eq_ignore_ascii_case("shows")
        || s[0].eq_ignore_ascii_case("videos")
    {
        match s[0].to_ascii_lowercase().as_str() {
            "items" if s.len() >= 2 => {
                let item_id = &s[1];
                let sub = &s[2..];
                if sub
                    .first()
                    .map(|x| x.eq_ignore_ascii_case("images"))
                    .unwrap_or(false)
                {
                    let image_type = sub.get(1).cloned().unwrap_or_else(|| "Primary".into());
                    if let Some(entry) = index_get(item_id) {
                        return Some(image_response(&entry, &image_type));
                    }
                    if let Some(entry) = media_source_owner(item_id) {
                        return Some(image_response(&entry, &image_type));
                    }
                    return Some(Response::builder().status(StatusCode::NOT_FOUND).body(Body::empty()).unwrap());
                }
                let sess = match require_session(ctx) {
                    Ok(s) => s,
                    Err(r) => return Some(r),
                };
                if !sub.is_empty() {
                    match sub[0].to_ascii_lowercase().as_str() {
                        "ancestors" => return Some(json_response(200, &json!([]))),
                        "similar" | "collections" | "specialfeatures" | "intros" => {
                            return Some(json_response(
                                200,
                                &json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0}),
                            ));
                        }
                        "thememedia" => {
                            let empty = json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0});
                            return Some(json_response(
                                200,
                                &json!({
                                    "ThemeVideosResult": empty,
                                    "ThemeSongsResult": empty,
                                    "ThemeSoundsResult": empty,
                                }),
                            ));
                        }
                        _ => {}
                    }
                }
                if sub
                    .first()
                    .map(|x| x.eq_ignore_ascii_case("playbackinfo"))
                    .unwrap_or(false)
                {
                    return Some(media_sources_response(state, ctx, item_id, &sess, body).await);
                }
                if sub.is_empty() {
                    if let Some(entry) = index_get(item_id) {
                        let card = detail_card(state, ctx, &entry, &sess).await;
                        return Some(json_response(200, &card));
                    }
                    if let Some(entry) = media_source_owner(item_id) {
                        let mut card = detail_card(state, ctx, &entry, &sess).await;
                        card["Id"] = json!(item_id);
                        return Some(json_response(200, &card));
                    }
                    let rows = manifest_rows(ctx).await;
                    if let Some(row) = rows.iter().find(|r| &r.row_id == item_id) {
                        let cards = boxset_cards(ctx, &sess.user_id).await;
                        if let Some(card) = cards.into_iter().find(|c| c.get("Id").and_then(|v| v.as_str()) == Some(item_id.as_str())) {
                            let _ = row;
                            return Some(json_response(200, &card));
                        }
                    }
                    if let Some(kind) = ["movies", "tvshows", "boxsets"].iter().find(|k| view_id(k) == item_id.as_str()) {
                        let Some(c) = load_creds(false) else { return Some(unauthorized()); };
                        let name = match *kind { "movies" => "Movies", "tvshows" => "TV Shows", _ => "Featured" };
                        return Some(json_response(200, &view_card(kind, name, &c.server_id, &sess.user_id)));
                    }
                    return Some(json_response(404, &json!({"error": "Item not found"})));
                }
                return Some(json_response(404, &json!({"error": "Item route not found"})));
            }
            "shows" if s.len() >= 2 => {
                let series_id = &s[1];
                let sub = s.get(2).map(|x| x.as_str()).unwrap_or("");
                let sess = match require_session(ctx) {
                    Ok(s) => s,
                    Err(r) => return Some(r),
                };
                let Some(entry) = index_get(series_id) else {
                    return Some(json_response(404, &json!({"error": "Series not found"})));
                };
                let tree = series_tree(ctx, &entry, &sess.user_id).await;
                if sub.eq_ignore_ascii_case("Seasons") {
                    let items: Vec<Value> = tree.seasons.iter().map(|(_, v)| v.clone()).collect();
                    return Some(json_response(
                        200,
                        &json!({"Items": items, "TotalRecordCount": items.len(), "StartIndex": 0}),
                    ));
                }
                if sub.eq_ignore_ascii_case("Episodes") {
                    let season_id = ctx.first_param(&["seasonId", "SeasonId"]);
                    let items: Vec<Value> = tree
                        .episodes
                        .iter()
                        .filter(|(_, ep)| {
                            season_id.is_empty()
                                || season_id == "all"
                                || ep.get("SeasonId").and_then(|v| v.as_str()) == Some(season_id.as_str())
                        })
                        .map(|(_, v)| v.clone())
                        .collect();
                    let start: usize = ctx.first_param(&["startIndex", "StartIndex"]).parse().unwrap_or(0);
                    let limit: usize = ctx.first_param(&["limit", "Limit"]).parse().unwrap_or(0);
                    let (page, total, start) = paged(items, start, limit);
                    return Some(json_response(
                        200,
                        &json!({"Items": page, "TotalRecordCount": total, "StartIndex": start}),
                    ));
                }
                if sub.is_empty() && m == "GET" {
                    return Some(json_response(200, &tree.series));
                }
                if sub.eq_ignore_ascii_case("NextUp") {
                    return Some(json_response(
                        200,
                        &json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0}),
                    ));
                }
                return Some(json_response(404, &json!({"error": "Show route not found"})));
            }
            "videos" if s.len() >= 2 => {
                let path_id = &s[1];
                let sub = s.get(2).map(|x| x.as_str()).unwrap_or("");
                let (target, is_stream) = if sub.to_ascii_lowercase().starts_with("stream") {
                    (path_id.clone(), true)
                } else if s.len() >= 4 && s[3].to_ascii_lowercase().starts_with("stream") {
                    (s[2].clone(), true)
                } else {
                    (path_id.clone(), false)
                };
                if is_stream && (m == "GET" || m == "HEAD") {
                    return Some(media_stream_response(state, ctx, &target).await);
                }
                return Some(json_response(404, &json!({"error": "Video route not found"})));
            }
            _ => {}
        }
    }
    if s[0].eq_ignore_ascii_case("Users")
        && s.len() == 4
        && s[2].eq_ignore_ascii_case("Items")
        && s.get(3).map(|x| x.eq_ignore_ascii_case("Resume")).unwrap_or(false)
    {
        return Some(json_response(
            200,
            &json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0}),
        ));
    }
    Some(json_response(404, &json!({"error": "Not found"})))
}

async fn handle_user_items(
    state: &Arc<AppState>,
    ctx: &ReqCtx,
    method: &str,
    uid: &str,
    sub: &[String],
    body: &str,
) -> Response {
    let _ = state;
    let m = method.to_uppercase();
    if sub.is_empty() || sub[0].is_empty() {
        // `/Users/{uid}/Items?ParentId=...` list/search endpoint.
        let parent = ctx.first_param(&["parentId", "ParentId"]);
        let recursive = ctx
            .first_param(&["recursive", "Recursive"])
            .eq_ignore_ascii_case("true");
        let include = parse_csv(&ctx.first_param(&["includeItemTypes", "IncludeItemTypes"]));
        let search = ctx.first_param(&["searchTerm", "SearchTerm"]);
        let sort_by = ctx.first_param(&["sortBy", "SortBy"]);
        let desc = ctx
            .first_param(&["sortOrder", "SortOrder"])
            .eq_ignore_ascii_case("descending");
        let start: usize = ctx.first_param(&["startIndex", "StartIndex"]).parse().unwrap_or(0);
        let limit: usize = ctx.first_param(&["limit", "Limit"]).parse().unwrap_or(0);
        let mut items = collect_parent_items(ctx, uid, &parent, recursive, &include, &search).await;
        let fields = ctx.first_param(&["fields", "Fields"]);
        let wants_media_sources = fields
            .split(',')
            .any(|f| f.trim().eq_ignore_ascii_case("MediaSources"));
        let ids = parse_csv(&ctx.first_param(&["ids", "Ids"]));
        if !ids.is_empty() {
            let want: HashSet<String> = ids.iter().map(|id| normalize_id(id)).collect();
            items.retain(|card| {
                card.get("Id")
                    .and_then(|v| v.as_str())
                    .map(|id| want.contains(&normalize_id(id)))
                    .unwrap_or(false)
            });
            if let Ok(sess) = require_session(ctx) {
                for id in &ids {
                    let key = normalize_id(id);
                    if items.iter().any(|card| {
                        card.get("Id")
                            .and_then(|v| v.as_str())
                            .map(|cid| normalize_id(cid) == key)
                            .unwrap_or(false)
                    }) {
                        continue;
                    }
                    if let Some(entry) = index_get(&key) {
                        items.push(if wants_media_sources {
                            detail_card(state, ctx, &entry, &sess).await
                        } else {
                            entry_card(&entry, uid)
                        });
                    }
                }
            }
        }
        if wants_media_sources && !items.is_empty() {
            if let Ok(sess) = require_session(ctx) {
                let mut detailed = Vec::with_capacity(items.len());
                for card in items {
                    if card.get("MediaSources").is_some() {
                        detailed.push(card);
                        continue;
                    }
                    let entry = card
                        .get("Id")
                        .and_then(|v| v.as_str())
                        .and_then(index_get);
                    if let Some(entry) = entry {
                        detailed.push(detail_card(state, ctx, &entry, &sess).await);
                    } else {
                        detailed.push(card);
                    }
                }
                items = detailed;
            }
        }
        if !sort_by.is_empty() {
            sort_cards(&mut items, &sort_by, desc);
        }
        let (page, total, start) = paged(items, start, limit);
        return json_response(
            200,
            &json!({"Items": page, "TotalRecordCount": total, "StartIndex": start}),
        );
    }
    if sub.is_empty() {
        return method_not_allowed();
    }
    // Latest
    if sub[0].eq_ignore_ascii_case("Latest") && m == "GET" {
        let parent = ctx.first_param(&["parentId", "ParentId"]);
        let include = parse_csv(&ctx.first_param(&["includeItemTypes", "IncludeItemTypes"]));
        let search = ctx.first_param(&["searchTerm", "SearchTerm"]);
        let mut items = if parent.is_empty() {
            let mut v = if include.iter().any(|x| x.eq_ignore_ascii_case("series"))
                && !include.iter().any(|x| x.eq_ignore_ascii_case("movie"))
            {
                feed_for_type(ctx, "series", uid).await
            } else {
                feed_for_type(ctx, "movie", uid).await
            };
            if include.iter().any(|x| x.eq_ignore_ascii_case("movie"))
                && include.iter().any(|x| x.eq_ignore_ascii_case("series"))
            {
                v.extend(feed_for_type(ctx, "series", uid).await);
            }
            v
        } else {
            collect_parent_items(ctx, uid, &parent, true, &include, &search).await
        };
        let limit: usize = ctx.first_param(&["limit", "Limit"]).parse().unwrap_or(20);
        let limit = if limit == 0 { 20 } else { limit.min(500) };
        items.truncate(limit);
        return json_response(200, &json!(items));
    }
    if sub[0].eq_ignore_ascii_case("Resume") && m == "GET" {
        return json_response(
            200,
            &json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0}),
        );
    }
    // `/Users/{uid}/Items/{itemId}[/...]`
    let item_id = &sub[0];
    if sub.len() >= 2 && sub[1].eq_ignore_ascii_case("Images") {
        let image_type = sub.get(2).cloned().unwrap_or_else(|| "Primary".into());
        if let Some(entry) = index_get(item_id) {
            return image_response(&entry, &image_type);
        }
        if let Some(entry) = media_source_owner(item_id) {
            return image_response(&entry, &image_type);
        }
        return Response::builder().status(StatusCode::NOT_FOUND).body(Body::empty()).unwrap();
    }
    if sub.len() >= 2 && sub[1].eq_ignore_ascii_case("PlaybackInfo") {
        let sess = match require_session(ctx) {
            Ok(s) => s,
            Err(r) => return r,
        };
        return media_sources_response(state, ctx, item_id, &sess, body).await;
    }
    if sub.len() >= 2 && sub[1].eq_ignore_ascii_case("Intros") && m == "GET" {
        return json_response(
            200,
            &json!({"Items": [], "TotalRecordCount": 0, "StartIndex": 0}),
        );
    }
    if sub.len() != 1 {
        return json_response(404, &json!({"error": "Item route not found"}));
    }
    // GET `/Users/{uid}/Items/{itemId}` OR list `/Users/{uid}/Items?ParentId=...`
    // The list form is handled by the caller only when `sub` is not an item id;
    // distinguish by checking the query/parent path: `/Items` (no sub) is usual.
    if let Some(entry) = index_get(item_id) {
        let sess = match require_session(ctx) {
            Ok(s) => s,
            Err(r) => return r,
        };
        let card = detail_card(state, ctx, &entry, &sess).await;
        return json_response(200, &card);
    }
    if let Some(entry) = media_source_owner(item_id) {
        let sess = match require_session(ctx) {
            Ok(s) => s,
            Err(r) => return r,
        };
        let mut card = detail_card(state, ctx, &entry, &sess).await;
        card["Id"] = json!(item_id);
        return json_response(200, &card);
    }
    if let Some(row) = manifest_rows(ctx).await.into_iter().find(|r| &r.row_id == item_id) {
        let cards = items_for_boxset(ctx, &row, uid).await;
        let _ = cards;
        let list = boxset_cards(ctx, uid).await;
        if let Some(card) = list.into_iter().find(|c| c.get("Id").and_then(|v| v.as_str()) == Some(item_id.as_str())) {
            return json_response(200, &card);
        }
    }
    if let Some(kind) = ["movies", "tvshows", "boxsets"].iter().find(|k| view_id(k) == item_id.as_str()) {
        let Some(c) = load_creds(false) else { return unauthorized(); };
        let name = match *kind { "movies" => "Movies", "tvshows" => "TV Shows", _ => "Featured" };
        return json_response(200, &view_card(kind, name, &c.server_id, uid));
    }
    json_response(404, &json!({"error": "Item not found"}))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_are_stable_32_hex_and_distinct() {
        let a = oid(&["item", "movie|pm:post:1"]);
        let b = oid(&["item", "movie|pm:post:1"]);
        let c = oid(&["item", "series|pm:post:1"]);
        assert_eq!(a, b);
        assert_ne!(a, c);
        assert_eq!(a.len(), 32);
        assert!(a.chars().all(|x| x.is_ascii_hexdigit()));
    }

    #[test]
    fn manifest_rows_need_no_required_extras() {
        assert!(!has_required_extra(&json!({"id": "top", "extraSupported": ["genre"]})));
        assert!(has_required_extra(&json!({"id": "year", "extraRequired": ["genre"]})));
        assert!(has_required_extra(&json!({"id": "search", "extra": [{"name": "search", "isRequired": true}]})));
        assert!(!has_required_extra(&json!({"id": "search", "extra": [{"name": "search", "isRequired": false}]})));
    }

    #[test]
    fn media_guess_uses_real_filename_hints() {
        let (container, video, audio, w, h, _, channels) =
            guess_media_kind("Predator.1987.1080p.BluRay.x265.HEVC.DDP.5.1.mkv", "PencariMovie 1080p", "");
        assert_eq!(container, "mkv");
        assert_eq!(video, "hevc");
        assert_eq!(audio, "eac3");
        assert_eq!((w, h), (Some(1920), Some(1080)));
        assert_eq!(channels, 6);
        let (container, video, audio, w, _, _, _) = guess_media_kind("", "1080p", "WEB-DL h264 AAC MP4");
        assert_eq!(container, "mp4");
        assert_eq!(video, "h264");
        assert_eq!(audio, "aac");
        assert_eq!(w, Some(1920));
    }

    #[test]
    fn paging_handles_edges() {
        let items: Vec<Value> = (0..5).map(|i| json!(i)).collect();
        let (page, total, start) = paged(items.clone(), 2, 2);
        assert_eq!(total, 5);
        assert_eq!(start, 2);
        assert_eq!(page, json!([2, 3]));
        let (page, total, start) = paged(items, 99, 0);
        assert_eq!(total, 5);
        assert_eq!(start, 5);
        assert_eq!(page, json!([]));
    }

    #[test]
    fn header_and_csv_helpers() {
        let h = r#"MediaBrowser Client="Jellyfin Web", Device="Chrome", DeviceId="abc", Version="10.11.0", Token="tok123""#;
        assert_eq!(extract_quoted(h, "Token").as_deref(), Some("tok123"));
        assert_eq!(extract_quoted(h, "Device").as_deref(), Some("Chrome"));
        assert_eq!(parse_csv("Movie, Series,,"), vec!["Movie", "Series"]);
    }

    #[test]
    fn default_username_is_pencarimovie_and_old_generated_names_migrate() {
        let fresh = new_creds();
        assert_eq!(fresh.username, "pencarimovie");
        let mut old = Creds {
            username: "pencari-d09851".into(),
            password: "pw".into(),
            user_id: "a".repeat(32),
            server_id: "b".repeat(32),
        };
        assert!(migrate_username(&mut old));
        assert_eq!(old.username, "pencarimovie");
        assert_eq!(old.password, "pw");
        assert!(!migrate_username(&mut old));
    }
}
