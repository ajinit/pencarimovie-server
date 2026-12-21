//! TorBox (debrid) integration.
//!
//! Telegram is the slow path: every byte of a stream comes over MTProto from a
//! bot whose download speed Telegram throttles, so a 4 GB release can take a long
//! time to start and buffers on a fast TV. A TorBox account turns the same IMDb
//! id into a CDN link that plays at line speed.
//!
//! What this module does:
//!
//! 1. **Stream rows** — for an external id (`tt…`, `tt…:S:E`, `tmdb:…`) it asks
//!    the TorBox Search API (`search-api.torbox.app`) for torrents of that
//!    title, optionally also an extra Stremio addon that answers `infoHash`
//!    rows (Torrentio, Comet, …), checks which hashes are already CACHED on
//!    TorBox (`/torrents/checkcached`) and returns them as stream rows. The rows
//!    are merged above the Telegram rows by `routes::handle_stream`.
//! 2. **Play** — a row's URL is `/torbox/play/<hash>/<season>/<episode>/<name>`
//!    on THIS server. When the player opens it, the torrent is added to the
//!    account (`/torrents/createtorrent`, instant for a cached hash), the right
//!    file is picked (the episode for a series, the largest video otherwise) and
//!    the player is redirected (302) to the TorBox CDN link
//!    (`/torrents/requestdl`). The API key never appears in a stream row.
//!
//! Configuration lives in `storage/torbox.json` (written by `/torbox`, the
//! small settings page), with environment fallbacks for container hosts:
//! `TORBOX_API_KEY`, `TORBOX_ONLY`, `TORBOX_SOURCE_ADDON`, `TORBOX_MAX_RESULTS`.
//! It is deliberately NOT part of `catalog_settings.json`, which the dashboard
//! reads back in full: the API key must never be echoed to a browser.

use std::collections::HashSet;
use std::time::Duration;

use serde_json::{json, Value};

use crate::log::log;
use crate::storage::{env, storage_path};

pub const API_BASE: &str = "https://api.torbox.app/v1/api";
pub const SEARCH_BASE: &str = "https://search-api.torbox.app";

/// How long a stream list waits for TorBox before answering without it.
pub const STREAM_WAIT: Duration = Duration::from_secs(8);
/// Per-request timeout for one TorBox API call.
const API_TIMEOUT: Duration = Duration::from_secs(7);
/// Search results per title are cached this long (seconds).
const SEARCH_TTL: i64 = 900;
/// A CDN link is reused for this long (seconds) so a re-open / seek retry does
/// not add the torrent and mint a link again.
const LINK_TTL: i64 = 1800;
/// hash -> torrent_id on this account.
const TORRENT_ID_TTL: i64 = 86_400;

const VIDEO_EXT: &[&str] = &[
    "mkv", "mp4", "avi", "m4v", "mov", "webm", "ts", "m2ts", "wmv", "flv", "mpg", "mpeg",
];

/* ── configuration ─────────────────────────────────────────────────────── */

#[derive(Clone, Debug, Default, PartialEq)]
pub struct Config {
    pub api_key: String,
    pub enabled: bool,
    /// Skip the Telegram lookup when TorBox has results (fastest list).
    pub only: bool,
    /// Also list torrents TorBox does not have cached yet (they start
    /// downloading on TorBox when played and are not instant).
    pub include_uncached: bool,
    pub max_results: usize,
    /// Optional Stremio addon base URL (or manifest URL) that answers
    /// `infoHash` stream rows, used as an extra torrent source.
    pub source_addon: String,
}

impl Config {
    pub fn active(&self) -> bool {
        self.enabled && !self.api_key.is_empty()
    }
}

fn config_path() -> std::path::PathBuf {
    storage_path("torbox.json")
}

fn read_file() -> Value {
    std::fs::read_to_string(config_path())
        .ok()
        .and_then(|t| serde_json::from_str::<Value>(&t).ok())
        .filter(|v| v.is_object())
        .unwrap_or_else(|| json!({}))
}

fn s(v: &Value, k: &str) -> String {
    v.get(k).and_then(|x| x.as_str()).unwrap_or("").trim().to_string()
}

/// Effective configuration: `storage/torbox.json` first, environment second.
pub fn config() -> Config {
    let file = read_file();
    let env_key = env("TORBOX_API_KEY").unwrap_or_default().trim().to_string();
    let api_key = {
        let k = s(&file, "api_key");
        if k.is_empty() { env_key.clone() } else { k }
    };
    let enabled = file
        .get("enabled")
        .and_then(|v| v.as_bool())
        // A key in the environment means "on" unless the page switched it off.
        .unwrap_or(!api_key.is_empty());
    let only = file
        .get("only")
        .and_then(|v| v.as_bool())
        .unwrap_or_else(|| env("TORBOX_ONLY").map(|v| crate::config::flag_value(&v)).unwrap_or(false));
    let include_uncached = file
        .get("include_uncached")
        .and_then(|v| v.as_bool())
        .unwrap_or(false);
    let max_results = file
        .get("max_results")
        .and_then(|v| v.as_u64())
        .map(|n| n as usize)
        .or_else(|| env("TORBOX_MAX_RESULTS").and_then(|v| v.trim().parse().ok()))
        .unwrap_or(15)
        .clamp(1, 50);
    let source_addon = {
        let a = s(&file, "source_addon");
        if a.is_empty() { env("TORBOX_SOURCE_ADDON").unwrap_or_default().trim().to_string() } else { a }
    };
    Config {
        api_key,
        enabled,
        only,
        include_uncached,
        max_results,
        source_addon: normalize_addon_base(&source_addon),
    }
}

/// What the settings page may see: never the key itself.
pub fn public_view() -> Value {
    let c = config();
    let file = read_file();
    let key_source = if !s(&file, "api_key").is_empty() {
        "settings"
    } else if !c.api_key.is_empty() {
        "environment"
    } else {
        "none"
    };
    json!({
        "ok": 1,
        "enabled": c.enabled,
        "configured": !c.api_key.is_empty(),
        "active": c.active(),
        "key_hint": key_hint(&c.api_key),
        "key_source": key_source,
        "only": c.only,
        "include_uncached": c.include_uncached,
        "max_results": c.max_results,
        "source_addon": c.source_addon,
    })
}

fn key_hint(key: &str) -> String {
    let n = key.chars().count();
    if n == 0 {
        return String::new();
    }
    let tail: String = key.chars().skip(n.saturating_sub(4)).collect();
    format!("••••{}", tail)
}

/// Apply a settings POST. `api_key: ""` keeps the stored key, `clear_key: true`
/// removes it. Returns the new public view, or an error string.
pub fn save(input: &Value) -> Result<Value, String> {
    let mut file = read_file();
    if input.get("clear_key").and_then(|v| v.as_bool()).unwrap_or(false) {
        if let Some(o) = file.as_object_mut() {
            o.remove("api_key");
        }
    }
    let key = s(input, "api_key");
    if !key.is_empty() {
        if key.len() > 128 || !key.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_') {
            return Err("That does not look like a TorBox API key.".into());
        }
        file["api_key"] = json!(key);
    }
    for k in ["enabled", "only", "include_uncached"] {
        if let Some(b) = input.get(k).and_then(|v| v.as_bool()) {
            file[k] = json!(b);
        }
    }
    if let Some(n) = input.get("max_results").and_then(|v| v.as_u64()) {
        file["max_results"] = json!(n.clamp(1, 50));
    }
    if let Some(a) = input.get("source_addon").and_then(|v| v.as_str()) {
        let a = a.trim();
        if !a.is_empty() && !(a.starts_with("http://") || a.starts_with("https://")) {
            return Err("The torrent source addon must be an http(s) URL.".into());
        }
        file["source_addon"] = json!(normalize_addon_base(a));
    }
    let body = serde_json::to_string_pretty(&file).map_err(|e| e.to_string())?;
    let path = config_path();
    let tmp = path.with_file_name("torbox.json.tmp");
    std::fs::write(&tmp, body).map_err(|e| format!("cannot write settings: {e}"))?;
    std::fs::rename(&tmp, &path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("cannot write settings: {e}")
    })?;
    Ok(public_view())
}

/// `https://x/abc/manifest.json` and `https://x/abc/` are the same addon.
fn normalize_addon_base(raw: &str) -> String {
    let mut u = raw.trim().to_string();
    if let Some(x) = u.strip_prefix("stremio://") {
        u = format!("https://{x}");
    }
    let u = u.trim_end_matches('/');
    let u = u.strip_suffix("/manifest.json").unwrap_or(u);
    u.trim_end_matches('/').to_string()
}

/* ── HTTP ──────────────────────────────────────────────────────────────── */

/// A reqwest error with its cause chain. `Display` alone says only "error
/// sending request for url (...)", which hides whether it was DNS, TLS, a
/// refused connection or a timeout.
fn err_chain(e: &reqwest::Error) -> String {
    let mut out = e.to_string();
    let mut src = std::error::Error::source(e);
    while let Some(s) = src {
        out.push_str(": ");
        out.push_str(&s.to_string());
        src = s.source();
    }
    out
}

async fn api_get(key: &str, url: &str, query: &[(&str, String)]) -> Result<Value, String> {
    let resp = crate::httpc::client()
        .get(url)
        .bearer_auth(key)
        .query(query)
        .timeout(API_TIMEOUT)
        .send()
        .await
        .map_err(|e| err_chain(&e))?;
    let status = resp.status().as_u16();
    let body: Value = resp.json().await.map_err(|e| format!("HTTP {status}: {e}"))?;
    if status >= 400 || body.get("success").and_then(|v| v.as_bool()) == Some(false) {
        return Err(api_error(status, &body));
    }
    Ok(body)
}

fn api_error(status: u16, body: &Value) -> String {
    let detail = s(body, "detail");
    let err = s(body, "error");
    match (err.is_empty(), detail.is_empty()) {
        (false, false) => format!("{err}: {detail}"),
        (false, true) => err,
        (true, false) => detail,
        _ => format!("HTTP {status}"),
    }
}

/// Verify a key (`/user/me`). Used by the settings page's Test button.
pub async fn test_key(key: &str) -> Value {
    if key.is_empty() {
        return json!({"ok": 0, "error": "No TorBox API key is set."});
    }
    match api_get(key, &format!("{API_BASE}/user/me"), &[]).await {
        Ok(body) => {
            let d = body.get("data").cloned().unwrap_or(Value::Null);
            json!({
                "ok": 1,
                "email": s(&d, "email"),
                "plan": d.get("plan").cloned().unwrap_or(Value::Null),
                "premium_expires_at": d.get("premium_expires_at").cloned().unwrap_or(Value::Null),
            })
        }
        Err(e) => json!({"ok": 0, "error": e}),
    }
}

/* ── stream rows ───────────────────────────────────────────────────────── */

/// A Stremio id this module can search: the search id (`imdb:tt…` /
/// `tmdb:…`), and the season/episode (0 for a movie).
#[derive(Clone, Debug, PartialEq)]
pub struct Target {
    pub search_id: String,
    pub stremio_id: String,
    pub season: i32,
    pub episode: i32,
}

pub fn parse_id(item_type: &str, item_id: &str) -> Option<Target> {
    let parts: Vec<&str> = item_id.split(':').collect();
    let (search_id, rest) = if parts[0].starts_with("tt")
        && parts[0].len() > 2
        && parts[0][2..].chars().all(|c| c.is_ascii_digit())
    {
        (format!("imdb:{}", parts[0]), &parts[1..])
    } else if parts[0] == "tmdb" && parts.len() >= 2 && parts[1].chars().all(|c| c.is_ascii_digit()) {
        (format!("tmdb:{}", parts[1]), &parts[2..])
    } else {
        return None;
    };
    let (season, episode) = match rest {
        [s, e, ..] => (s.parse().ok()?, e.parse().ok()?),
        _ => (0, 0),
    };
    if item_type == "series" && (season == 0 && episode == 0) {
        // A series id without an episode cannot pick a file.
        return None;
    }
    Some(Target {
        search_id,
        stremio_id: item_id.to_string(),
        season,
        episode,
    })
}

#[derive(Clone, Debug, Default)]
struct Candidate {
    hash: String,
    title: String,
    size: u64,
    seeders: i64,
    cached: Option<bool>,
    /// A file name the source pointed at (Torrentio's `behaviorHints.filename`).
    file_hint: String,
}

fn hash_from_magnet(m: &str) -> String {
    let lower = m.to_ascii_lowercase();
    lower
        .split("xt=urn:btih:")
        .nth(1)
        .map(|r| r.split('&').next().unwrap_or("").to_string())
        .unwrap_or_default()
}

fn valid_hash(h: &str) -> bool {
    h.len() == 40 && h.chars().all(|c| c.is_ascii_hexdigit())
}

fn num(v: &Value, keys: &[&str]) -> i64 {
    for k in keys {
        if let Some(n) = v.get(*k).and_then(|x| x.as_i64().or_else(|| x.as_f64().map(|f| f as i64))) {
            return n;
        }
        if let Some(n) = v.get(*k).and_then(|x| x.as_str()).and_then(|x| x.parse::<i64>().ok()) {
            return n;
        }
    }
    0
}

/// TorBox Search API (`/torrents/<id>`). The answer is read tolerantly: the
/// list may sit at `data.torrents` or be `data` itself.
async fn search_torbox(key: &str, t: &Target) -> Result<Vec<Candidate>, String> {
    let mut q: Vec<(&str, String)> = vec![
        ("metadata", "false".into()),
        ("check_cache", "true".into()),
        ("check_owned", "false".into()),
        ("search_user_engines", "false".into()),
    ];
    if t.season > 0 || t.episode > 0 {
        q.push(("season", t.season.to_string()));
        q.push(("episode", t.episode.to_string()));
    }
    let body = api_get(key, &format!("{SEARCH_BASE}/torrents/{}", t.search_id), &q).await?;
    let data = body.get("data").cloned().unwrap_or(Value::Null);
    let list = data
        .get("torrents")
        .and_then(|v| v.as_array())
        .cloned()
        .or_else(|| data.as_array().cloned())
        .unwrap_or_default();
    Ok(list
        .iter()
        .filter_map(|row| {
            let mut hash = s(row, "hash").to_ascii_lowercase();
            if !valid_hash(&hash) {
                hash = hash_from_magnet(&s(row, "magnet"));
            }
            if !valid_hash(&hash) {
                return None;
            }
            let title = [s(row, "raw_title"), s(row, "title"), s(row, "name")]
                .into_iter()
                .find(|x| !x.is_empty())
                .unwrap_or_else(|| hash.clone());
            Some(Candidate {
                hash,
                title,
                size: num(row, &["size"]).max(0) as u64,
                seeders: num(row, &["last_known_seeders", "seeders", "seeds"]),
                cached: row.get("cached").and_then(|v| v.as_bool()),
                file_hint: String::new(),
            })
        })
        .collect())
}

/// An extra Stremio addon whose stream rows carry `infoHash` (Torrentio and
/// friends). Only the hash, title and size are used.
async fn search_addon(base: &str, item_type: &str, item_id: &str) -> Result<Vec<Candidate>, String> {
    let url = format!(
        "{}/stream/{}/{}.json",
        base,
        item_type,
        url::form_urlencoded::byte_serialize(item_id.as_bytes()).collect::<String>()
    );
    let resp = crate::httpc::client()
        .get(&url)
        .timeout(API_TIMEOUT)
        .send()
        .await
        .map_err(|e| err_chain(&e))?;
    let body: Value = resp.json().await.map_err(|e| e.to_string())?;
    let rows = body.get("streams").and_then(|v| v.as_array()).cloned().unwrap_or_default();
    Ok(rows
        .iter()
        .filter_map(|row| {
            let hash = s(row, "infoHash").to_ascii_lowercase();
            if !valid_hash(&hash) {
                return None;
            }
            let text = [s(row, "title"), s(row, "description")]
                .into_iter()
                .find(|x| !x.is_empty())
                .unwrap_or_default();
            let hint = row
                .get("behaviorHints")
                .map(|b| s(b, "filename"))
                .unwrap_or_default();
            let title = text.lines().next().unwrap_or("").trim().to_string();
            let title = if !hint.is_empty() { hint.clone() } else if title.is_empty() { hash.clone() } else { title };
            let size = row
                .get("behaviorHints")
                .map(|b| num(b, &["videoSize"]))
                .unwrap_or(0)
                .max(0) as u64;
            let seeders = text
                .split('👤')
                .nth(1)
                .and_then(|r| r.trim().split_whitespace().next())
                .and_then(|n| n.parse().ok())
                .unwrap_or(0);
            Some(Candidate {
                hash,
                title,
                size,
                seeders,
                cached: None,
                file_hint: hint,
            })
        })
        .collect())
}

/// `/torrents/checkcached` for up to 100 hashes per call. Returns the set of
/// cached hashes. Accepts both the `list` (array) and `object` answer shapes.
async fn check_cached(key: &str, hashes: &[String]) -> HashSet<String> {
    let mut out = HashSet::new();
    for chunk in hashes.chunks(100) {
        let q = vec![
            ("hash", chunk.join(",")),
            ("format", "list".to_string()),
            ("list_files", "false".to_string()),
        ];
        match api_get(key, &format!("{API_BASE}/torrents/checkcached"), &q).await {
            Ok(body) => {
                let data = body.get("data").cloned().unwrap_or(Value::Null);
                if let Some(arr) = data.as_array() {
                    for item in arr {
                        let h = s(item, "hash").to_ascii_lowercase();
                        if valid_hash(&h) {
                            out.insert(h);
                        }
                    }
                } else if let Some(obj) = data.as_object() {
                    for (k, v) in obj {
                        let h = {
                            let x = s(v, "hash").to_ascii_lowercase();
                            if valid_hash(&x) { x } else { k.to_ascii_lowercase() }
                        };
                        if valid_hash(&h) && !v.is_null() {
                            out.insert(h);
                        }
                    }
                }
            }
            Err(e) => log("torbox: checkcached failed", &json!({"error": e})),
        }
    }
    out
}

fn resolution_rank(title: &str) -> u8 {
    let t = title.to_ascii_lowercase();
    if t.contains("2160p") || t.contains("4k") || t.contains("uhd") {
        4
    } else if t.contains("1080p") {
        3
    } else if t.contains("720p") {
        2
    } else if t.contains("480p") || t.contains("576p") {
        1
    } else {
        0
    }
}

fn resolution_label(title: &str) -> &'static str {
    match resolution_rank(title) {
        4 => "4K",
        3 => "1080p",
        2 => "720p",
        1 => "SD",
        _ => "",
    }
}

fn format_bytes(b: u64) -> String {
    let gb = b as f64 / 1_073_741_824.0;
    if gb >= 1.0 {
        format!("{gb:.2} GB")
    } else {
        format!("{:.0} MB", b as f64 / 1_048_576.0)
    }
}

/// Does a release title plausibly hold this episode? Season packs
/// (`S02`, `Season 2`, `Complete`) are kept; another explicit episode is not.
fn title_matches_episode(title: &str, season: i32, episode: i32) -> bool {
    if season == 0 && episode == 0 {
        return true;
    }
    let t = title.to_ascii_lowercase();
    let want = format!("s{season:02}e{episode:02}");
    if t.contains(&want) {
        return true;
    }
    let alt = format!("{season}x{episode:02}");
    if t.contains(&alt) {
        return true;
    }
    // Any explicit SxxEyy that is NOT ours -> another episode.
    let bytes = t.as_bytes();
    for i in 0..bytes.len().saturating_sub(5) {
        if bytes[i] == b's'
            && bytes[i + 1].is_ascii_digit()
            && bytes[i + 2].is_ascii_digit()
            && bytes[i + 3] == b'e'
            && bytes[i + 4].is_ascii_digit()
        {
            return false;
        }
    }
    true
}

/// Build TorBox stream rows for `item_id`. Empty when TorBox is off, the id is
/// not searchable, or nothing is cached.
pub async fn streams(cfg: Config, base_url: String, token_segment: String, item_type: String, item_id: String) -> Vec<Value> {
    if !cfg.active() {
        return Vec::new();
    }
    let Some(target) = parse_id(&item_type, &item_id) else {
        return Vec::new();
    };
    let cache_key = format!("{}|{}|{}", item_id, cfg.include_uncached, cfg.source_addon);
    let candidates: Vec<Candidate> = if let Some(hit) = crate::cache::get("torbox_search", &cache_key) {
        serde_json::from_value::<Vec<Value>>(hit.as_ref().clone())
            .unwrap_or_default()
            .iter()
            .map(|v| Candidate {
                hash: s(v, "hash"),
                title: s(v, "title"),
                size: v.get("size").and_then(|x| x.as_u64()).unwrap_or(0),
                seeders: v.get("seeders").and_then(|x| x.as_i64()).unwrap_or(0),
                cached: v.get("cached").and_then(|x| x.as_bool()),
                file_hint: s(v, "file_hint"),
            })
            .collect()
    } else {
        let started = std::time::Instant::now();
        let tb = search_torbox(&cfg.api_key, &target);
        let ad = async {
            if cfg.source_addon.is_empty() {
                Ok(Vec::new())
            } else {
                search_addon(&cfg.source_addon, &item_type, &item_id).await
            }
        };
        let (tb, ad) = tokio::join!(tb, ad);
        let mut all = Vec::new();
        let mut errors = Vec::new();
        match tb {
            Ok(v) => all.extend(v),
            Err(e) => errors.push(format!("search: {e}")),
        }
        match ad {
            Ok(v) => all.extend(v),
            Err(e) => errors.push(format!("source addon: {e}")),
        }
        // Dedupe by hash; keep the first (TorBox search) row, but take a file
        // hint from the addon row if it has one.
        let mut merged: Vec<Candidate> = Vec::new();
        for c in all {
            if let Some(prev) = merged.iter_mut().find(|p| p.hash == c.hash) {
                if prev.file_hint.is_empty() {
                    prev.file_hint = c.file_hint;
                }
                if prev.cached.is_none() {
                    prev.cached = c.cached;
                }
                prev.seeders = prev.seeders.max(c.seeders);
                if prev.size == 0 {
                    prev.size = c.size;
                }
                continue;
            }
            merged.push(c);
        }
        // Rows whose cache state is unknown (the addon source) are checked.
        let unknown: Vec<String> = merged
            .iter()
            .filter(|c| c.cached.is_none())
            .map(|c| c.hash.clone())
            .collect();
        if !unknown.is_empty() {
            let cached = check_cached(&cfg.api_key, &unknown).await;
            for c in merged.iter_mut().filter(|c| c.cached.is_none()) {
                c.cached = Some(cached.contains(&c.hash));
            }
        }
        log(
            "torbox: search",
            &json!({
                "id": item_id,
                "candidates": merged.len(),
                "cached": merged.iter().filter(|c| c.cached == Some(true)).count(),
                "ms": started.elapsed().as_millis() as u64,
                "errors": errors,
            }),
        );
        if errors.is_empty() || !merged.is_empty() {
            let stored: Vec<Value> = merged
                .iter()
                .map(|c| {
                    json!({
                        "hash": c.hash, "title": c.title, "size": c.size,
                        "seeders": c.seeders, "cached": c.cached, "file_hint": c.file_hint,
                    })
                })
                .collect();
            crate::cache::put("torbox_search", &cache_key, &Value::Array(stored), SEARCH_TTL, 0);
        }
        merged
    };

    let mut rows: Vec<Candidate> = candidates
        .into_iter()
        .filter(|c| cfg.include_uncached || c.cached == Some(true))
        .filter(|c| title_matches_episode(&c.title, target.season, target.episode))
        .collect();
    rows.sort_by(|a, b| {
        (b.cached == Some(true))
            .cmp(&(a.cached == Some(true)))
            .then(resolution_rank(&b.title).cmp(&resolution_rank(&a.title)))
            .then(b.seeders.cmp(&a.seeders))
            .then(b.size.cmp(&a.size))
    });
    rows.truncate(cfg.max_results);

    let base = base_url.trim_end_matches('/');
    rows.iter()
        .map(|c| {
            let res = resolution_label(&c.title);
            let name = if c.cached == Some(true) {
                format!("⚡ TorBox\n{}", if res.is_empty() { "Instant" } else { res })
            } else {
                format!("⏳ TorBox\n{}", if res.is_empty() { "Download" } else { res })
            };
            let display = if c.file_hint.is_empty() { c.title.clone() } else { c.file_hint.clone() };
            let file_seg = enc(&safe_name(&display));
            let url = format!(
                "{base}{token_segment}/torbox/play/{}/{}/{}/{}",
                c.hash, target.season, target.episode, file_seg
            );
            let mut line2 = Vec::new();
            if c.size > 0 {
                line2.push(format!("💾 {}", format_bytes(c.size)));
            }
            if c.seeders > 0 {
                line2.push(format!("👤 {}", c.seeders));
            }
            line2.push(if c.cached == Some(true) { "⚡ TorBox cached".into() } else { "⏳ not cached".into() });
            let mut hints = json!({
                "bingeGroup": format!("torbox|{}", if res.is_empty() { "other" } else { res }),
                "filename": display,
            });
            if c.size > 0 && (target.season == 0 || c.file_hint.is_empty() == false) {
                hints["videoSize"] = json!(c.size);
            }
            json!({
                "name": name,
                "description": format!("{}\n{}", c.title, line2.join(" • ")),
                "url": url,
                "behaviorHints": hints,
            })
        })
        .collect()
}

fn safe_name(n: &str) -> String {
    let cleaned: String = n
        .chars()
        .map(|c| if c == '/' || c == '\\' || c.is_control() { '_' } else { c })
        .collect();
    let cleaned = cleaned.trim();
    if cleaned.is_empty() { "video".into() } else { cleaned.chars().take(180).collect() }
}

fn enc(s: &str) -> String {
    url::form_urlencoded::byte_serialize(s.as_bytes())
        .collect::<String>()
        .replace('+', "%20")
}

/* ── play ──────────────────────────────────────────────────────────────── */

pub struct PlayRequest {
    pub hash: String,
    pub season: i32,
    pub episode: i32,
    pub file_hint: String,
}

/// `<hash>/<season>/<episode>/<name>` (the part after `/torbox/play/`).
pub fn parse_play_path(rest: &str) -> Option<PlayRequest> {
    let mut it = rest.splitn(4, '/');
    let hash = it.next()?.to_ascii_lowercase();
    if !valid_hash(&hash) {
        return None;
    }
    let season = it.next().unwrap_or("0").parse().ok()?;
    let episode = it.next().unwrap_or("0").parse().ok()?;
    let file_hint = crate::download::percent_decode(it.next().unwrap_or(""));
    Some(PlayRequest { hash, season, episode, file_hint })
}

#[derive(Debug)]
pub enum PlayError {
    /// The torrent is on TorBox but still downloading (not cached).
    NotReady(String),
    Failed(String),
}

fn is_video(name: &str) -> bool {
    let lower = name.to_ascii_lowercase();
    if lower.contains("sample") {
        return false;
    }
    lower
        .rsplit('.')
        .next()
        .map(|ext| VIDEO_EXT.contains(&ext))
        .unwrap_or(false)
}

/// Pick the file to play: the requested episode, else the source's file hint,
/// else the largest video.
fn pick_file(files: &[Value], season: i32, episode: i32, hint: &str) -> Option<i64> {
    let named: Vec<(i64, String, u64)> = files
        .iter()
        .filter_map(|f| {
            let id = f.get("id").and_then(|v| v.as_i64())?;
            let name = {
                let n = s(f, "short_name");
                if n.is_empty() { s(f, "name") } else { n }
            };
            let size = f.get("size").and_then(|v| v.as_u64()).unwrap_or(0);
            Some((id, name, size))
        })
        .collect();
    let videos: Vec<&(i64, String, u64)> = named.iter().filter(|(_, n, _)| is_video(n)).collect();
    let pool: Vec<&(i64, String, u64)> = if videos.is_empty() { named.iter().collect() } else { videos };
    if season > 0 || episode > 0 {
        let tags = [
            format!("s{season:02}e{episode:02}"),
            format!("s{season}e{episode:02}"),
            format!("{season}x{episode:02}"),
        ];
        if let Some(f) = pool
            .iter()
            .filter(|(_, n, _)| {
                let l = n.to_ascii_lowercase();
                tags.iter().any(|t| l.contains(t.as_str()))
            })
            .max_by_key(|(_, _, sz)| *sz)
        {
            return Some(f.0);
        }
        // An episode number on its own (`E05`, ` 05 `, `- 05`) for anime packs.
        let ep_tags = [format!("e{episode:02}"), format!(" {episode:02} "), format!("- {episode:02}")];
        if let Some(f) = pool
            .iter()
            .filter(|(_, n, _)| {
                let l = n.to_ascii_lowercase();
                ep_tags.iter().any(|t| l.contains(t.as_str()))
            })
            .max_by_key(|(_, _, sz)| *sz)
        {
            return Some(f.0);
        }
    }
    let hint = hint.trim().to_ascii_lowercase();
    if !hint.is_empty() {
        if let Some(f) = pool.iter().find(|(_, n, _)| {
            let l = n.to_ascii_lowercase();
            l == hint || l.ends_with(&format!("/{hint}"))
        }) {
            return Some(f.0);
        }
    }
    if season > 0 || episode > 0 {
        // A pack with no file we could match: refuse rather than play the
        // wrong episode.
        if pool.len() > 1 {
            return None;
        }
    }
    pool.iter().max_by_key(|(_, _, sz)| *sz).map(|f| f.0)
}

async fn find_torrent_id(key: &str, hash: &str) -> Option<i64> {
    let body = api_get(key, &format!("{API_BASE}/torrents/mylist"), &[("bypass_cache", "true".into())])
        .await
        .ok()?;
    body.get("data")?
        .as_array()?
        .iter()
        .find(|t| s(t, "hash").eq_ignore_ascii_case(hash))
        .and_then(|t| t.get("id").and_then(|v| v.as_i64()))
}

async fn create_torrent(key: &str, hash: &str) -> Result<i64, String> {
    let magnet = format!("magnet:?xt=urn:btih:{hash}");
    // Form fields (the endpoint reads form data, not JSON). seed=3 means
    // "do not seed", which is what a streaming-only account wants.
    let form = [("magnet", magnet.as_str()), ("seed", "3"), ("allow_zip", "false")];
    let resp = crate::httpc::client()
        .post(format!("{API_BASE}/torrents/createtorrent"))
        .bearer_auth(key)
        .form(&form)
        .timeout(Duration::from_secs(20))
        .send()
        .await
        .map_err(|e| err_chain(&e))?;
    let status = resp.status().as_u16();
    let body: Value = resp.json().await.map_err(|e| format!("HTTP {status}: {e}"))?;
    if let Some(id) = body
        .get("data")
        .and_then(|d| d.get("torrent_id").or_else(|| d.get("id")))
        .and_then(|v| v.as_i64())
    {
        return Ok(id);
    }
    // Already on the account (or another non-fatal answer): look it up.
    if let Some(id) = find_torrent_id(key, hash).await {
        return Ok(id);
    }
    Err(api_error(status, &body))
}

/// Resolve a play request to a TorBox CDN URL.
pub async fn resolve_play(cfg: &Config, req: &PlayRequest) -> Result<String, PlayError> {
    if !cfg.active() {
        return Err(PlayError::Failed("TorBox is not configured on this server.".into()));
    }
    let link_key = format!("{}|{}|{}|{}", req.hash, req.season, req.episode, req.file_hint);
    if let Some(hit) = crate::cache::get("torbox_link", &link_key) {
        if let Some(u) = hit.as_str() {
            return Ok(u.to_string());
        }
    }
    let key = cfg.api_key.as_str();
    let torrent_id = match crate::cache::get("torbox_tid", &req.hash).and_then(|v| v.as_i64()) {
        Some(id) => id,
        None => {
            let id = create_torrent(key, &req.hash).await.map_err(PlayError::Failed)?;
            crate::cache::put("torbox_tid", &req.hash, &json!(id), TORRENT_ID_TTL, 0);
            id
        }
    };
    // A freshly added cached torrent can take a moment to list its files.
    let mut torrent = Value::Null;
    for attempt in 0..4 {
        match api_get(
            key,
            &format!("{API_BASE}/torrents/mylist"),
            &[("id", torrent_id.to_string()), ("bypass_cache", "true".into())],
        )
        .await
        {
            Ok(body) => {
                let d = body.get("data").cloned().unwrap_or(Value::Null);
                let has_files = d.get("files").and_then(|f| f.as_array()).map(|f| !f.is_empty()).unwrap_or(false);
                torrent = d;
                if has_files {
                    break;
                }
            }
            Err(e) => {
                // The id may be stale (torrent deleted from the account).
                crate::cache::put("torbox_tid", &req.hash, &Value::Null, 1, 0);
                if attempt == 3 {
                    return Err(PlayError::Failed(e));
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(700)).await;
    }
    let files = torrent.get("files").and_then(|f| f.as_array()).cloned().unwrap_or_default();
    let finished = torrent.get("download_finished").and_then(|v| v.as_bool()).unwrap_or(false)
        || torrent.get("download_present").and_then(|v| v.as_bool()).unwrap_or(false);
    if files.is_empty() || !finished {
        let state = s(&torrent, "download_state");
        let progress = torrent.get("progress").and_then(|v| v.as_f64()).unwrap_or(0.0);
        return Err(PlayError::NotReady(format!(
            "TorBox is still downloading this torrent ({}{:.0}%). Try again shortly.",
            if state.is_empty() { String::new() } else { format!("{state}, ") },
            progress * 100.0
        )));
    }
    let file_id = pick_file(&files, req.season, req.episode, &req.file_hint)
        .ok_or_else(|| PlayError::Failed("No matching video file in this torrent.".into()))?;
    let body = api_get(
        key,
        &format!("{API_BASE}/torrents/requestdl"),
        &[
            ("token", cfg.api_key.clone()),
            ("torrent_id", torrent_id.to_string()),
            ("file_id", file_id.to_string()),
            ("zip_link", "false".into()),
        ],
    )
    .await
    .map_err(PlayError::Failed)?;
    let link = body
        .get("data")
        .and_then(|d| d.as_str().map(str::to_string).or_else(|| d.get("link").and_then(|l| l.as_str()).map(str::to_string)))
        .unwrap_or_default();
    if !(link.starts_with("https://") || link.starts_with("http://")) {
        return Err(PlayError::Failed("TorBox returned no download link.".into()));
    }
    crate::cache::put("torbox_link", &link_key, &json!(link), LINK_TTL, 0);
    log(
        "torbox: play resolved",
        &json!({"hash": req.hash, "torrent_id": torrent_id, "file_id": file_id}),
    );
    Ok(link)
}

/* ── merging into a Stremio stream answer ─────────────────────────────── */

fn is_placeholder(item: &Value) -> bool {
    let name = s(item, "name");
    name == "No Streams Found" || name.contains("Streams Filtered Out")
}

/// Insert TorBox rows into a finished `streams` list: below the leading
/// sponsor / notice rows (rows without a `url`), above every playable row. A
/// "No Streams Found" placeholder is dropped once TorBox has something.
pub fn merge_rows(mut streams: Vec<Value>, rows: Vec<Value>) -> Vec<Value> {
    if rows.is_empty() {
        return streams;
    }
    streams.retain(|v| !is_placeholder(v));
    let pos = streams
        .iter()
        .position(|v| v.get("url").is_some() || v.get("infoHash").is_some())
        .unwrap_or(streams.len());
    let tail = streams.split_off(pos);
    streams.extend(rows);
    streams.extend(tail);
    streams
}

/* ── settings page ─────────────────────────────────────────────────────── */

pub const SETTINGS_PAGE: &str = include_str!("torbox_page.html");

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ids() {
        let t = parse_id("movie", "tt0111161").unwrap();
        assert_eq!(t.search_id, "imdb:tt0111161");
        assert_eq!((t.season, t.episode), (0, 0));
        let t = parse_id("series", "tt0944947:2:5").unwrap();
        assert_eq!((t.season, t.episode), (2, 5));
        let t = parse_id("movie", "tmdb:550").unwrap();
        assert_eq!(t.search_id, "tmdb:550");
        assert!(parse_id("movie", "pm:post:1").is_none());
        assert!(parse_id("series", "tt0944947").is_none());
        assert!(parse_id("movie", "kitsu:1").is_none());
    }

    #[test]
    fn episode_filter() {
        assert!(title_matches_episode("Show.S02E05.1080p", 2, 5));
        assert!(!title_matches_episode("Show.S02E06.1080p", 2, 5));
        assert!(title_matches_episode("Show.S02.Complete.1080p", 2, 5));
        assert!(title_matches_episode("Movie.2010.1080p", 0, 0));
    }

    #[test]
    fn picks_episode_and_largest() {
        let files = vec![
            json!({"id": 1, "short_name": "Show.S01E01.mkv", "size": 100}),
            json!({"id": 2, "short_name": "Show.S01E02.mkv", "size": 90}),
            json!({"id": 3, "short_name": "sample.mkv", "size": 5}),
            json!({"id": 4, "short_name": "info.nfo", "size": 1}),
        ];
        assert_eq!(pick_file(&files, 1, 2, ""), Some(2));
        assert_eq!(pick_file(&files, 0, 0, ""), Some(1));
        assert_eq!(pick_file(&files, 1, 9, ""), None);
        let movie = vec![
            json!({"id": 7, "name": "Movie/Movie.2010.mkv", "size": 5000}),
            json!({"id": 8, "name": "Movie/Sample/sample.mkv", "size": 50}),
        ];
        assert_eq!(pick_file(&movie, 0, 0, ""), Some(7));
    }

    #[test]
    fn play_path_roundtrip() {
        let h = "a".repeat(40);
        let p = parse_play_path(&format!("{h}/1/2/Show%20S01E02.mkv")).unwrap();
        assert_eq!((p.season, p.episode), (1, 2));
        assert_eq!(p.file_hint, "Show S01E02.mkv");
        assert!(parse_play_path("nothex/0/0/x").is_none());
    }

    #[test]
    fn merge_places_rows_below_sponsor() {
        let streams = vec![
            json!({"name": "Sponsor", "externalUrl": "https://x"}),
            json!({"name": "PencariMovie", "url": "http://local/a"}),
        ];
        let out = merge_rows(streams, vec![json!({"name": "⚡ TorBox", "url": "http://local/tb"})]);
        assert_eq!(out[0]["name"], "Sponsor");
        assert_eq!(out[1]["name"], "⚡ TorBox");
        assert_eq!(out[2]["name"], "PencariMovie");
        let empty = vec![
            json!({"name": "Sponsor", "externalUrl": "https://x"}),
            json!({"name": "No Streams Found", "externalUrl": "https://y"}),
        ];
        let out = merge_rows(empty, vec![json!({"name": "⚡ TorBox", "url": "u"})]);
        assert_eq!(out.len(), 2);
        assert_eq!(out[1]["name"], "⚡ TorBox");
    }

    #[test]
    fn magnet_hash() {
        let h = "0123456789abcdef0123456789abcdef01234567";
        assert_eq!(hash_from_magnet(&format!("magnet:?xt=urn:btih:{}&dn=x", h.to_uppercase())), h);
        assert_eq!(normalize_addon_base("https://torrentio.strem.fun/manifest.json"), "https://torrentio.strem.fun");
    }
}
