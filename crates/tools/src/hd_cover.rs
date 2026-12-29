//! Non-blocking HD album cover art resolver for the Now Playing wallpaper on Windows.
//!
//! Browsers (Chrome/Edge) and Spotify expose heavily downscaled thumbnails (`~150-300 px`) to
//! Windows SMTC. This resolver upgrades low-resolution artwork asynchronously using:
//! - `yt-dlp` (`--flat-playlist --socket-timeout 6`) + `curl.exe` for browser / YouTube tracks
//!   (`maxresdefault.jpg` / `hq720.jpg` / `sddefault.jpg`)
//! - Apple iTunes Search API (`1000x1000` square official album art) for desktop players
//!
//! Hardening for continuous background operation:
//! - Portable disk cache stored next to the app (`<app_dir>\cache\hd_covers\`) with oldest-first
//!   eviction (capped at 150 images) so repeat plays are instant and cache never stalls.
//! - Transient lookup failures expire after 60 seconds instead of poisoning the session cache.
//! - Hard child-process timeout (12s) + cooperative `AtomicBool` cancellation so wallpaper
//!   switching or app shutdown never blocks on in-flight network lookups.

#[cfg(windows)]
use std::collections::{HashMap, HashSet};
#[cfg(windows)]
use std::env;
#[cfg(windows)]
use std::fs;
#[cfg(windows)]
use std::io::Read;
#[cfg(windows)]
use std::os::windows::process::CommandExt;
#[cfg(windows)]
use std::path::{Path, PathBuf};
#[cfg(windows)]
use std::process::{Command, Stdio};
#[cfg(windows)]
use std::sync::Arc;
#[cfg(windows)]
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(windows)]
use std::sync::mpsc::{self, Receiver, Sender};
#[cfg(windows)]
use std::thread;
#[cfg(windows)]
use std::time::{Duration, Instant, SystemTime};

#[cfg(windows)]
use frame_scene::youtube::find_external_ytdlp;
#[cfg(windows)]
use serde_json::Value;

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;
#[cfg(windows)]
const MIN_IMAGE_BYTES: usize = 8 * 1024;
#[cfg(windows)]
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
#[cfg(windows)]
const MIN_HD_SHORT_SIDE: u32 = 480;
#[cfg(windows)]
const MAX_DISK_CACHE_FILES: usize = 150;
#[cfg(windows)]
const NEGATIVE_CACHE_TTL: Duration = Duration::from_secs(60);
#[cfg(windows)]
const YTDLP_TIMEOUT: Duration = Duration::from_secs(10);
#[cfg(windows)]
const CURL_TIMEOUT: Duration = Duration::from_secs(5);
#[cfg(windows)]
const YT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

pub(crate) struct HdCoverRequest {
    pub track_key: String,
    pub source_app_id: String,
    pub title: String,
    pub artist: String,
    pub album: String,
    pub duration_sec: f64,
}

pub(crate) struct HdCoverResult {
    pub track_key: String,
    pub bytes: Option<Arc<[u8]>>,
    pub cancelled: bool,
}

#[cfg(windows)]
enum MemCacheEntry {
    Hit(Arc<[u8]>),
    Miss(Instant),
}

pub(crate) enum LookupOutcome {
    Hit(Arc<[u8]>),
    Pending,
    Miss,
}

#[cfg(windows)]
pub(crate) struct HdCoverResolver {
    tx: Option<Sender<HdCoverRequest>>,
    rx: Receiver<HdCoverResult>,
    stop_flag: Arc<AtomicBool>,
    cache_dir: Option<PathBuf>,
    mem_cache: HashMap<String, MemCacheEntry>,
    inflight: HashSet<String>,
}

#[cfg(windows)]
type WakeCallback = Arc<dyn Fn() + Send + Sync>;

#[cfg(windows)]
impl HdCoverResolver {
    pub(crate) fn new_with_wake(on_ready: Option<WakeCallback>) -> Self {
        let (req_tx, req_rx) = mpsc::channel::<HdCoverRequest>();
        let (res_tx, res_rx) = mpsc::channel::<HdCoverResult>();
        let stop_flag = Arc::new(AtomicBool::new(false));
        let stop_bg = Arc::clone(&stop_flag);
        let cache_dir = cache_directory();
        let worker_cache_dir = cache_dir.clone();
        let _ = thread::Builder::new()
            .name("frame-hd-cover".to_string())
            .spawn(move || worker_loop(req_rx, res_tx, worker_cache_dir, stop_bg, on_ready));
        Self {
            tx: Some(req_tx),
            rx: res_rx,
            stop_flag,
            cache_dir,
            mem_cache: HashMap::new(),
            inflight: HashSet::new(),
        }
    }

    /// Checks memory cache and disk cache synchronously (0 ms / <1 ms on SSD) so cached tracks
    /// never flash a low-res SMTC thumbnail. Only enqueues a background fetch on a true cache miss.
    pub(crate) fn request_or_cached(&mut self, req: HdCoverRequest) -> LookupOutcome {
        if let Some(entry) = self.mem_cache.get(&req.track_key) {
            match entry {
                MemCacheEntry::Hit(bytes) => return LookupOutcome::Hit(Arc::clone(bytes)),
                MemCacheEntry::Miss(at) if at.elapsed() < NEGATIVE_CACHE_TTL => {
                    return LookupOutcome::Miss;
                }
                MemCacheEntry::Miss(_) => {
                    self.mem_cache.remove(&req.track_key);
                }
            }
        }
        if let Some(ref dir) = self.cache_dir {
            let path = dir.join(format!("{:016x}.img", fnv1a_64(&req.track_key)));
            if let Ok(bytes) = fs::read(&path)
                && is_valid_image(&bytes)
            {
                let arc: Arc<[u8]> = Arc::from(bytes);
                if self.mem_cache.len() >= 96 {
                    self.mem_cache.clear();
                }
                self.mem_cache
                    .insert(req.track_key.clone(), MemCacheEntry::Hit(Arc::clone(&arc)));
                return LookupOutcome::Hit(arc);
            }
        }
        if self.inflight.contains(&req.track_key) {
            return LookupOutcome::Pending;
        }
        if let Some(ref tx) = self.tx {
            let key = req.track_key.clone();
            if tx.send(req).is_ok() {
                self.inflight.insert(key);
                return LookupOutcome::Pending;
            }
        }
        LookupOutcome::Miss
    }

    /// Polls all completed background HD artwork lookups.
    pub(crate) fn poll_ready(&mut self) -> Vec<HdCoverResult> {
        let mut out = Vec::new();
        while let Ok(res) = self.rx.try_recv() {
            self.inflight.remove(&res.track_key);
            if !res.cancelled {
                if self.mem_cache.len() >= 96 {
                    self.mem_cache
                        .retain(|_, v| matches!(v, MemCacheEntry::Hit(_)));
                    if self.mem_cache.len() >= 96 {
                        self.mem_cache.clear();
                    }
                }
                let entry = match &res.bytes {
                    Some(bytes) => MemCacheEntry::Hit(Arc::clone(bytes)),
                    None => MemCacheEntry::Miss(Instant::now()),
                };
                self.mem_cache.insert(res.track_key.clone(), entry);
            }
            out.push(res);
        }
        out
    }
}

#[cfg(windows)]
impl Drop for HdCoverResolver {
    fn drop(&mut self) {
        // Signal immediate cancellation and detach without blocking wallpaper switch or app exit.
        self.stop_flag.store(true, Ordering::Release);
        self.tx.take();
    }
}

#[cfg(windows)]
fn worker_loop(
    rx: Receiver<HdCoverRequest>,
    tx: Sender<HdCoverResult>,
    cache_dir: Option<PathBuf>,
    stop_flag: Arc<AtomicBool>,
    on_ready: Option<WakeCallback>,
) {
    while !stop_flag.load(Ordering::Acquire) {
        let Ok(mut req) = rx.recv() else {
            break;
        };
        if stop_flag.load(Ordering::Acquire) {
            break;
        }
        // Coalesce rapid track skips so we only fetch artwork for the latest track requested.
        while let Ok(newer) = rx.try_recv() {
            let _ = tx.send(HdCoverResult {
                track_key: req.track_key,
                bytes: None,
                cancelled: true,
            });
            req = newer;
        }

        let cache_file = cache_dir
            .as_deref()
            .map(|dir| dir.join(format!("{:016x}.img", fnv1a_64(&req.track_key))));

        if let Some(ref path) = cache_file
            && let Ok(bytes) = fs::read(path)
            && is_valid_image(&bytes)
        {
            let _ = tx.send(HdCoverResult {
                track_key: req.track_key,
                bytes: Some(Arc::from(bytes)),
                cancelled: false,
            });
            if let Some(ref wake) = on_ready {
                wake();
            }
            continue;
        }

        let resolved = fetch_hd_artwork(&req, &stop_flag);
        if stop_flag.load(Ordering::Acquire) {
            break;
        }
        if let (Some(bytes), Some(path)) = (&resolved, &cache_file) {
            write_cache_with_eviction(path, bytes);
        }

        if tx
            .send(HdCoverResult {
                track_key: req.track_key,
                bytes: resolved.map(Arc::from),
                cancelled: false,
            })
            .is_err()
        {
            break;
        }
        if let Some(ref wake) = on_ready {
            wake();
        }
    }
}

#[cfg(windows)]
fn write_cache_with_eviction(path: &Path, bytes: &[u8]) {
    let Some(parent) = path.parent() else {
        return;
    };
    if fs::create_dir_all(parent).is_err() {
        return;
    }
    if let Ok(entries) = fs::read_dir(parent) {
        let mut files: Vec<(PathBuf, SystemTime)> = entries
            .flatten()
            .filter_map(|e| {
                let p = e.path();
                if !p.is_file() {
                    return None;
                }
                let mtime = e
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .unwrap_or(SystemTime::UNIX_EPOCH);
                Some((p, mtime))
            })
            .collect();
        if files.len() >= MAX_DISK_CACHE_FILES {
            files.sort_by_key(|(_, t)| *t);
            let remove_count = files.len() - MAX_DISK_CACHE_FILES + 1;
            for (old_path, _) in files.into_iter().take(remove_count) {
                let _ = fs::remove_file(old_path);
            }
        }
    }
    let tmp = path.with_extension("tmp");
    if fs::write(&tmp, bytes).is_ok() && fs::rename(&tmp, path).is_err() {
        let _ = fs::write(path, bytes);
        let _ = fs::remove_file(&tmp);
    }
}

#[cfg(windows)]
fn app_root_dir() -> Option<PathBuf> {
    let exe = env::current_exe().ok()?;
    let bin_dir = exe.parent()?;
    let app_root = if bin_dir
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case("bin"))
    {
        bin_dir.parent().unwrap_or(bin_dir)
    } else {
        bin_dir
    };
    Some(app_root.to_path_buf())
}

#[cfg(windows)]
fn cache_directory() -> Option<PathBuf> {
    // Prefer portable cache next to the application (`<app_dir>\cache\hd_covers`, e.g. on E:\),
    // falling back to `%LOCALAPPDATA%\frame-rust\hd_covers` if the exe directory is read-only.
    if let Some(app_root) = app_root_dir() {
        let portable_dir = app_root.join("cache").join("hd_covers");
        if fs::create_dir_all(&portable_dir).is_ok() {
            return Some(portable_dir);
        }
    }
    env::var_os("LOCALAPPDATA")
        .map(PathBuf::from)
        .map(|p| p.join("frame-rust").join("hd_covers"))
}

#[cfg(windows)]
fn should_skip_hd_lookup(req: &HdCoverRequest) -> bool {
    let src = req.source_app_id.to_lowercase();
    let artist = req.artist.to_lowercase();
    let title = req.title.to_lowercase();
    if src.contains("tiktok")
        || artist.contains("storage.googleapiscdn.com")
        || artist.contains("googleapis.com")
    {
        return true;
    }
    if title.contains("#shorts") || title.contains("#shortvideo") || title.contains("#tiktok") {
        return true;
    }
    req.duration_sec > 600.0 && (title.contains("hd-vietsub") || title.contains("tập "))
}

#[cfg(windows)]
fn fetch_hd_artwork(req: &HdCoverRequest, stop_flag: &AtomicBool) -> Option<Vec<u8>> {
    if should_skip_hd_lookup(req) {
        return None;
    }
    let started = Instant::now();
    let queries = build_search_queries(req);
    if queries.is_empty() || stop_flag.load(Ordering::Acquire) {
        return None;
    }

    let (source_tag, res) = if !looks_like_youtube_only_upload(req) {
        // Race iTunes VN (fast square 1000x1000 official art) and direct YouTube HTML search
        // concurrently so misses on either side cancel redundant fallback requests immediately.
        let itunes_query = select_itunes_query(req, &queries[0]);
        let itunes_done = AtomicBool::new(false);
        let yt_done = AtomicBool::new(false);
        let (it_res, yt_res) = thread::scope(|s| {
            let it_handle = s.spawn(|| {
                let r = fetch_itunes_artwork(req, &itunes_query, stop_flag, &yt_done);
                if r.is_some() {
                    itunes_done.store(true, Ordering::Release);
                }
                r
            });
            let yt_handle = s.spawn(|| {
                let r = fetch_youtube_thumbnail_fast(req, &queries, stop_flag, &itunes_done);
                if r.is_some() {
                    yt_done.store(true, Ordering::Release);
                }
                r
            });
            (
                it_handle.join().ok().flatten(),
                yt_handle.join().ok().flatten(),
            )
        });
        if let Some(bytes) = it_res {
            ("itunes", Some(bytes))
        } else if let Some(bytes) = yt_res {
            ("yt-fast", Some(bytes))
        } else {
            let slow = fetch_youtube_thumbnail_ytdlp(req, &queries, stop_flag);
            ("yt-dlp", slow)
        }
    } else if let Some(bytes) = fetch_youtube_thumbnail_fast(req, &queries, stop_flag, stop_flag) {
        ("yt-fast", Some(bytes))
    } else if let Some(bytes) = fetch_youtube_thumbnail_ytdlp(req, &queries, stop_flag) {
        ("yt-dlp", Some(bytes))
    } else {
        let itunes_query = select_itunes_query(req, &queries[0]);
        ("itunes", fetch_itunes_artwork(req, &itunes_query, stop_flag, stop_flag))
    };

    let elapsed_ms = started.elapsed().as_millis();
    match &res {
        Some(bytes) => {
            log_hd_event(&format!(
                "HIT({source_tag}) {} bytes in {elapsed_ms}ms | dur={:.0}s | src={} | title='{}' | artist='{}'",
                bytes.len(),
                req.duration_sec,
                req.source_app_id,
                req.title.trim(),
                req.artist.trim()
            ));
        }
        None => {
            log_hd_event(&format!(
                "MISS in {elapsed_ms}ms | queries={:?} | dur={:.0}s | src={} | title='{}' | artist='{}'",
                queries,
                req.duration_sec,
                req.source_app_id,
                req.title.trim(),
                req.artist.trim()
            ));
        }
    }
    res
}

#[cfg(windows)]
fn looks_like_youtube_only_upload(req: &HdCoverRequest) -> bool {
    let hay = format!("{} {}", req.title, req.artist).to_lowercase();
    const YT_HINTS: &[&str] = &[
        "live at",
        "show ",
        "lofi",
        "lo-fi",
        "nightcore",
        "slowed",
        "sped up",
        "playlist",
        "mix ",
        " mashup",
        "cover ",
        "karaoke",
        "amv",
        "fancam",
        "ost ",
    ];
    YT_HINTS.iter().any(|h| hay.contains(h))
        || req.duration_sec > 600.0
        || req.artist.contains('/')
}

#[cfg(windows)]
fn log_hd_event(message: &str) {
    let Some(app_root) = app_root_dir() else {
        return;
    };
    let log_dir = app_root.join("logs");
    let _ = fs::create_dir_all(&log_dir);
    let log_path = log_dir.join("hd-cover.log");
    let mut lines: Vec<String> = fs::read_to_string(&log_path)
        .map(|s| s.lines().map(ToOwned::to_owned).collect())
        .unwrap_or_default();
    if lines.len() >= 120 {
        let keep_from = lines.len() - 100;
        lines.drain(..keep_from);
    }
    lines.push(message.to_string());
    let _ = fs::write(&log_path, format!("{}\n", lines.join("\n")));
}

#[cfg(windows)]
fn select_itunes_query(req: &HdCoverRequest, default_query: &str) -> String {
    // YouTube titles formatted as "Artist - Song (Lyrics)" already contain both artist and title;
    // appending the uploader channel (e.g. "7clouds", "Đen Vâu Official") poisons iTunes Search.
    let clean_title = strip_noise_brackets(req.title.trim());
    if clean_title.contains(" - ") {
        clean_title
    } else {
        default_query.to_string()
    }
}

#[cfg(windows)]
fn build_search_queries(req: &HdCoverRequest) -> Vec<String> {
    let title = req.title.trim();
    if title.is_empty() {
        return Vec::new();
    }
    let clean_title = strip_noise_brackets(title);
    let base_title = if clean_title.is_empty() {
        title
    } else {
        clean_title.as_str()
    };

    let artist_raw = req.artist.trim();
    let clean_artist = sanitize_artist_field(artist_raw);
    let title_low = base_title.to_lowercase();

    let mut queries = Vec::new();
    let mut push_unique = |q: String| {
        let q = q.trim().to_string();
        if !q.is_empty() && !queries.iter().any(|e: &String| e.eq_ignore_ascii_case(&q)) {
            queries.push(q);
        }
    };

    // YouTube Music often stuffs show names, dates ("02/12/2023"), and guest artists after " - "
    // into the SMTC artist field, which makes YouTube search return 0 results. Prefer the cleaned
    // artist segment first when the raw artist looks noisy.
    let artist_looks_noisy = artist_raw.contains('/')
        || artist_raw.contains(" - ")
        || artist_raw.contains("•")
        || artist_raw.contains('|')
        || artist_raw.len() > 36;

    if artist_looks_noisy && !clean_artist.is_empty() && !title_low.contains(&clean_artist.to_lowercase()) {
        push_unique(format!("{base_title} {clean_artist}"));
    } else if !artist_raw.is_empty() && !title_low.contains(&artist_raw.to_lowercase()) {
        push_unique(format!("{base_title} {artist_raw}"));
        if !clean_artist.is_empty()
            && clean_artist != artist_raw
            && !title_low.contains(&clean_artist.to_lowercase())
        {
            push_unique(format!("{base_title} {clean_artist}"));
        }
    }

    // Fallback: clean title alone (matched accurately by duration_sec ±8s).
    push_unique(base_title.to_string());

    // Final fallback: main song title before " - " (if present).
    if let Some((head, _)) = base_title.split_once(" - ") {
        let head = head.trim();
        if head.len() >= 3 {
            if !clean_artist.is_empty() {
                push_unique(format!("{head} {clean_artist}"));
            }
            push_unique(head.to_string());
        }
    }

    queries.truncate(3);
    queries
}

#[cfg(windows)]
fn sanitize_artist_field(raw: &str) -> String {
    let mut end = raw.len();
    for sep in [" - ", " | ", "•", "·", ","] {
        if let Some(pos) = raw.find(sep) {
            end = end.min(pos);
        }
    }
    let first = raw[..end].trim();
    let kept: Vec<&str> = first
        .split_whitespace()
        .filter(|tok| {
            // Drop date tokens like "02/12/2023", "2023", "02.12.2023", "#tags".
            let is_date = tok.contains('/')
                || (tok.len() == 4 && tok.bytes().all(|b| b.is_ascii_digit()))
                || (tok.bytes().filter(|b| *b == b'.').count() >= 2
                    && tok.bytes().all(|b| b.is_ascii_digit() || b == b'.'));
            !is_date && !tok.starts_with('#')
        })
        .collect();
    kept.join(" ")
}

#[cfg(windows)]
fn strip_noise_brackets(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut depth = 0u32;
    for ch in raw.chars() {
        match ch {
            '[' | '(' => depth = depth.saturating_add(1),
            ']' | ')' => depth = depth.saturating_sub(1),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

#[cfg(windows)]
fn run_command_bounded_cancelable(
    cmd: Command,
    timeout: Duration,
    max_bytes: usize,
    stop_flag: &AtomicBool,
    cancel_flag: &AtomicBool,
) -> Option<Vec<u8>> {
    run_command_bounded_cancelable_any(cmd, timeout, max_bytes, stop_flag, cancel_flag, cancel_flag)
}

#[cfg(windows)]
fn run_command_bounded(
    cmd: Command,
    timeout: Duration,
    max_bytes: usize,
    stop_flag: &AtomicBool,
) -> Option<Vec<u8>> {
    run_command_bounded_cancelable(cmd, timeout, max_bytes, stop_flag, stop_flag)
}

#[cfg(windows)]
fn fetch_youtube_thumbnail_fast(
    req: &HdCoverRequest,
    queries: &[String],
    stop_flag: &AtomicBool,
    cancel_flag: &AtomicBool,
) -> Option<Vec<u8>> {
    let mut best: Option<(f64, String)> = None;

    for query in queries {
        if stop_flag.load(Ordering::Acquire) || cancel_flag.load(Ordering::Acquire) {
            return None;
        }
        let encoded = url_encode(query);
        let url = format!("https://www.youtube.com/results?search_query={encoded}");
        let Some(html_bytes) = curl_get_html(&url, 3, stop_flag, cancel_flag) else {
            continue;
        };
        let html = String::from_utf8_lossy(&html_bytes);
        for (id, title, channel, dur) in parse_yt_initial_data_videos(&html) {
            let score = score_candidate(req, &title, &channel, "", dur);
            if score >= 0.45 && best.as_ref().is_none_or(|(s, _)| score > *s) {
                best = Some((score, id));
            }
        }
        if best.is_some() {
            break;
        }
    }

    let (_, video_id) = best?;
    download_best_yt_thumbnail(&video_id, stop_flag, cancel_flag)
}

#[cfg(windows)]
fn parse_yt_initial_data_videos(html: &str) -> Vec<(String, String, String, f64)> {
    const MARKER: &str = "var ytInitialData = ";
    let Some(idx) = html.find(MARKER) else {
        return Vec::new();
    };
    let start = idx + MARKER.len();
    let Some(rel_end) = html[start..].find(";</script>") else {
        return Vec::new();
    };
    let Ok(root) = serde_json::from_str::<Value>(&html[start..start + rel_end]) else {
        return Vec::new();
    };
    let Some(sections) = root
        .pointer("/contents/twoColumnSearchResultsRenderer/primaryContents/sectionListRenderer/contents")
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };

    let mut out = Vec::new();
    for section in sections {
        let Some(items) = section
            .pointer("/itemSectionRenderer/contents")
            .and_then(Value::as_array)
        else {
            continue;
        };
        for item in items {
            let Some(vr) = item.get("videoRenderer") else {
                continue;
            };
            let Some(id) = vr.get("videoId").and_then(Value::as_str) else {
                continue;
            };
            if !is_valid_yt_id(id) {
                continue;
            }
            let title = join_runs(vr.pointer("/title/runs"));
            let channel = join_runs(vr.pointer("/ownerText/runs"));
            let dur = vr
                .pointer("/lengthText/simpleText")
                .and_then(Value::as_str)
                .map(parse_duration_text)
                .unwrap_or(0.0);
            out.push((id.to_string(), title, channel, dur));
            if out.len() >= 8 {
                return out;
            }
        }
    }
    out
}

#[cfg(windows)]
fn join_runs(val: Option<&Value>) -> String {
    let Some(runs) = val.and_then(Value::as_array) else {
        return String::new();
    };
    let mut s = String::new();
    for run in runs {
        if let Some(t) = run.get("text").and_then(Value::as_str) {
            s.push_str(t);
        }
    }
    s
}

#[cfg(windows)]
fn parse_duration_text(text: &str) -> f64 {
    let mut total = 0.0f64;
    for part in text.trim().split(':') {
        let Ok(n) = part.trim().parse::<f64>() else {
            return 0.0;
        };
        total = total * 60.0 + n;
    }
    total
}

#[cfg(windows)]
fn is_valid_yt_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

#[cfg(windows)]
fn download_best_yt_thumbnail(
    video_id: &str,
    stop_flag: &AtomicBool,
    cancel_flag: &AtomicBool,
) -> Option<Vec<u8>> {
    if stop_flag.load(Ordering::Acquire) || cancel_flag.load(Ordering::Acquire) {
        return None;
    }
    // Race all three tiers in parallel so a missing maxresdefault/hq720 never stalls sequentially
    // on back-to-back 404s; still prefer maxresdefault > hq720 > sddefault when available.
    let url_max = format!("https://i.ytimg.com/vi/{video_id}/maxresdefault.jpg");
    let url_hq = format!("https://i.ytimg.com/vi/{video_id}/hq720.jpg");
    let url_sd = format!("https://i.ytimg.com/vi/{video_id}/sddefault.jpg");
    let got_max = AtomicBool::new(false);
    let got_max_or_hq = AtomicBool::new(false);
    let (res_max, res_hq, res_sd) = thread::scope(|s| {
        let h_max = s.spawn(|| {
            let b = curl_download_cancelable(&url_max, 4, stop_flag, cancel_flag)
                .filter(|b| is_hd_image(b));
            if b.is_some() {
                got_max.store(true, Ordering::Release);
                got_max_or_hq.store(true, Ordering::Release);
            }
            b
        });
        let h_hq = s.spawn(|| {
            let b = curl_download_cancelable_any(&url_hq, 4, stop_flag, cancel_flag, &got_max)
                .filter(|b| is_hd_image(b));
            if b.is_some() {
                got_max_or_hq.store(true, Ordering::Release);
            }
            b
        });
        let h_sd = s.spawn(|| {
            curl_download_cancelable_any(&url_sd, 4, stop_flag, cancel_flag, &got_max_or_hq)
                .filter(|b| is_hd_image(b))
        });
        (
            h_max.join().ok().flatten(),
            h_hq.join().ok().flatten(),
            h_sd.join().ok().flatten(),
        )
    });
    res_max.or(res_hq).or(res_sd)
}

#[cfg(windows)]
fn fetch_youtube_thumbnail_ytdlp(
    req: &HdCoverRequest,
    queries: &[String],
    stop_flag: &AtomicBool,
) -> Option<Vec<u8>> {
    let ytdlp = find_external_ytdlp()?;
    let mut best: Option<(f64, String)> = None;

    for query in queries {
        if stop_flag.load(Ordering::Acquire) {
            return None;
        }
        let mut cmd = Command::new(&ytdlp);
        cmd.env("PYTHONUTF8", "1")
            .env("PYTHONIOENCODING", "utf-8")
            .args([
                "--no-warnings",
                "--no-playlist",
                "--flat-playlist",
                "--socket-timeout",
                "5",
                "--dump-json",
                &format!("ytsearch5:{query}"),
            ]);
        let Some(raw) = run_command_bounded(cmd, YTDLP_TIMEOUT, 2 * 1024 * 1024, stop_flag) else {
            continue;
        };
        let stdout = String::from_utf8_lossy(&raw);

        for line in stdout.lines() {
            let Ok(v) = serde_json::from_str::<Value>(line) else {
                continue;
            };
            let Some(id) = v.get("id").and_then(Value::as_str) else {
                continue;
            };
            if !is_valid_yt_id(id) {
                continue;
            }
            let cand_title = v.get("title").and_then(Value::as_str).unwrap_or("");
            let cand_channel = v
                .get("channel")
                .or_else(|| v.get("uploader"))
                .and_then(Value::as_str)
                .unwrap_or("");
            let cand_dur = v.get("duration").and_then(Value::as_f64).unwrap_or(0.0);

            let score = score_candidate(req, cand_title, cand_channel, "", cand_dur);
            if score >= 0.45 && best.as_ref().is_none_or(|(s, _)| score > *s) {
                best = Some((score, id.to_string()));
            }
        }
        if best.is_some() {
            break;
        }
    }

    let (_, video_id) = best?;
    download_best_yt_thumbnail(&video_id, stop_flag, stop_flag)
}

#[cfg(windows)]
fn fetch_itunes_artwork(
    req: &HdCoverRequest,
    query: &str,
    stop_flag: &AtomicBool,
    cancel_flag: &AtomicBool,
) -> Option<Vec<u8>> {
    let encoded = url_encode(query);
    let mut best: Option<(f64, String)> = None;

    // Query Vietnam storefront first (vastly better coverage for V-Pop / Vietnamese songs),
    // then fall back to global storefront if no strong match is found (unless yt-fast already won).
    for url in [
        format!("https://itunes.apple.com/search?country=VN&term={encoded}&entity=song&limit=5"),
        format!("https://itunes.apple.com/search?term={encoded}&entity=song&limit=5"),
    ] {
        if stop_flag.load(Ordering::Acquire) || cancel_flag.load(Ordering::Acquire) {
            return None;
        }
        let Some(json_bytes) = curl_download_cancelable(&url, 4, stop_flag, cancel_flag) else {
            continue;
        };
        let Ok(root) = serde_json::from_slice::<Value>(&json_bytes) else {
            continue;
        };
        let Some(results) = root.get("results").and_then(Value::as_array) else {
            continue;
        };
        for item in results {
            let cand_title = item.get("trackName").and_then(Value::as_str).unwrap_or("");
            let cand_artist = item.get("artistName").and_then(Value::as_str).unwrap_or("");
            let cand_album = item
                .get("collectionName")
                .and_then(Value::as_str)
                .unwrap_or("");
            let cand_dur = item
                .get("trackTimeMillis")
                .and_then(Value::as_f64)
                .unwrap_or(0.0)
                / 1000.0;
            let Some(art_url) = item.get("artworkUrl100").and_then(Value::as_str) else {
                continue;
            };
            // Require a strong title + artist match on iTunes so we never show another song's cover.
            let score = score_candidate(req, cand_title, cand_artist, cand_album, cand_dur);
            if score >= 0.85 && best.as_ref().is_none_or(|(s, _)| score > *s) {
                let hd_url = art_url
                    .replace("100x100bb.jpg", "1000x1000bb.jpg")
                    .replace("100x100bb.png", "1000x1000bb.png");
                best = Some((score, hd_url));
            }
        }
        if best.is_some() {
            break;
        }
    }

    let (_, hd_url) = best?;
    let bytes = curl_download_cancelable(&hd_url, 5, stop_flag, cancel_flag)?;
    is_hd_image(&bytes).then_some(bytes)
}

#[cfg(windows)]
fn score_candidate(
    req: &HdCoverRequest,
    cand_title: &str,
    cand_artist: &str,
    cand_album: &str,
    cand_dur: f64,
) -> f64 {
    let title_score = token_overlap(&req.title, cand_title);
    let artist_score = if req.artist.trim().is_empty() {
        0.5
    } else {
        token_overlap(&req.artist, cand_artist).max(token_overlap(&req.artist, cand_title))
    };

    let mut score = title_score * 0.72 + artist_score * 0.28;
    if !req.album.trim().is_empty() && !cand_album.trim().is_empty() {
        score += token_overlap(&req.album, cand_album) * 0.10;
    }

    // Strongly penalize karaoke/beat/remix/cover/teaser uploads unless the user actually asked for them.
    let req_low = format!("{} {}", req.title, req.artist).to_lowercase();
    let cand_low = format!("{cand_title} {cand_artist}").to_lowercase();
    const PENALTY_TERMS: &[&str] = &[
        "karaoke",
        "beat gốc",
        "hạ tông",
        "instrumental",
        "remix",
        "nightcore",
        "slowed",
        "sped up",
        "8d audio",
        "teaser",
        "trailer",
        "reaction",
        "tutorial",
        "lyric video",
        "subtitles",
        "cover",
    ];
    for term in PENALTY_TERMS {
        if cand_low.contains(term) && !req_low.contains(term) {
            score -= 0.65;
        }
    }

    // Mild preference for official artist / topic releases.
    if cand_low.contains("official") || cand_low.contains(" - topic") || cand_low.contains("vevo") {
        score += 0.15;
    }

    if req.duration_sec > 5.0 && cand_dur > 5.0 {
        let diff = (req.duration_sec - cand_dur).abs();
        if diff <= 3.0 {
            score += 0.30;
        } else if diff <= 8.0 {
            score += 0.18;
        } else if diff > 45.0 {
            score -= 0.45;
        }
    }
    score
}

#[cfg(windows)]
fn token_overlap(a: &str, b: &str) -> f64 {
    let ta: HashSet<String> = normalize_tokens(a);
    let tb: HashSet<String> = normalize_tokens(b);
    if ta.is_empty() || tb.is_empty() {
        return 0.0;
    }
    let hits = ta.iter().filter(|t| tb.contains(*t)).count();
    hits as f64 / ta.len().min(tb.len()).max(1) as f64
}

#[cfg(windows)]
fn normalize_tokens(s: &str) -> HashSet<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|w| !w.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

#[cfg(windows)]
fn run_command_bounded_cancelable_any(
    mut cmd: Command,
    timeout: Duration,
    max_bytes: usize,
    stop_flag: &AtomicBool,
    cancel_a: &AtomicBool,
    cancel_b: &AtomicBool,
) -> Option<Vec<u8>> {
    let mut child = cmd
        .creation_flags(CREATE_NO_WINDOW)
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .stdout(Stdio::piped())
        .spawn()
        .ok()?;
    let mut stdout = child.stdout.take()?;
    let reader = thread::spawn(move || {
        let mut buf = Vec::new();
        let mut chunk = [0u8; 8192];
        while let Ok(n) = stdout.read(&mut chunk) {
            if n == 0 {
                break;
            }
            if buf.len().saturating_add(n) > max_bytes {
                buf.clear();
                break;
            }
            buf.extend_from_slice(&chunk[..n]);
        }
        buf
    });

    let started = Instant::now();
    let deadline = started + timeout;
    let exited_ok = loop {
        let now = Instant::now();
        if stop_flag.load(Ordering::Acquire)
            || cancel_a.load(Ordering::Acquire)
            || cancel_b.load(Ordering::Acquire)
            || now >= deadline
        {
            let _ = child.kill();
            let _ = child.wait();
            return None;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => {
                let sleep_for = if now.saturating_duration_since(started) < Duration::from_millis(80)
                {
                    Duration::from_millis(2)
                } else {
                    Duration::from_millis(8)
                };
                thread::sleep(sleep_for);
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
        }
    };

    let bytes = reader.join().ok()?;
    if exited_ok && !bytes.is_empty() {
        Some(bytes)
    } else {
        None
    }
}

#[cfg(windows)]
fn curl_download_cancelable_any(
    url: &str,
    max_time_sec: u32,
    stop_flag: &AtomicBool,
    cancel_a: &AtomicBool,
    cancel_b: &AtomicBool,
) -> Option<Vec<u8>> {
    if !url.starts_with("https://") {
        return None;
    }
    let curl = Path::new(r"C:\Windows\System32\curl.exe");
    let exe = if curl.is_file() {
        curl
    } else {
        Path::new("curl.exe")
    };
    let mut cmd = Command::new(exe);
    cmd.args([
        "-fsSL",
        "--compressed",
        "--max-time",
        &max_time_sec.to_string(),
        "--max-filesize",
        &MAX_IMAGE_BYTES.to_string(),
        url,
    ]);
    run_command_bounded_cancelable_any(
        cmd,
        CURL_TIMEOUT,
        MAX_IMAGE_BYTES,
        stop_flag,
        cancel_a,
        cancel_b,
    )
}

#[cfg(windows)]
fn curl_download_cancelable(
    url: &str,
    max_time_sec: u32,
    stop_flag: &AtomicBool,
    cancel_flag: &AtomicBool,
) -> Option<Vec<u8>> {
    curl_download_cancelable_any(url, max_time_sec, stop_flag, cancel_flag, cancel_flag)
}

#[cfg(windows)]
fn curl_get_html(
    url: &str,
    max_time_sec: u32,
    stop_flag: &AtomicBool,
    cancel_flag: &AtomicBool,
) -> Option<Vec<u8>> {
    if !url.starts_with("https://") {
        return None;
    }
    let curl = Path::new(r"C:\Windows\System32\curl.exe");
    let exe = if curl.is_file() {
        curl
    } else {
        Path::new("curl.exe")
    };
    let mut cmd = Command::new(exe);
    cmd.args([
        "-fsSL",
        "--compressed",
        "--max-time",
        &max_time_sec.to_string(),
        "--max-filesize",
        "4194304",
        "-A",
        YT_USER_AGENT,
        "-H",
        "Accept-Language: vi,en;q=0.8",
        url,
    ]);
    run_command_bounded_cancelable(cmd, Duration::from_secs(max_time_sec as u64 + 1), 4 * 1024 * 1024, stop_flag, cancel_flag)
}

#[cfg(windows)]
fn is_valid_image(bytes: &[u8]) -> bool {
    if bytes.len() < MIN_IMAGE_BYTES || bytes.len() > MAX_IMAGE_BYTES {
        return false;
    }
    is_jpeg(bytes) || is_png(bytes) || is_webp(bytes)
}

#[cfg(windows)]
fn is_hd_image(bytes: &[u8]) -> bool {
    if !is_valid_image(bytes) {
        return false;
    }
    if let Some((w, h)) = image_dimensions(bytes) {
        w.min(h) >= MIN_HD_SHORT_SIDE
    } else {
        true
    }
}

#[cfg(windows)]
fn is_jpeg(b: &[u8]) -> bool {
    b.len() >= 3 && b[0] == 0xFF && b[1] == 0xD8 && b[2] == 0xFF
}

#[cfg(windows)]
fn is_png(b: &[u8]) -> bool {
    b.len() >= 8 && &b[0..8] == b"\x89PNG\r\n\x1a\n"
}

#[cfg(windows)]
fn is_webp(b: &[u8]) -> bool {
    b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP"
}

#[cfg(windows)]
fn image_dimensions(b: &[u8]) -> Option<(u32, u32)> {
    if is_png(b) && b.len() >= 24 {
        let w = u32::from_be_bytes([b[16], b[17], b[18], b[19]]);
        let h = u32::from_be_bytes([b[20], b[21], b[22], b[23]]);
        return Some((w, h));
    }
    if is_jpeg(b) {
        let mut i = 2usize;
        while i + 9 < b.len() {
            if b[i] != 0xFF {
                i += 1;
                continue;
            }
            while i < b.len() && b[i] == 0xFF {
                i += 1;
            }
            if i >= b.len() {
                break;
            }
            let marker = b[i];
            i += 1;
            if matches!(marker, 0xD8 | 0xD9 | 0x01) || (0xD0..=0xD7).contains(&marker) {
                continue;
            }
            if i + 2 > b.len() {
                break;
            }
            let seg_len = u16::from_be_bytes([b[i], b[i + 1]]) as usize;
            if seg_len < 2 || i + seg_len > b.len() {
                break;
            }
            if matches!(
                marker,
                0xC0 | 0xC1 | 0xC2 | 0xC3 | 0xC5 | 0xC6 | 0xC7 | 0xC9 | 0xCA | 0xCB | 0xCD | 0xCE | 0xCF
            ) && seg_len >= 7
            {
                let h = u16::from_be_bytes([b[i + 3], b[i + 4]]) as u32;
                let w = u16::from_be_bytes([b[i + 5], b[i + 6]]) as u32;
                return Some((w, h));
            }
            i += seg_len;
        }
    }
    None
}

#[cfg(windows)]
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for byte in s.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(byte as char);
            }
            b' ' => out.push('+'),
            _ => {
                use std::fmt::Write;
                let _ = write!(&mut out, "%{byte:02X}");
            }
        }
    }
    out
}

#[cfg(windows)]
fn fnv1a_64(s: &str) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in s.bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0100_0000_01b3);
    }
    hash
}
