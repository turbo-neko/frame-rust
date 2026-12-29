//! Native low-power Now Playing / Music wallpaper CLI runner (`run-music`).
//!
//! Follows Spotify, Apple Music, or any active media session (Windows SMTC, MPRIS on Linux) with
//! its album art and an optional loopback FFT: no web view and no video decoding. When the
//! visualizer is disabled, audio capture is never even started. On Linux album art may be
//! downloaded from the `https` URL the player names, and the on-desktop buttons are not shown,
//! as wallpaper windows get no clicks there.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

use frame_audio::{
    MediaSourceFilter, MediaTransportCommand, SmtcMediaMonitor, WasapiLoopbackCapture,
};
use frame_desktop_host::{
    DesktopHost, DesktopHostConfig, FullscreenPauseScope, PausePolicy, SurfaceCompositionHint,
    SystemTrayIcon, TrayCommand, enable_per_monitor_dpi_awareness, trim_process_working_set,
};
use frame_render::{
    GpuContext, GpuContextConfig, GpuPowerProfile, GraphicsBackendPreference, MusicBackdropStyle,
    MusicControlButton, MusicRenderConfig, MusicRenderer, MusicVisualizerStyle, RenderError,
    SceneMonitorSurface, SurfaceAcquireFailure,
};
use frame_scene::{AppSettings, MusicWallpaperConfig};

use crate::present_stall::PresentStalls;
use crate::{has_flag, install_ctrlc_flag, parse_opt_u64_flag, parse_str_flag};

/// Displays that did not get the newest frame, because they were paused or could not take it.
/// Without a visualizer nothing else would draw them once the change is over, and they would
/// keep showing the previous track.
#[derive(Debug, Default)]
struct OutdatedDisplays(HashSet<String>);

impl OutdatedDisplays {
    /// Records whether the display `name` got the current frame.
    fn record(&mut self, name: &str, drawn: bool) {
        if drawn {
            self.0.remove(name);
        } else {
            self.0.insert(name.to_string());
        }
    }

    /// Whether one of the `displays` that is not paused has to be drawn.
    fn due<'a>(
        &self,
        mut displays: impl Iterator<Item = &'a str>,
        is_paused: impl Fn(&str) -> bool,
    ) -> bool {
        displays.any(|name| self.0.contains(name) && !is_paused(name))
    }
}

struct MusicRenderBundle {
    // Drop surfaces & renderer before gpu!
    surfaces: HashMap<String, SceneMonitorSurface>,
    renderer: MusicRenderer,
    gpu: GpuContext,
}

impl MusicRenderBundle {
    fn build(
        host: &DesktopHost,
        gpu_cfg: GpuContextConfig,
        render_cfg: MusicRenderConfig,
        music: &MusicWallpaperConfig,
    ) -> Result<Self, String> {
        let instance = GpuContext::create_instance(gpu_cfg);
        let first_win = host
            .windows()
            .first()
            .ok_or_else(|| "no monitor windows created by DesktopHost".to_string())?;

        // SAFETY: `surfaces` are always dropped before `DesktopHost` drops windows.
        let first_surface =
            unsafe { crate::wallpaper_target(&instance, first_win) }.map_err(|e| e.to_string())?;
        let gpu = GpuContext::new(instance, first_surface.compatible_surface(), gpu_cfg)
            .map_err(|e| e.to_string())?;

        let mut surfaces = HashMap::new();
        let first_dev = first_win.monitor().device_name.clone();
        let first_ms = SceneMonitorSurface::new(
            &gpu,
            first_surface,
            first_win.monitor().bounds.width(),
            first_win.monitor().bounds.height(),
        )
        .map_err(|e| e.to_string())?;
        let target_format = first_ms.format();
        surfaces.insert(first_dev, first_ms);

        for win in host.windows().iter().skip(1) {
            let dev = win.monitor().device_name.clone();
            let mw = win.monitor().bounds.width().max(1);
            let mh = win.monitor().bounds.height().max(1);
            // SAFETY: `surfaces` are always dropped before `DesktopHost` drops windows.
            let surf = unsafe { crate::wallpaper_target(gpu.instance(), win) }
                .map_err(|e| e.to_string())?;
            let ms = SceneMonitorSurface::new(&gpu, surf, mw, mh).map_err(|e| e.to_string())?;
            surfaces.insert(dev, ms);
        }

        let mut renderer = MusicRenderer::new(&gpu, target_format, render_cfg);
        let screen_side = host
            .windows()
            .iter()
            .map(|w| w.monitor().bounds.width().max(w.monitor().bounds.height()))
            .max()
            .unwrap_or(1920);
        if let Err(err) = renderer.load_background(&gpu, music, screen_side) {
            tracing::warn!("Falling back to the built-in Music background: {err}");
        }
        trim_process_working_set();

        Ok(Self {
            surfaces,
            renderer,
            gpu,
        })
    }

    fn sync_with_host(&mut self, host: &DesktopHost) -> Result<(), String> {
        let active: HashMap<&str, (u32, u32)> = host
            .windows()
            .iter()
            .map(|w| {
                (
                    w.monitor().device_name.as_str(),
                    (
                        w.monitor().bounds.width().max(1),
                        w.monitor().bounds.height().max(1),
                    ),
                )
            })
            .collect();
        self.surfaces.retain(|k, _| active.contains_key(k.as_str()));
        for win in host.windows() {
            let dev = &win.monitor().device_name;
            let mw = win.monitor().bounds.width().max(1);
            let mh = win.monitor().bounds.height().max(1);
            if let Some(ms) = self.surfaces.get_mut(dev) {
                ms.resize(&self.gpu, mw, mh).map_err(|e| e.to_string())?;
            } else {
                // SAFETY: `surfaces` are dropped before `host`.
                let surf = unsafe { crate::wallpaper_target(self.gpu.instance(), win) }
                    .map_err(|e| e.to_string())?;
                let ms =
                    SceneMonitorSurface::new(&self.gpu, surf, mw, mh).map_err(|e| e.to_string())?;
                self.surfaces.insert(dev.clone(), ms);
            }
        }
        Ok(())
    }
}

fn resolve_music_config(
    args: &[String],
    saved: &MusicWallpaperConfig,
) -> (MediaSourceFilter, bool, MusicRenderConfig) {
    let source_filter = parse_str_flag(args, "--source")
        .map(MediaSourceFilter::parse)
        .unwrap_or_else(|| MediaSourceFilter::parse(&saved.source_filter));

    let exclude_browsers = if has_flag(args, "--exclude-browsers") {
        true
    } else if has_flag(args, "--include-browsers") {
        false
    } else {
        saved.exclude_browsers
    };

    let visualizer_enabled = if has_flag(args, "--no-visualizer") {
        false
    } else if has_flag(args, "--visualizer") {
        true
    } else {
        saved.visualizer_enabled
    };

    let visualizer_style = parse_str_flag(args, "--viz-style")
        .map(MusicVisualizerStyle::parse)
        .unwrap_or_else(|| MusicVisualizerStyle::parse(&saved.visualizer_style));

    let backdrop = parse_str_flag(args, "--backdrop")
        .map(MusicBackdropStyle::parse)
        .unwrap_or_else(|| MusicBackdropStyle::parse(&saved.backdrop_style));

    let show_album_art = if has_flag(args, "--no-art") {
        false
    } else if has_flag(args, "--art") {
        true
    } else {
        saved.show_album_art
    };

    let show_track_info = if has_flag(args, "--no-info") {
        false
    } else if has_flag(args, "--info") {
        true
    } else {
        saved.show_track_info
    };

    let show_progress = if has_flag(args, "--no-progress") {
        false
    } else if has_flag(args, "--progress") {
        true
    } else {
        saved.show_progress
    };

    // Buttons that cannot be clicked are not drawn.
    let show_controls = if cfg!(target_os = "linux") || has_flag(args, "--no-controls") {
        false
    } else if has_flag(args, "--controls") {
        true
    } else {
        saved.show_controls
    };

    (
        source_filter,
        exclude_browsers,
        MusicRenderConfig {
            backdrop,
            visualizer_enabled,
            visualizer_style,
            show_album_art,
            show_track_info,
            show_progress,
            show_controls,
        },
    )
}

#[cfg(windows)]
const HD_FALLBACK_TIMEOUT: Duration = Duration::from_millis(4000);
#[cfg(windows)]
const EMPTY_TRACK_GRACE: Duration = Duration::from_millis(600);

#[cfg(windows)]
struct PendingHd {
    track_key: String,
    smtc_bytes: Option<std::sync::Arc<[u8]>>,
    started_at: Instant,
    timed_out: bool,
}

#[cfg(windows)]
struct HdCoverState {
    resolver: crate::hd_cover::HdCoverResolver,
    track_key: String,
    /// Active art override for the current track: `(key, bytes, is_hd)`.
    /// When `is_hd` is `false`, a late HD result can still upgrade it seamlessly.
    override_art: Option<(String, std::sync::Arc<[u8]>, bool)>,
    pending_hd: Option<PendingHd>,
    empty_track_since: Option<Instant>,
    artless_miss_since: Option<Instant>,
    has_shown_art: bool,
    effective_thumb_rev: u64,
    last_smtc_thumb_rev: u64,
    enabled: bool,
}

#[cfg(windows)]
impl HdCoverState {
    fn new(enabled: bool, on_ready: Option<std::sync::Arc<dyn Fn() + Send + Sync>>) -> Self {
        Self {
            resolver: crate::hd_cover::HdCoverResolver::new_with_wake(on_ready),
            track_key: String::new(),
            override_art: None,
            pending_hd: None,
            empty_track_since: None,
            artless_miss_since: None,
            has_shown_art: false,
            effective_thumb_rev: 0,
            last_smtc_thumb_rev: 0,
            enabled,
        }
    }

    fn apply_to(
        &mut self,
        bundle: &mut MusicRenderBundle,
        mut snap: frame_audio::MediaMetadataSnapshot,
    ) {
        let smtc_thumb_changed = snap.thumbnail_rev != self.last_smtc_thumb_rev;
        if smtc_thumb_changed {
            self.last_smtc_thumb_rev = snap.thumbnail_rev;
        }

        // Ignore brief empty-metadata glitches emitted by browsers mid-track-switch so neither
        // the track title nor the album cover flashes to the idle vinyl disc.
        if !snap.has_track_info() {
            if self.has_shown_art {
                let since = self.empty_track_since.get_or_insert_with(Instant::now);
                if since.elapsed() < EMPTY_TRACK_GRACE {
                    return;
                }
            }
            self.empty_track_since = None;
            self.artless_miss_since = None;
            self.pending_hd = None;
            self.override_art = None;
            self.track_key.clear();
            self.has_shown_art = false;
            if smtc_thumb_changed {
                self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
            }
            snap.thumbnail_rev = self.effective_thumb_rev;
            bundle.renderer.update_media(&bundle.gpu, snap);
            return;
        }
        self.empty_track_since = None;

        let key = format!(
            "{}|{}|{}",
            snap.title.trim().to_lowercase(),
            snap.artist.trim().to_lowercase(),
            snap.album_title.trim().to_lowercase()
        );
        let track_changed = key != self.track_key;
        if track_changed {
            self.track_key = key.clone();
            self.override_art = None;
            self.pending_hd = None;
            self.artless_miss_since = None;
        }

        if self.enabled && !snap.title.trim().is_empty() {
            if let Some((ref ov_key, ref ov_bytes, _is_hd)) = self.override_art
                && ov_key == &key
            {
                self.has_shown_art = true;
                snap.thumbnail_bytes = Some(std::sync::Arc::clone(ov_bytes));
                snap.thumbnail_rev = self.effective_thumb_rev;
            } else {
                let short_side = snap
                    .cover
                    .as_ref()
                    .map(|c| c.width.min(c.height))
                    .unwrap_or(0);
                if short_side < 480 {
                    let req = crate::hd_cover::HdCoverRequest {
                        track_key: key.clone(),
                        source_app_id: snap.source_app_id.clone(),
                        title: snap.title.clone(),
                        artist: snap.artist.clone(),
                        album: snap.album_title.clone(),
                        duration_sec: snap.duration_sec,
                    };
                    match self.resolver.request_or_cached(req) {
                        crate::hd_cover::LookupOutcome::Hit(hd_bytes) => {
                            // Instant RAM or disk cache hit: straight A (sharp) -> B (HD sharp).
                            self.pending_hd = None;
                            self.artless_miss_since = None;
                            self.has_shown_art = true;
                            self.override_art =
                                Some((key, std::sync::Arc::clone(&hd_bytes), true));
                            self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
                            snap.thumbnail_bytes = Some(hd_bytes);
                            snap.thumbnail_rev = self.effective_thumb_rev;
                        }
                        crate::hd_cover::LookupOutcome::Pending => {
                            self.artless_miss_since = None;
                            // Keep the previous sharp cover displayed (zero blurry 1s preview and
                            // zero spinning vinyl blink) while fetching HD art in the background.
                            // Title, artist, duration, and playback state still update immediately.
                            if let Some(ref mut pending) = self.pending_hd
                                && pending.track_key == key
                            {
                                if smtc_thumb_changed {
                                    pending.smtc_bytes = snap.thumbnail_bytes.clone();
                                    if pending.timed_out
                                        && let Some(ref bytes) = snap.thumbnail_bytes
                                    {
                                        self.has_shown_art = true;
                                        self.override_art =
                                            Some((key, std::sync::Arc::clone(bytes), false));
                                        self.effective_thumb_rev =
                                            self.effective_thumb_rev.wrapping_add(1);
                                        snap.thumbnail_rev = self.effective_thumb_rev;
                                        bundle.renderer.update_media(&bundle.gpu, snap);
                                        return;
                                    }
                                }
                            } else {
                                // Only seed `smtc_bytes` on a track change when SMTC actually
                                // delivered a fresh thumbnail; avoids carrying over track A's cover.
                                let fresh_smtc = if !track_changed || smtc_thumb_changed {
                                    snap.thumbnail_bytes.clone()
                                } else {
                                    None
                                };
                                self.pending_hd = Some(PendingHd {
                                    track_key: key,
                                    smtc_bytes: fresh_smtc,
                                    started_at: Instant::now(),
                                    timed_out: false,
                                });
                            }
                            // Preserve `effective_thumb_rev` so MusicRenderer keeps the sharp cover.
                            snap.thumbnail_bytes = None;
                            snap.thumbnail_rev = self.effective_thumb_rev;
                        }
                        crate::hd_cover::LookupOutcome::Miss => {
                            self.pending_hd = None;
                            if let Some(ref bytes) = snap.thumbnail_bytes {
                                self.artless_miss_since = None;
                                self.has_shown_art = true;
                                self.override_art = Some((key, std::sync::Arc::clone(bytes), false));
                                if track_changed || smtc_thumb_changed {
                                    self.effective_thumb_rev =
                                        self.effective_thumb_rev.wrapping_add(1);
                                }
                                snap.thumbnail_rev = self.effective_thumb_rev;
                            } else if self.has_shown_art {
                                // Still no SMTC art on a known miss; keep previous art briefly
                                // while SMTC retries (~640ms), then release to vinyl cleanly.
                                let since =
                                    self.artless_miss_since.get_or_insert_with(Instant::now);
                                if since.elapsed() >= Duration::from_millis(800) {
                                    self.artless_miss_since = None;
                                    self.has_shown_art = false;
                                    self.effective_thumb_rev =
                                        self.effective_thumb_rev.wrapping_add(1);
                                }
                                snap.thumbnail_rev = self.effective_thumb_rev;
                            } else {
                                self.artless_miss_since = None;
                                if track_changed || smtc_thumb_changed {
                                    self.effective_thumb_rev =
                                        self.effective_thumb_rev.wrapping_add(1);
                                }
                                snap.thumbnail_rev = self.effective_thumb_rev;
                            }
                        }
                    }
                } else {
                    // Player already gave us high-res artwork (>= 480px short side).
                    self.pending_hd = None;
                    self.has_shown_art = true;
                    if let Some(ref bytes) = snap.thumbnail_bytes {
                        self.override_art = Some((key, std::sync::Arc::clone(bytes), true));
                    }
                    if track_changed || smtc_thumb_changed {
                        self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
                    }
                    snap.thumbnail_rev = self.effective_thumb_rev;
                }
            }
        } else {
            self.pending_hd = None;
            self.has_shown_art = snap.thumbnail_bytes.is_some();
            if track_changed || smtc_thumb_changed {
                self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
            }
            snap.thumbnail_rev = self.effective_thumb_rev;
        }
        bundle.renderer.update_media(&bundle.gpu, snap);
    }

    fn poll_and_apply(
        &mut self,
        bundle: &mut MusicRenderBundle,
        smtc_monitor: &SmtcMediaMonitor,
    ) {
        if let Some(since) = self.empty_track_since
            && since.elapsed() >= EMPTY_TRACK_GRACE
        {
            self.empty_track_since = None;
            let mut snap = smtc_monitor.latest();
            if !snap.has_track_info() {
                self.pending_hd = None;
                self.artless_miss_since = None;
                self.override_art = None;
                self.track_key.clear();
                self.has_shown_art = false;
                self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
                snap.thumbnail_rev = self.effective_thumb_rev;
                bundle.renderer.update_media(&bundle.gpu, snap);
            }
        }

        for hd_res in self.resolver.poll_ready() {
            if hd_res.cancelled || hd_res.track_key != self.track_key {
                continue;
            }
            if let Some(bytes) = hd_res.bytes {
                println!(
                    "HD album cover loaded for '{}' ({} bytes)",
                    hd_res.track_key,
                    bytes.len()
                );
                self.pending_hd = None;
                self.has_shown_art = true;
                self.override_art = Some((hd_res.track_key, std::sync::Arc::clone(&bytes), true));
                self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
                let mut snap = smtc_monitor.latest();
                snap.thumbnail_bytes = Some(bytes);
                snap.thumbnail_rev = self.effective_thumb_rev;
                bundle.renderer.update_media(&bundle.gpu, snap);
            } else if let Some(pending) = self.pending_hd.take()
                && !pending.timed_out
            {
                // HD lookup genuinely missed (or skipped non-music): fall back to SMTC artwork
                // (or vinyl only if SMTC also has no real image).
                let mut snap = smtc_monitor.latest();
                let fallback = snap.thumbnail_bytes.clone().or(pending.smtc_bytes);
                if let Some(ref bytes) = fallback {
                    self.has_shown_art = true;
                    self.override_art =
                        Some((pending.track_key, std::sync::Arc::clone(bytes), false));
                } else {
                    self.has_shown_art = false;
                }
                self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
                snap.thumbnail_bytes = fallback;
                snap.thumbnail_rev = self.effective_thumb_rev;
                bundle.renderer.update_media(&bundle.gpu, snap);
            }
        }

        if let Some(since) = self.artless_miss_since
            && since.elapsed() >= Duration::from_millis(800)
        {
            self.artless_miss_since = None;
            let mut snap = smtc_monitor.latest();
            if let Some(ref bytes) = snap.thumbnail_bytes {
                self.has_shown_art = true;
                self.override_art = Some((
                    self.track_key.clone(),
                    std::sync::Arc::clone(bytes),
                    false,
                ));
            } else {
                self.has_shown_art = false;
            }
            self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
            snap.thumbnail_rev = self.effective_thumb_rev;
            bundle.renderer.update_media(&bundle.gpu, snap);
        }

        // Safety deadline: if the network stalls past HD_FALLBACK_TIMEOUT, show the SMTC cover
        // temporarily while still allowing a late HD result to upgrade it seamlessly.
        if let Some(ref mut pending) = self.pending_hd
            && !pending.timed_out
            && pending.track_key == self.track_key
            && pending.started_at.elapsed() >= HD_FALLBACK_TIMEOUT
        {
            pending.timed_out = true;
            let mut snap = smtc_monitor.latest();
            let fallback = snap.thumbnail_bytes.clone().or_else(|| pending.smtc_bytes.clone());
            if let Some(ref bytes) = fallback {
                self.has_shown_art = true;
                self.override_art = Some((
                    pending.track_key.clone(),
                    std::sync::Arc::clone(bytes),
                    false,
                ));
            } else {
                self.has_shown_art = false;
            }
            self.effective_thumb_rev = self.effective_thumb_rev.wrapping_add(1);
            snap.thumbnail_bytes = fallback;
            snap.thumbnail_rev = self.effective_thumb_rev;
            bundle.renderer.update_media(&bundle.gpu, snap);
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RepeatAction {
    None,
    SendSetRepeat(bool),
    SeekToStart,
    RescuePreviousAndSeek,
}

#[derive(Debug, Default)]
struct RepeatController {
    enabled: bool,
    track_key: Option<String>,
    last_remaining: f64,
    last_seen_at: Option<Instant>,
    last_loop_at: Option<Instant>,
    rescue_deadline: Option<Instant>,
}

impl RepeatController {
    fn is_enabled(&self) -> bool {
        self.enabled
    }

    fn reset(&mut self) {
        self.enabled = false;
        self.track_key = None;
        self.last_remaining = f64::INFINITY;
        self.last_seen_at = None;
        self.last_loop_at = None;
        self.rescue_deadline = None;
    }

    fn track_key_of(snap: &frame_audio::MediaMetadataSnapshot) -> String {
        format!(
            "{}|{}",
            snap.title.trim().to_lowercase(),
            snap.artist.trim().to_lowercase()
        )
    }

    fn is_browser_source(source_app_id: &str) -> bool {
        let low = source_app_id.to_ascii_lowercase();
        low.contains("chrome")
            || low.contains("msedge")
            || low.contains("firefox")
            || low.contains("brave")
            || low.contains("opera")
            || low.contains("vivaldi")
            || low.contains("chromium")
            || low.contains("zen")
    }

    /// Toggles Repeat for the currently playing track only. Returns the new enabled state.
    fn toggle(&mut self, snap: &frame_audio::MediaMetadataSnapshot, now: Instant) -> bool {
        if self.enabled {
            self.reset();
            return false;
        }
        if !snap.has_track_info() || snap.title.trim().is_empty() {
            self.reset();
            return false;
        }
        self.enabled = true;
        self.track_key = Some(Self::track_key_of(snap));
        self.last_remaining = if snap.duration_sec >= 8.0 {
            (snap.duration_sec - snap.position_sec).max(0.0)
        } else {
            f64::INFINITY
        };
        self.last_seen_at = Some(now);
        self.last_loop_at = None;
        self.rescue_deadline = None;
        true
    }

    /// Disables Repeat immediately on manual Previous/Next. Returns `true` if it was active.
    fn cancel_on_manual_skip(&mut self) -> bool {
        if self.enabled {
            self.reset();
            true
        } else {
            false
        }
    }

    fn tick(&mut self, snap: &frame_audio::MediaMetadataSnapshot, now: Instant) -> RepeatAction {
        if !self.enabled {
            return RepeatAction::None;
        }
        if !snap.has_track_info() || snap.title.trim().is_empty() {
            self.reset();
            return RepeatAction::SendSetRepeat(false);
        }

        let is_browser = Self::is_browser_source(&snap.source_app_id);
        let key = Self::track_key_of(snap);
        let loop_ready = self
            .last_loop_at
            .is_none_or(|t| now.duration_since(t) >= Duration::from_secs(3));

        if self.track_key.as_deref() != Some(key.as_str()) {
            // If we already tried rescuing an auto-advance, wait briefly then turn Repeat off.
            if let Some(deadline) = self.rescue_deadline {
                if now >= deadline {
                    self.reset();
                    return RepeatAction::SendSetRepeat(false);
                }
                return RepeatAction::None;
            }
            // Rescue once only when a browser track ends naturally (<= 1.5s left, seen <= 2.5s ago).
            let ended_naturally = is_browser
                && loop_ready
                && self.last_remaining <= 1.5
                && self
                    .last_seen_at
                    .is_some_and(|t| now.duration_since(t) <= Duration::from_millis(2500));
            if ended_naturally {
                self.last_loop_at = Some(now);
                self.rescue_deadline = Some(now + Duration::from_secs(2));
                return RepeatAction::RescuePreviousAndSeek;
            }
            // Track changed intentionally (user clicked another song, closed tab, or woke from pause).
            self.reset();
            return RepeatAction::SendSetRepeat(false);
        }

        // Same track: clear any pending rescue and keep end-of-track telemetry fresh.
        self.rescue_deadline = None;
        if snap.state == frame_audio::MediaPlaybackState::Playing && snap.duration_sec >= 8.0 {
            let remaining = (snap.duration_sec - snap.position_sec).max(0.0);
            self.last_remaining = remaining;
            self.last_seen_at = Some(now);
            if is_browser && loop_ready && remaining <= 1.0 {
                self.last_loop_at = Some(now);
                return RepeatAction::SeekToStart;
            }
        }
        RepeatAction::None
    }
}

/// Runs the native low-power Now Playing / Music wallpaper behind desktop icons.
pub(crate) fn cmd_run_music(args: &[String]) -> Result<(), String> {
    let dpi_status = enable_per_monitor_dpi_awareness();
    let settings = AppSettings::load_or_default(&AppSettings::default_path()).unwrap_or_default();
    let (source_filter, exclude_browsers, render_cfg) = resolve_music_config(args, &settings.music);

    let fps = parse_opt_u64_flag(args, "--fps")
        .map(|v| v.clamp(1, 240) as u32)
        .unwrap_or(settings.target_fps)
        .clamp(1, 120);
    let max_seconds = parse_opt_u64_flag(args, "--seconds");
    let synthetic = has_flag(args, "--synthetic");
    let no_tray = has_flag(args, "--no-tray") || synthetic;
    let no_pause = has_flag(args, "--no-pause") || synthetic;
    let high_perf = has_flag(args, "--high-perf") || settings.high_perf_gpu;
    let stop_flag = install_ctrlc_flag()?;
    // SAFETY: a worker runs one command and has started no thread yet (the handler above waits).
    #[cfg(target_os = "linux")]
    unsafe {
        crate::linux::leave_nvidia_asleep(high_perf);
    }

    let pause_policy = if no_pause {
        PausePolicy::disabled()
    } else {
        let scope = match parse_str_flag(args, "--pause-mode").unwrap_or("per-monitor") {
            "all" => FullscreenPauseScope::AllMonitors,
            _ => FullscreenPauseScope::PerMonitor,
        };
        crate::build_pause_policy(&settings, scope)
    };

    let presentation_flag = parse_str_flag(args, "--presentation");
    let backend_flag = parse_str_flag(args, "--backend");
    let backend = crate::phase4b::resolve_graphics_backend(backend_flag)?;
    let explicit_hwnd_or_vulkan = matches!(
        presentation_flag.map(str::to_ascii_lowercase).as_deref(),
        Some("hwnd")
    ) || backend == GraphicsBackendPreference::Vulkan;
    let composition_hint = if explicit_hwnd_or_vulkan {
        SurfaceCompositionHint::LayeredChild
    } else {
        SurfaceCompositionHint::DirectCompositionChild
    };

    let mut host = DesktopHost::new(DesktopHostConfig {
        composition_hint,
        pause_policy,
        enable_raw_mouse_input: render_cfg.show_controls && !synthetic,
        synthetic_host: synthetic,
        target_monitor: parse_str_flag(args, "--monitor").map(str::to_string),
        span_all_monitors: has_flag(args, "--span"),
        start_hidden: true,
    })
    .map_err(|e| crate::host_error(e, parse_str_flag(args, "--monitor")))?;
    let mut transition = crate::transition::Transition::show(args, &host);
    let dx12_presentation =
        crate::phase4b::resolve_dx12_presentation(presentation_flag, host.embed_target().mode)?;

    let gpu_cfg = GpuContextConfig {
        backend,
        power_profile: if high_perf {
            GpuPowerProfile::HighPerformance
        } else {
            GpuPowerProfile::LowPower
        },
        dx12_presentation,
        allow_software_fallback: cfg!(target_os = "linux"),
    };

    let mut bundle_opt = Some(MusicRenderBundle::build(
        &host,
        gpu_cfg,
        render_cfg,
        &settings.music,
    )?);
    let mut smtc_monitor = SmtcMediaMonitor::start_with_options(
        source_filter,
        render_cfg.show_album_art
            || matches!(
                render_cfg.backdrop,
                MusicBackdropStyle::Blur | MusicBackdropStyle::Gradient
            ),
        exclude_browsers,
    );
    #[cfg(windows)]
    let wake_cb = host.wake_callback();
    #[cfg(windows)]
    smtc_monitor.set_on_change(std::sync::Arc::clone(&wake_cb));
    // Do not start WASAPI loopback capture at all when the visualizer is disabled.
    let mut audio_capture = render_cfg
        .visualizer_enabled
        .then(WasapiLoopbackCapture::start);
    let mut audio_is_paused = false;
    let mut media_rev = 0u64;
    let mut timeline_rev = 0u64;
    #[cfg(windows)]
    let mut hd_state = HdCoverState::new(
        render_cfg.show_album_art
            || matches!(
                render_cfg.backdrop,
                MusicBackdropStyle::Blur | MusicBackdropStyle::Gradient
            ),
        Some(wake_cb),
    );

    let mut tray = if !no_tray {
        SystemTrayIcon::new("frame-rust — Now Playing").ok()
    } else {
        None
    };

    println!("=== frame-rust Native Music Wallpaper Runner ===");
    println!("Source       : {}", source_filter.label());
    println!(
        "Options      : visualizer={} ({:?}), backdrop={:?}, art={}, info={}, progress={}, controls={}",
        render_cfg.visualizer_enabled,
        render_cfg.visualizer_style,
        render_cfg.backdrop,
        render_cfg.show_album_art,
        render_cfg.show_track_info,
        render_cfg.show_progress,
        render_cfg.show_controls
    );
    println!("DPI          : {dpi_status:?}");
    println!("Host Mode    : {:?}", host.embed_target().mode);
    if let Some(ref bundle) = bundle_opt {
        println!(
            "GPU          : {} ({:?})",
            bundle.gpu.summary().name,
            bundle.gpu.summary().backend
        );
    }
    println!("Target FPS   : {fps} | Monitors: {}", host.windows().len());

    // Sync initial snapshot before revealing so frame 1 already displays current track/artwork.
    if let Some(ref mut bundle) = bundle_opt {
        let initial_snap = smtc_monitor
            .snapshot_if_changed(&mut media_rev)
            .unwrap_or_else(|| smtc_monitor.latest());
        #[cfg(windows)]
        hd_state.apply_to(bundle, initial_snap);
        #[cfg(not(windows))]
        bundle.renderer.update_media(&bundle.gpu, initial_snap);
    }

    let ready_event = parse_str_flag(args, "--ready-event");
    let mut ready_signaled = false;
    frame_desktop_host::lower_process_priority_below_normal();

    let active_frame_period = Duration::from_secs_f64(1.0 / f64::from(fps));
    let progress_idle_period = Duration::from_secs(1);
    let pause_poll_interval = Duration::from_millis(500);
    let mut last_pause_check = Instant::now() - pause_poll_interval;
    let mut last_draw = Instant::now() - Duration::from_secs(10);
    let mut next_frame = Instant::now();
    let start = Instant::now();
    let mut manual_paused = false;
    let mut repeat = RepeatController::default();
    let mut was_all_paused = false;
    let mut windows_revealed = false;
    let mut rendered_frames: u64 = 0;
    // Linux: monitors owed a frame even while paused, and recovery of stalled windows.
    let mut unpainted = crate::unpainted_monitors(&host);
    let mut stalls = PresentStalls::default();
    let mut outdated = OutdatedDisplays::default();
    // Drain any pre-existing latched mouse clicks before entering the event loop.
    let _ = host.take_raw_left_button_events();
    let (mut prev_lbutton_down, _) = host.poll_left_mouse_button();

    while !stop_flag.load(Ordering::Acquire) {
        transition.tick();
        let ev = loop {
            if stop_flag.load(Ordering::Acquire) {
                break None;
            }
            if let Some(limit) = max_seconds
                && start.elapsed() >= Duration::from_secs(limit)
            {
                break None;
            }

            if let Some(ref mut t) = tray {
                for cmd in t.poll_commands() {
                    match cmd {
                        TrayCommand::OpenUi
                        | TrayCommand::NextWallpaper
                        | TrayCommand::NextPlaylist
                        | TrayCommand::ToggleMute => {}
                        TrayCommand::TogglePause => {
                            manual_paused = !manual_paused;
                            t.update_status(
                                manual_paused,
                                false,
                                if manual_paused {
                                    "frame-rust — Now Playing (Paused)"
                                } else {
                                    "frame-rust — Now Playing"
                                },
                            );
                        }
                        TrayCommand::Reload => {
                            // Drop old surfaces BEFORE creating new swapchains on the same HWND.
                            drop(bundle_opt.take());
                            let mut fresh = MusicRenderBundle::build(
                                &host,
                                gpu_cfg,
                                render_cfg,
                                &settings.music,
                            )?;
                            fresh.renderer.set_repeat_enabled(repeat.is_enabled());
                            #[cfg(windows)]
                            hd_state.apply_to(&mut fresh, smtc_monitor.latest());
                            #[cfg(not(windows))]
                            fresh
                                .renderer
                                .update_media(&fresh.gpu, smtc_monitor.latest());
                            bundle_opt = Some(fresh);
                            media_rev = 0;
                        }
                        TrayCommand::Exit => {
                            stop_flag.store(true, Ordering::Release);
                        }
                    }
                }
            }

            let check_pause = last_pause_check.elapsed() >= pause_poll_interval;
            if check_pause {
                last_pause_check = Instant::now();
            }
            let ev = host.poll_events(check_pause).map_err(|e| e.to_string())?;
            crate::trim_after_display_change(!ev.topology_diff.is_empty());
            if ev.quit_requested {
                break None;
            }
            if !ev.topology_diff.is_empty()
                && let Some(ref mut bundle) = bundle_opt
            {
                for lost in &ev.topology_diff.removed {
                    bundle.surfaces.remove(lost);
                }
                bundle.sync_with_host(&host)?;
                #[cfg(windows)]
                hd_state.apply_to(bundle, smtc_monitor.latest());
                #[cfg(not(windows))]
                bundle
                    .renderer
                    .update_media(&bundle.gpu, smtc_monitor.latest());
                unpainted = crate::unpainted_monitors(&host);
                crate::owe_new_windows_a_frame(&mut unpainted, &ev.topology_diff);
            }

            let all_paused = manual_paused
                || (!ev.pause_states.is_empty() && ev.pause_states.values().all(|r| r.is_paused()));
            if all_paused && windows_revealed && unpainted.is_empty() {
                if !was_all_paused {
                    was_all_paused = true;
                    if let Some(ref audio) = audio_capture
                        && !audio_is_paused
                    {
                        audio_is_paused = true;
                        audio.set_paused(true);
                    }
                    if let Some(ref bundle) = bundle_opt {
                        bundle.gpu.wait_idle();
                    }
                    trim_process_working_set();
                }
                host.wait_for_events(500);
                next_frame = Instant::now();
                continue;
            }
            if was_all_paused {
                was_all_paused = false;
                // Discard mouse clicks made inside fullscreen games/apps while paused.
                let _ = host.take_raw_left_button_events();
                let (down, _) = host.poll_left_mouse_button();
                prev_lbutton_down = down;
            }

            let Some(ref mut bundle) = bundle_opt else {
                break None;
            };

            // Pull SMTC updates with lock-free revision gating (single lock/clone per update).
            if let Some(snap) = smtc_monitor.snapshot_if_changed(&mut media_rev) {
                #[cfg(windows)]
                hd_state.apply_to(bundle, snap);
                #[cfg(not(windows))]
                bundle.renderer.update_media(&bundle.gpu, snap);
                let _ = smtc_monitor.timeline_if_changed(&mut timeline_rev);
            } else if smtc_monitor
                .timeline_if_changed(&mut timeline_rev)
                .is_some()
            {
                let latest = smtc_monitor.latest();
                #[cfg(windows)]
                hd_state.apply_to(bundle, latest);
                #[cfg(not(windows))]
                bundle.renderer.update_media(&bundle.gpu, latest);
            }
            #[cfg(windows)]
            hd_state.poll_and_apply(bundle, &smtc_monitor);

            // Pause WASAPI loopback capture when IDLE or paused (zero background FFT CPU),
            // and resume instantly when playback starts.
            if let Some(ref audio) = audio_capture {
                let want_audio_paused = !bundle.renderer.is_playing();
                if want_audio_paused != audio_is_paused {
                    audio_is_paused = want_audio_paused;
                    audio.set_paused(want_audio_paused);
                }
                if !want_audio_paused {
                    bundle.renderer.update_spectrum(audio.snapshot());
                }
            }

            // Lightweight desktop transport button hover & click hit-testing (zero extra threads).
            if render_cfg.show_controls {
                let (raw_downs, _) = host.take_raw_left_button_events();
                let (lbutton_down, lbutton_pressed) = host.poll_left_mouse_button();
                let clicked = raw_downs > 0
                    || (lbutton_down && !prev_lbutton_down)
                    || (!prev_lbutton_down && lbutton_pressed);
                prev_lbutton_down = lbutton_down;

                let mut hovered = None;
                let cursor_info = host
                    .sample_cursor_now()
                    .filter(|c| {
                        c.over_desktop
                            && (!cfg!(target_os = "linux")
                                || !ev
                                    .pause_states
                                    .get(&c.monitor_device)
                                    .is_some_and(|r| r.is_paused()))
                    })
                    .map(|c| (c.monitor_device.clone(), c.local_px));
                if let Some((mon_dev, local_px)) = cursor_info
                    && let Some(win) = host
                        .windows()
                        .iter()
                        .find(|w| w.monitor().device_name == mon_dev)
                {
                    hovered = bundle.renderer.hit_test_control(
                        win.monitor().bounds.width(),
                        win.monitor().bounds.height(),
                        local_px.0 as f32,
                        local_px.1 as f32,
                    );
                }
                bundle.renderer.set_hovered_control(hovered);
                // Keep hover feedback active in IDLE, but ignore clicks and emit no commands.
                if clicked && bundle.renderer.has_track_info() && let Some(btn) = hovered {
                    match btn {
                        MusicControlButton::Previous => {
                            if repeat.cancel_on_manual_skip() {
                                bundle.renderer.set_repeat_enabled(false);
                                smtc_monitor
                                    .send_transport(MediaTransportCommand::SetRepeat(false));
                            }
                            smtc_monitor.send_transport(MediaTransportCommand::Previous);
                        }
                        MusicControlButton::PlayPause => {
                            let next_playing = !bundle.renderer.is_playing();
                            bundle.renderer.set_optimistic_playing(next_playing);
                            if let Some(ref audio) = audio_capture
                                && audio_is_paused == next_playing
                            {
                                audio_is_paused = !next_playing;
                                audio.set_paused(!next_playing);
                            }
                            smtc_monitor.send_transport(MediaTransportCommand::PlayPause);
                        }
                        MusicControlButton::Next => {
                            if repeat.cancel_on_manual_skip() {
                                bundle.renderer.set_repeat_enabled(false);
                                smtc_monitor
                                    .send_transport(MediaTransportCommand::SetRepeat(false));
                            }
                            smtc_monitor.send_transport(MediaTransportCommand::Next);
                        }
                        MusicControlButton::Repeat => {
                            let snap = smtc_monitor.latest();
                            let enabled = repeat.toggle(&snap, Instant::now());
                            bundle.renderer.set_repeat_enabled(enabled);
                            smtc_monitor
                                .send_transport(MediaTransportCommand::SetRepeat(enabled));
                        }
                    }
                }
            }

            // Per-track Repeat controller: automatically disables Repeat when switching tracks
            // or closing media, and loops browsers smoothly via `SeekToStart`.
            if repeat.is_enabled() {
                let snap = smtc_monitor.latest();
                match repeat.tick(&snap, Instant::now()) {
                    RepeatAction::None => {}
                    RepeatAction::SendSetRepeat(enabled) => {
                        bundle.renderer.set_repeat_enabled(enabled);
                        smtc_monitor.send_transport(MediaTransportCommand::SetRepeat(enabled));
                    }
                    RepeatAction::SeekToStart => {
                        smtc_monitor.send_transport(MediaTransportCommand::SeekToStart);
                    }
                    RepeatAction::RescuePreviousAndSeek => {
                        smtc_monitor.send_transport(MediaTransportCommand::Previous);
                        smtc_monitor.send_transport(MediaTransportCommand::SeekToStart);
                    }
                }
            }

            let now = Instant::now();
            let needs_immediate = !windows_revealed || bundle.renderer.take_needs_redraw();
            let continuous = bundle.renderer.needs_continuous_redraw();
            let due_progress = bundle.renderer.is_playing()
                && render_cfg.show_progress
                && last_draw.elapsed() >= progress_idle_period;

            let owed = !unpainted.is_empty()
                || outdated.due(
                    host.windows()
                        .iter()
                        .map(|w| w.monitor().device_name.as_str()),
                    |dev| ev.pause_states.get(dev).is_some_and(|r| r.is_paused()),
                );
            if needs_immediate || due_progress || ((continuous || owed) && now >= next_frame) {
                break Some(ev);
            }

            // Sleep cleanly to keep idle GPU at ~0% when paused, stopped, or visualizer is off.
            if continuous {
                let left = next_frame.saturating_duration_since(now);
                host.wait_for_frame(
                    left.clamp(Duration::from_millis(1), Duration::from_millis(100)),
                );
            } else {
                host.wait_for_events(if bundle.renderer.is_playing() {
                    250
                } else {
                    350
                });
            }
        };

        let Some(ev) = ev else {
            break;
        };

        let now = Instant::now();
        next_frame = (next_frame + active_frame_period).max(now);
        last_draw = now;
        let time_sec = start.elapsed().as_secs_f32();

        let mut need_rebuild = false;
        if let Some(ref mut bundle) = bundle_opt {
            // Advance physics & ease-outs exactly once per frame across all monitors.
            bundle.renderer.step_simulation();
            for win in host.windows() {
                let dev = &win.monitor().device_name;
                if windows_revealed
                    && ev.pause_states.get(dev).is_some_and(|r| r.is_paused())
                    && !unpainted.contains(dev)
                {
                    outdated.record(dev, false);
                    continue;
                }
                if let Some(ms) = bundle.surfaces.get(dev) {
                    let outcome =
                        ms.render_music_frame(&bundle.gpu, &mut bundle.renderer, time_sec);
                    stalls.observe(dev, &outcome);
                    match outcome {
                        Ok(()) => {
                            rendered_frames += 1;
                            unpainted.remove(dev);
                            outdated.record(dev, true);
                        }
                        Err(RenderError::SurfaceAcquire(SurfaceAcquireFailure::Lost)) => {
                            need_rebuild = true;
                            break;
                        }
                        Err(RenderError::SurfaceAcquire(
                            SurfaceAcquireFailure::Timeout | SurfaceAcquireFailure::Outdated,
                        )) => {
                            // Asking again is what makes `stalls` replace a stalled Linux window.
                            if cfg!(target_os = "linux") {
                                outdated.record(dev, false);
                            }
                        }
                        Err(err) => return Err(err.to_string()),
                    }
                }
            }
        }
        if let Some(ref mut bundle) = bundle_opt
            && stalls.recover(&mut host, |dev| {
                bundle.surfaces.remove(dev);
            })?
        {
            bundle.sync_with_host(&host)?;
            unpainted = crate::unpainted_monitors(&host);
        }
        if !windows_revealed {
            host.reveal_windows();
            windows_revealed = true;
        }
        // Linux windows map with their first frame, so the ready event waits for it.
        if !ready_signaled && (rendered_frames > 0 || cfg!(windows)) {
            ready_signaled = true;
            if let Some(ev_name) = ready_event {
                frame_desktop_host::signal_named_event(ev_name);
                transition.begin();
            }
        }
        if need_rebuild && !host.windows().is_empty() {
            // Drop old surfaces BEFORE creating new swapchains on the same HWND.
            drop(bundle_opt.take());
            let mut fresh = MusicRenderBundle::build(&host, gpu_cfg, render_cfg, &settings.music)?;
            fresh.renderer.set_repeat_enabled(repeat.is_enabled());
            #[cfg(windows)]
            hd_state.apply_to(&mut fresh, smtc_monitor.latest());
            #[cfg(not(windows))]
            fresh
                .renderer
                .update_media(&fresh.gpu, smtc_monitor.latest());
            bundle_opt = Some(fresh);
            unpainted = crate::unpainted_monitors(&host);
        }
    }

    if let Some(ref mut audio) = audio_capture {
        audio.stop();
    }
    smtc_monitor.stop();
    drop(bundle_opt);
    drop(tray);
    drop(host);
    println!(
        "Clean music wallpaper shutdown complete: rendered_frames={rendered_frames}, elapsed={:.2}s",
        start.elapsed().as_secs_f64()
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::{OutdatedDisplays, RepeatAction, RepeatController};
    use frame_audio::{MediaMetadataSnapshot, MediaPlaybackState};
    use std::time::{Duration, Instant};

    fn track(src: &str, title: &str, artist: &str, pos: f64, dur: f64) -> MediaMetadataSnapshot {
        MediaMetadataSnapshot {
            source_app_id: src.to_string(),
            title: title.to_string(),
            artist: artist.to_string(),
            state: MediaPlaybackState::Playing,
            position_sec: pos,
            duration_sec: dur,
            ..Default::default()
        }
    }

    #[test]
    fn repeat_disables_when_switching_tracks_in_browser() {
        let mut r = RepeatController::default();
        let t0 = Instant::now();
        let song_a = track("Chrome", "Song A", "Artist A", 30.0, 200.0);
        let song_b = track("Chrome", "Song B", "Artist B", 1.0, 180.0);

        assert!(r.toggle(&song_a, t0));
        assert_eq!(
            r.tick(&song_a, t0 + Duration::from_secs(1)),
            RepeatAction::None
        );
        assert_eq!(
            r.tick(&song_b, t0 + Duration::from_secs(2)),
            RepeatAction::SendSetRepeat(false)
        );
        assert!(!r.is_enabled());
    }

    #[test]
    fn repeat_does_not_rescue_when_switching_with_4s_left() {
        let mut r = RepeatController::default();
        let t0 = Instant::now();
        let song_a_near = track("Chrome", "Song A", "Artist A", 196.0, 200.0);
        let song_b = track("Chrome", "Song B", "Artist B", 0.5, 210.0);

        assert!(r.toggle(&song_a_near, t0));
        assert_eq!(
            r.tick(&song_b, t0 + Duration::from_millis(300)),
            RepeatAction::SendSetRepeat(false)
        );
        assert!(!r.is_enabled());
    }

    #[test]
    fn repeat_seeks_to_start_near_end_of_browser_track() {
        let mut r = RepeatController::default();
        let t0 = Instant::now();
        let song_a = track("Chrome", "Song A", "Artist A", 100.0, 200.0);
        let song_end = track("Chrome", "Song A", "Artist A", 199.3, 200.0);

        assert!(r.toggle(&song_a, t0));
        assert_eq!(
            r.tick(&song_end, t0 + Duration::from_secs(1)),
            RepeatAction::SeekToStart
        );
        assert_eq!(
            r.tick(&song_end, t0 + Duration::from_millis(1200)),
            RepeatAction::None
        );
    }

    #[test]
    fn repeat_rescues_once_then_disables_if_new_track_stays() {
        let mut r = RepeatController::default();
        let t0 = Instant::now();
        let song_a_end = track("Chrome", "Song A", "Artist A", 199.0, 200.0);
        let song_b = track("Chrome", "Song B", "Artist B", 0.2, 180.0);

        assert!(r.toggle(&song_a_end, t0));
        assert_eq!(
            r.tick(&song_b, t0 + Duration::from_millis(400)),
            RepeatAction::RescuePreviousAndSeek
        );
        assert_eq!(
            r.tick(&song_b, t0 + Duration::from_millis(1000)),
            RepeatAction::None
        );
        assert_eq!(
            r.tick(&song_b, t0 + Duration::from_millis(2600)),
            RepeatAction::SendSetRepeat(false)
        );
        assert!(!r.is_enabled());
    }

    #[test]
    fn repeat_disables_on_manual_skip_and_when_media_closes() {
        let mut r = RepeatController::default();
        let t0 = Instant::now();
        let song_a = track("Spotify.exe", "Song A", "Artist A", 20.0, 200.0);
        let empty = MediaMetadataSnapshot::default();

        assert!(r.toggle(&song_a, t0));
        assert!(r.cancel_on_manual_skip());
        assert!(!r.is_enabled());

        assert!(r.toggle(&song_a, t0));
        assert_eq!(
            r.tick(&empty, t0 + Duration::from_secs(1)),
            RepeatAction::SendSetRepeat(false)
        );
        assert!(!r.is_enabled());
    }

    #[test]
    fn a_display_that_missed_a_frame_is_drawn_once_it_is_no_longer_paused() {
        let displays = || ["a", "b"].into_iter();
        let mut outdated = OutdatedDisplays::default();
        assert!(!outdated.due(displays(), |_| false));
        outdated.record("a", false);
        outdated.record("b", true);
        assert!(!outdated.due(displays(), |name| name == "a"));
        assert!(outdated.due(displays(), |_| false));
        // An unplugged display must not keep the others drawing.
        assert!(!outdated.due(["b"].into_iter(), |_| false));
        outdated.record("a", true);
        assert!(!outdated.due(displays(), |_| false));
    }
}
