//! Personal YouTube HD thumbnail & smart query-cleaning module for `frame-rust`.
//!
//! Kept in its own isolated file so rebasing onto future upstream releases causes minimal
//! conflicts. Queries `ytInitialData` directly in parallel with Apple iTunes, skips `yt-dlp`
//! fallback (0/102 hits in real usage logs while adding 6–10s stalls on misses), and writes
//! diagnostic lines to `<app_dir>\logs\hd-cover.log` only when `FRAME_HD_COVER_LOG=1`.

use std::env;
use std::fs::{self, OpenOptions};
use std::io::{Read, Write};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use serde_json::Value;

use crate::hd_cover::{HdCoverRequest, is_hd_image, score_candidate_yt, url_encode};

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
const MAX_IMAGE_BYTES: usize = 8 * 1024 * 1024;
const MAX_HTML_BYTES: usize = 4 * 1024 * 1024;
const MAX_LOG_BYTES: u64 = 128 * 1024;
const CURL_TIMEOUT: Duration = Duration::from_secs(5);
const YT_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AllowedYtHost {
    SearchHtml,
    ThumbnailCdn,
}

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

pub(crate) fn portable_cache_dir() -> Option<PathBuf> {
    let dir = app_root_dir()?.join("cache").join("hd_covers");
    fs::create_dir_all(&dir).ok()?;
    Some(dir)
}

fn format_utc_timestamp() -> String {
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0);
    let days = (secs / 86_400) as i64;
    let sod = secs % 86_400;
    let (hh, mm, ss) = (sod / 3600, (sod % 3600) / 60, sod % 60);
    // Howard Hinnant's civil_from_days (days since 1970-01-01).
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = y + i64::from(m <= 2);
    format!("{y:04}-{m:02}-{d:02}T{hh:02}:{mm:02}:{ss:02}Z")
}

fn hd_log_enabled() -> bool {
    static ENABLED: OnceLock<bool> = OnceLock::new();
    *ENABLED.get_or_init(|| {
        env::var("FRAME_HD_COVER_LOG").is_ok_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
    })
}

fn log_hd_event(message: &str) {
    if !hd_log_enabled() {
        return;
    }
    let Some(app_root) = app_root_dir() else {
        return;
    };
    let log_dir = app_root.join("logs");
    if fs::create_dir_all(&log_dir).is_err() {
        return;
    }
    let log_path = log_dir.join("hd-cover.log");
    if fs::metadata(&log_path).is_ok_and(|m| m.len() > MAX_LOG_BYTES) {
        let prev = log_dir.join("hd-cover.prev.log");
        let _ = fs::rename(&log_path, &prev);
    }
    if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(&log_path) {
        let _ = writeln!(file, "[{}] {message}", format_utc_timestamp());
    }
}

pub(crate) fn should_skip_personal_lookup(req: &HdCoverRequest) -> bool {
    let src = req.source_app_id.to_ascii_lowercase();
    let artist = req.artist.to_lowercase();
    let title = req.title.to_lowercase();
    if src.contains("tiktok")
        || artist.contains("storage.googleapiscdn.com")
        || artist.contains("googleapis.com")
    {
        return true;
    }
    if title.contains("#shorts")
        || title.contains("#shortvideo")
        || title.contains("#tiktok")
        || title.contains("dailyvlog")
    {
        return true;
    }
    req.duration_sec > 600.0 && (title.contains("hd-vietsub") || title.contains("tập "))
}

pub(crate) fn fetch_with_youtube_race<F>(
    req: &HdCoverRequest,
    stop_flag: &AtomicBool,
    itunes_fn: F,
) -> Option<Vec<u8>>
where
    F: Fn(&str, &AtomicBool) -> Option<Vec<u8>> + Sync,
{
    let started = Instant::now();
    let queries = build_search_queries(req);
    if queries.is_empty() || stop_flag.load(Ordering::Acquire) {
        return None;
    }
    let itunes_query = select_itunes_query(&queries);

    let (source_tag, res) = if !looks_like_youtube_only_upload(req) {
        let itunes_done = AtomicBool::new(false);
        let yt_done = AtomicBool::new(false);
        let (it_res, yt_res) = thread::scope(|s| {
            let it_handle = s.spawn(|| {
                let r = itunes_fn(&itunes_query, &yt_done);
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
            ("miss", None)
        }
    } else if let Some(bytes) = fetch_youtube_thumbnail_fast(req, &queries, stop_flag, stop_flag) {
        ("yt-fast", Some(bytes))
    } else if should_skip_itunes_fallback(req) {
        ("miss", None)
    } else {
        ("itunes", itunes_fn(&itunes_query, stop_flag))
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
                "MISS in {elapsed_ms}ms | queries={queries:?} | dur={:.0}s | src={} | title='{}' | artist='{}'",
                req.duration_sec,
                req.source_app_id,
                req.title.trim(),
                req.artist.trim()
            ));
        }
    }
    res
}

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
    YT_HINTS.iter().any(|h| hay.contains(h)) || req.duration_sec > 600.0 || req.artist.contains('/')
}

fn should_skip_itunes_fallback(req: &HdCoverRequest) -> bool {
    if req.duration_sec > 600.0 {
        return true;
    }
    let hay = format!("{} {}", req.title, req.artist).to_lowercase();
    hay.split(|c: char| !c.is_alphanumeric())
        .any(|tok| matches!(tok, "playlist" | "mix"))
}

pub(crate) fn select_itunes_query(queries: &[String]) -> String {
    queries.first().cloned().unwrap_or_default()
}

/// Normalizes pipe/dash/Korean-pipe separators, strips brackets and standalone video noise
/// phrases, and builds deduplicated search queries without repeating the uploader channel name.
pub(crate) fn build_search_queries(req: &HdCoverRequest) -> Vec<String> {
    let raw_title = req.title.trim();
    if raw_title.is_empty() {
        return Vec::new();
    }

    let mut segments = split_clean_segments(raw_title);
    while segments.len() > 1 && is_noise_segment(&segments[0]) {
        segments.remove(0);
    }
    let clean_artist = sanitize_artist_field(req.artist.trim());
    let mut queries = Vec::new();
    let mut push_unique = |q: String| {
        let q = q.split_whitespace().collect::<Vec<_>>().join(" ");
        if !q.is_empty() && !queries.iter().any(|e: &String| e.eq_ignore_ascii_case(&q)) {
            queries.push(q);
        }
    };

    if segments.len() >= 2 {
        let head = &segments[0];
        let second = &segments[1];
        let head_low = head.to_lowercase();
        let artist_low = clean_artist.to_lowercase();
        // Keep clean title segments first so uploader channels (e.g. "7clouds") do not poison
        // iTunes Search when the title already includes "Artist - Song".
        push_unique(format!("{head} {second}"));
        if !clean_artist.is_empty()
            && !head_low.contains(&artist_low)
            && !second.to_lowercase().contains(&artist_low)
        {
            push_unique(format!("{head} {second} {clean_artist}"));
        }
        if !clean_artist.is_empty() && !head_low.contains(&artist_low) {
            push_unique(format!("{head} {clean_artist}"));
        }
        push_unique(head.clone());
    } else if let Some(base) = segments.first() {
        let base_low = base.to_lowercase();
        if !clean_artist.is_empty() && !base_low.contains(&clean_artist.to_lowercase()) {
            push_unique(format!("{base} {clean_artist}"));
        }
        push_unique(base.clone());
    }

    queries.truncate(2);
    queries
}

fn is_noise_segment(seg: &str) -> bool {
    const TAGS: &[&str] = &[
        "viral",
        "clip",
        "live",
        "mv",
        "pv",
        "official",
        "audio",
        "video",
        "lyric",
        "lyrics",
        "full",
        "hd",
        "4k",
        "vietsub",
        "karaoke",
        "short",
        "shorts",
        "teaser",
        "fancam",
        "perf",
        "performance",
    ];
    let mut saw_token = false;
    for tok in seg
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .filter(|t| !t.is_empty())
    {
        saw_token = true;
        if !TAGS.contains(&tok) {
            return false;
        }
    }
    saw_token
}

pub(crate) fn clean_title_for_matching(raw: &str) -> String {
    let segments = split_clean_segments(raw);
    if segments.is_empty() {
        raw.trim().to_string()
    } else {
        segments.join(" ")
    }
}

fn split_clean_segments(raw: &str) -> Vec<String> {
    let no_brackets = strip_noise_brackets(raw);
    let source = if no_brackets.is_empty() {
        raw
    } else {
        no_brackets.as_str()
    };
    let normalized = source
        .replace(['|', '｜', '‖', 'ㅣ', '•', '·', '／'], " \x1f ")
        .replace(" - ", " \x1f ")
        .replace(" – ", " \x1f ")
        .replace(" — ", " \x1f ")
        .replace(" // ", " \x1f ");

    let mut out = Vec::new();
    for part in normalized.split('\x1f') {
        let cleaned = strip_noise_phrases(part);
        if !cleaned.is_empty() {
            out.push(cleaned);
        }
    }
    out
}

fn strip_noise_phrases(seg: &str) -> String {
    let mut words: Vec<&str> = seg.split_whitespace().collect();
    const PHRASES: &[&[&str]] = &[
        &["official", "music", "video"],
        &["official", "lyric", "video"],
        &["official", "audio"],
        &["official", "video"],
        &["official", "mv"],
        &["music", "video"],
        &["lyric", "video"],
        &["mv", "chính", "thức"],
        &["lyrics"],
        &["m/v"],
    ];
    let mut changed = true;
    while changed && !words.is_empty() {
        changed = false;
        for phrase in PHRASES {
            if words.len() >= phrase.len() {
                let start = words.len() - phrase.len();
                // Compare word-by-word lowercased so byte-length changes (e.g. 'İ', 'K') never
                // panic or corrupt slices of the original string.
                if words[start..]
                    .iter()
                    .zip(phrase.iter())
                    .all(|(w, pw)| w.to_lowercase() == *pw)
                {
                    words.truncate(start);
                    changed = true;
                    break;
                }
            }
        }
    }
    words.join(" ")
}

fn sanitize_artist_field(raw: &str) -> String {
    let mut end = raw.len();
    for sep in [" - ", " – ", " — ", " | ", "|", "｜", "•", "·", ","] {
        if let Some(pos) = raw.find(sep) {
            end = end.min(pos);
        }
    }
    raw[..end]
        .split_whitespace()
        .filter(|tok| {
            let low = tok.to_ascii_lowercase();
            let is_date = tok.contains('/')
                || (tok.len() == 4 && tok.bytes().all(|b| b.is_ascii_digit()))
                || (tok.bytes().filter(|b| *b == b'.').count() >= 2
                    && tok.bytes().all(|b| b.is_ascii_digit() || b == b'.'));
            !is_date && !tok.starts_with('#') && low != "official"
        })
        .collect::<Vec<_>>()
        .join(" ")
}

fn is_noise_lenticular_content(inner: &str) -> bool {
    const NOISE_TOKENS: &[&str] = &[
        "mv", "official", "lyrics", "audio", "full", "pv", "live", "hd", "4k", "playlist",
        "vietsub", "karaoke", "short", "shorts",
    ];
    if inner.contains("歌詞") {
        return true;
    }
    inner
        .to_lowercase()
        .split(|c: char| !c.is_alphanumeric())
        .any(|tok| NOISE_TOKENS.contains(&tok))
}

fn strip_noise_brackets(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut depth = 0u32;
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '[' | '(' => depth = depth.saturating_add(1),
            ']' | ')' => depth = depth.saturating_sub(1),
            // CJK corner quotes routinely carry the actual song/artist title.
            '「' | '」' | '『' | '』' if depth == 0 => out.push(' '),
            '【' if depth == 0 => {
                let mut inner = String::new();
                let mut nested = 1u32;
                let mut closed = false;
                for c in chars.by_ref() {
                    if c == '【' {
                        nested += 1;
                        inner.push(c);
                    } else if c == '】' {
                        nested -= 1;
                        if nested == 0 {
                            closed = true;
                            break;
                        }
                        inner.push(c);
                    } else {
                        inner.push(c);
                    }
                }
                if !closed || !is_noise_lenticular_content(&inner) {
                    out.push(' ');
                    for c in inner.chars() {
                        match c {
                            '「' | '」' | '『' | '』' => out.push(' '),
                            _ => out.push(c),
                        }
                    }
                    out.push(' ');
                }
            }
            '】' if depth == 0 => out.push(' '),
            _ if depth == 0 => out.push(ch),
            _ => {}
        }
    }
    out.split_whitespace().collect::<Vec<_>>().join(" ")
}

fn fetch_youtube_thumbnail_fast(
    req: &HdCoverRequest,
    queries: &[String],
    stop_flag: &AtomicBool,
    cancel_flag: &AtomicBool,
) -> Option<Vec<u8>> {
    let mut best: Option<(f64, String)> = None;

    for query in queries.iter().take(2) {
        if stop_flag.load(Ordering::Acquire) || cancel_flag.load(Ordering::Acquire) {
            return None;
        }
        let encoded = url_encode(query);
        let url = format!("https://www.youtube.com/results?search_query={encoded}");
        let Some(html_bytes) = curl_get_yt(
            &url,
            AllowedYtHost::SearchHtml,
            3,
            true,
            stop_flag,
            cancel_flag,
        ) else {
            continue;
        };
        let html = String::from_utf8_lossy(&html_bytes);
        for (id, title, channel, dur) in parse_yt_initial_data_videos(&html) {
            let score = score_candidate_yt(req, &title, &channel, dur);
            if score >= 0.65 && best.as_ref().is_none_or(|(s, _)| score > *s) {
                best = Some((score, id));
            }
        }
        if best.as_ref().is_some_and(|(s, _)| *s >= 0.85) {
            break;
        }
    }

    let (_, video_id) = best?;
    download_best_yt_thumbnail(&video_id, stop_flag, cancel_flag)
}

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
        .pointer(
            "/contents/twoColumnSearchResultsRenderer/primaryContents/sectionListRenderer/contents",
        )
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

fn is_valid_yt_id(id: &str) -> bool {
    id.len() == 11
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn download_best_yt_thumbnail(
    video_id: &str,
    stop_flag: &AtomicBool,
    cancel_flag: &AtomicBool,
) -> Option<Vec<u8>> {
    if stop_flag.load(Ordering::Acquire) || cancel_flag.load(Ordering::Acquire) {
        return None;
    }
    let url_max = format!("https://i.ytimg.com/vi/{video_id}/maxresdefault.jpg");
    let url_hq = format!("https://i.ytimg.com/vi/{video_id}/hq720.jpg");
    let url_sd = format!("https://i.ytimg.com/vi/{video_id}/sddefault.jpg");
    let got_max = AtomicBool::new(false);
    let (res_max, res_hq) = thread::scope(|s| {
        let h_max = s.spawn(|| {
            let b = curl_get_yt(
                &url_max,
                AllowedYtHost::ThumbnailCdn,
                4,
                false,
                stop_flag,
                cancel_flag,
            )
            .filter(|b| is_hd_image(b));
            if b.is_some() {
                got_max.store(true, Ordering::Release);
            }
            b
        });
        let h_hq = s.spawn(|| {
            curl_get_yt_any(
                &url_hq,
                AllowedYtHost::ThumbnailCdn,
                4,
                false,
                stop_flag,
                cancel_flag,
                &got_max,
            )
            .filter(|b| is_hd_image(b))
        });
        (h_max.join().ok().flatten(), h_hq.join().ok().flatten())
    });
    res_max.or(res_hq).or_else(|| {
        curl_get_yt(
            &url_sd,
            AllowedYtHost::ThumbnailCdn,
            4,
            false,
            stop_flag,
            cancel_flag,
        )
        .filter(|b| is_hd_image(b))
    })
}

fn is_allowed_yt_url(url: &str, kind: AllowedYtHost) -> bool {
    let Some(rest) = url.strip_prefix("https://") else {
        return false;
    };
    if url
        .chars()
        .any(|c| c.is_control() || c.is_whitespace() || c == '\\')
    {
        return false;
    }
    let authority_end = rest.find(['/', '?', '#']).unwrap_or(rest.len());
    let authority = &rest[..authority_end];
    if authority.is_empty() || authority.contains('@') || authority.contains(':') {
        return false;
    }
    let host = authority.to_ascii_lowercase();
    match kind {
        AllowedYtHost::SearchHtml => host == "www.youtube.com",
        AllowedYtHost::ThumbnailCdn => host == "i.ytimg.com",
    }
}

fn curl_get_yt(
    url: &str,
    kind: AllowedYtHost,
    max_time_sec: u32,
    is_html: bool,
    stop_flag: &AtomicBool,
    cancel_flag: &AtomicBool,
) -> Option<Vec<u8>> {
    curl_get_yt_any(
        url,
        kind,
        max_time_sec,
        is_html,
        stop_flag,
        cancel_flag,
        cancel_flag,
    )
}

fn curl_get_yt_any(
    url: &str,
    kind: AllowedYtHost,
    max_time_sec: u32,
    is_html: bool,
    stop_flag: &AtomicBool,
    cancel_a: &AtomicBool,
    cancel_b: &AtomicBool,
) -> Option<Vec<u8>> {
    if !is_allowed_yt_url(url, kind) {
        return None;
    }
    let max_bytes = if is_html {
        MAX_HTML_BYTES
    } else {
        MAX_IMAGE_BYTES
    };
    let curl = Path::new(r"C:\Windows\System32\curl.exe");
    let exe = if curl.is_file() {
        curl
    } else {
        Path::new("curl.exe")
    };
    let mut cmd = Command::new(exe);
    cmd.args([
        "-fsSL",
        "--proto",
        "=https",
        "--proto-redir",
        "=https",
        "--max-redirs",
        "3",
        "--compressed",
        "--max-time",
        &max_time_sec.to_string(),
        "--max-filesize",
        &max_bytes.to_string(),
    ]);
    if is_html {
        cmd.args(["-A", YT_USER_AGENT, "-H", "Accept-Language: vi,en;q=0.8"]);
    }
    cmd.args(["--", url]);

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
    let deadline = started + CURL_TIMEOUT;
    let exited_ok = loop {
        let now = Instant::now();
        if stop_flag.load(Ordering::Acquire)
            || cancel_a.load(Ordering::Acquire)
            || cancel_b.load(Ordering::Acquire)
            || now >= deadline
        {
            let _ = child.kill();
            let _ = child.wait();
            let _ = reader.join();
            return None;
        }
        match child.try_wait() {
            Ok(Some(status)) => break status.success(),
            Ok(None) => {
                let sleep_for =
                    if now.saturating_duration_since(started) < Duration::from_millis(80) {
                        Duration::from_millis(2)
                    } else {
                        Duration::from_millis(8)
                    };
                thread::sleep(sleep_for);
            }
            Err(_) => {
                let _ = child.kill();
                let _ = child.wait();
                let _ = reader.join();
                return None;
            }
        }
    };

    let bytes = reader.join().ok()?;
    (exited_ok && !bytes.is_empty()).then_some(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn req(title: &str, artist: &str, duration_sec: f64) -> HdCoverRequest {
        HdCoverRequest {
            track_key: "k".to_string(),
            source_app_id: "Chrome".to_string(),
            title: title.to_string(),
            artist: artist.to_string(),
            album: String::new(),
            duration_sec,
        }
    }

    #[test]
    fn cleans_pipe_endash_and_korean_pipe_titles_without_duplicating_artist() {
        let q1 = build_search_queries(&req(
            "Chúng Ta Không Thuộc Về Nhau | Official Music Video | Sơn Tùng M-TP",
            "Sơn Tùng M-TP Official",
            242.0,
        ));
        assert_eq!(q1[0], "Chúng Ta Không Thuộc Về Nhau Sơn Tùng M-TP");
        assert!(!q1[0].contains('|'));
        assert!(!q1[0].to_lowercase().contains("official music video"));

        let q2 = build_search_queries(&req(
            "Dandadan – Otonoke bản Lofi ダンダダン",
            "Mugen lofi",
            202.0,
        ));
        assert!(q2[0].contains("Dandadan") && q2[0].contains("Otonoke"));
        assert!(!q2[0].contains('–'));

        let q3 = build_search_queries(&req(
            "Đứa Con Của Thời Tiết × Nhạc giao hưởng ㅣ [𝙋𝙡𝙖𝙮𝙡𝙞𝙨𝙩]",
            "S3O",
            5245.0,
        ));
        assert!(!q3[0].contains('ㅣ'));
        assert!(q3[0].contains("S3O"));

        let q4 = build_search_queries(&req("M83 - Midnight City (Official)", "SomeChannel", 243.0));
        assert_eq!(select_itunes_query(&q4), "M83 Midnight City");
    }

    #[test]
    fn validates_yt_urls_strictly_and_skips_vlogs_and_shorts() {
        assert!(is_allowed_yt_url(
            "https://www.youtube.com/results?search_query=m83",
            AllowedYtHost::SearchHtml
        ));
        assert!(is_allowed_yt_url(
            "https://i.ytimg.com/vi/dQw4w9WgXcQ/maxresdefault.jpg",
            AllowedYtHost::ThumbnailCdn
        ));
        assert!(!is_allowed_yt_url(
            "http://i.ytimg.com/vi/dQw4w9WgXcQ/maxresdefault.jpg",
            AllowedYtHost::ThumbnailCdn
        ));
        assert!(!is_allowed_yt_url(
            "https://www.youtube.com@evil.com/results?search_query=x",
            AllowedYtHost::SearchHtml
        ));
        assert!(should_skip_personal_lookup(&req(
            "(DailyVlog #17) Hà Nội",
            "MixiGaming",
            2800.0
        )));
        assert!(!should_skip_personal_lookup(&req(
            "【imase】NIGHT DANCER",
            "imase",
            210.0
        )));
    }

    #[test]
    fn strip_noise_phrases_handles_utf8_case_folding_length_changes() {
        assert_eq!(strip_noise_phrases("İ official video"), "İ");
        assert_eq!(strip_noise_phrases("aK official video"), "aK");
        assert_eq!(strip_noise_phrases("Song Official Music Video"), "Song");
        assert_eq!(strip_noise_phrases("Official MV"), "");
    }

    #[test]
    fn preserves_cjk_quotes_non_noise_lenticular_brackets_and_fullwidth_slash() {
        assert_eq!(strip_noise_brackets("Superfly「花蔭」"), "Superfly 花蔭");
        assert_eq!(
            strip_noise_brackets("【imase】NIGHT DANCER"),
            "imase NIGHT DANCER"
        );
        assert_eq!(
            strip_noise_brackets("【Official MV】YOASOBI「アイドル」"),
            "YOASOBI アイドル"
        );
        assert_eq!(
            strip_noise_brackets("【歌詞】米津玄師『Lemon』"),
            "米津玄師 Lemon"
        );

        let q_slash = build_search_queries(&req("Superfly「花蔭」／Official Video", "", 210.0));
        assert_eq!(q_slash[0], "Superfly 花蔭");

        let q_lead_noise =
            build_search_queries(&req("VIRAL CLIP - Artist - Song", "Uploader", 200.0));
        assert_eq!(q_lead_noise[0], "Artist Song");

        let q_collab = build_search_queries(&req("Artist A × Artist B - Song", "", 200.0));
        assert!(q_collab[0].contains('×'));

        assert!(should_skip_itunes_fallback(&req("Long Mix", "DJ", 900.0)));
        assert!(should_skip_itunes_fallback(&req(
            "Chill Playlist",
            "Ch",
            180.0
        )));
        assert!(!should_skip_itunes_fallback(&req("Remix", "Artist", 210.0)));
    }
}
