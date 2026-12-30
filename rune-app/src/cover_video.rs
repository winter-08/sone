//! Animated album covers (React `TidalVideoCover`, `videoCoversAtom`): an album with a
//! `videoCover` plays a looping, muted mp4 from `resources.tidal.com/videos/<uuid>/<n>x<n>.mp4`
//! in place of its still cover, on the album page, in the now-playing drawer's cover column and
//! in the full-screen player. Settings > Playback > "Animated album covers" turns it off
//! (`sone.videoCovers.v1` in the shell store, on by default as in React).
//!
//! Separate from music videos (video.rs): no audio branch, backed by Rune's Linux `rune::Player`
//! (`Player::video_only` with per-pipeline `autoplug-sort`, zero-copy `memory:DMABuf` GPU decode
//! and automatic CPU fallback, and 3 s idle parking to `GST_STATE_NULL` when paused).
//!
//! - **Two slots, at most two players.** `Page` is the album page's cover; `Now` is the playing
//!   track's, shared by the drawer and the full player (they show the same track, and the full
//!   player covers the drawer), so one decode serves both.
//! - **Nothing runs unless it shows.** `main::view` works out what each slot should play
//!   ([`wants`]) from what is on screen: the album page with its cover scrolled into view and no
//!   player over it, the drawer's cover column, the full player. The toggle off, `SONE_FX=0`, the
//!   window off screen (`on_visibility`) or a failed cover all leave a slot empty, and an empty
//!   slot has no player and no download. A track change to another album, leaving the page or
//!   closing the drawer/player stops it. While the window is unfocused a player pauses in place
//!   without unmounting its `NativeSurface` (revision-aware dirty tracking settles to
//!   `FrameOutcome::Unchanged`, and `rune::Player` parks its GStreamer pipeline after 3 s while
//!   keeping the paused frame).
//! - **Choose the right file variant.** The 640 file for covers drawn at up to 640 pixels, the
//!   1280 one only above that (React's getTidalVideoUrl brackets); Vulkan samples the decoded
//!   texture directly at the drawn rect (`SurfaceFit::Fill`) with partial-damage repaints.
//! - **Download once, loop locally.** The mp4 is fetched with the backend's shared HTTP client
//!   (`AppState::proxied_http`, what artwork and the video relay use, so the user's proxy
//!   applies) into `$XDG_CACHE_HOME/sone-rune/covers`, and `rune::Player::video_only` loops the
//!   local file directly.
//! - **The still cover shows** until the first frame (an empty `NativeSurface` draws transparent),
//!   and for good after any error (logged once per cover; that cover is not tried again this run).

use rune::{AdapterInfo, Cx, DeviceType, El, MediaSource, Player, PlayerState, RenderTier, RendererKind, Tracked, Waker, el};
use sone_core::AppState;
use sone_core::host::Manager;
use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, LazyLock, Mutex, OnceLock};

/// The React localStorage key, kept in the shell store (rune-shell.json).
const STORE_KEY: &str = "sone.videoCovers.v1";
/// Drawn sizes are rounded up to this many pixels, keeping `Want` stable across minor resizes.
const PX_STEP: u32 = 32;
/// Cached mp4s are pruned to this at startup, oldest first.
const DISK_BUDGET: u64 = 200 * 1024 * 1024;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Slot {
    /// The album page's header cover.
    Page = 0,
    /// The playing track's cover: the drawer's cover column and the full-screen player.
    Now = 1,
}

impl Slot {
    fn name(self) -> &'static str {
        match self { Slot::Page => "page", Slot::Now => "now" }
    }
}

/// What a slot should play: the cover's uuid (or URL), the file size to fetch (640 or 1280),
/// and the pixels it is drawn at.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Want {
    pub uuid: String,
    pub variant: u32,
    pub px: u32,
}

impl Want {
    /// A cover drawn `px` device pixels square.
    pub fn new(uuid: &str, px: f32) -> Option<Want> {
        if uuid.is_empty() || !px.is_finite() || px <= 0.0 {
            return None;
        }
        let variant = variant_for(px);
        let stepped = (px.ceil() as u32).div_ceil(PX_STEP) * PX_STEP;
        Some(Want { uuid: uuid.to_string(), variant, px: stepped.min(variant) })
    }
}

/// The file for a cover drawn `px` pixels square: 640 up to 640, else 1280 (getTidalVideoUrl).
pub fn variant_for(px: f32) -> u32 {
    if px <= 640.0 { 640 } else { 1280 }
}

/// getTidalVideoUrl: a uuid's dashes become path separators; a full URL is used as it is.
pub fn video_url(uuid: &str, variant: u32) -> Option<String> {
    if uuid.is_empty() {
        return None;
    }
    if uuid.starts_with("http") {
        return Some(uuid.to_string());
    }
    Some(format!("https://resources.tidal.com/videos/{}/{variant}x{variant}.mp4", uuid.replace('-', "/")))
}

/// What is on screen that could animate, as `main::view` sees it. Each cover is its
/// `videoCover` and drawn size in points; None when it isn't showing.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scene<'a> {
    pub page: Option<(&'a str, f32)>,
    pub drawer: Option<(&'a str, f32)>,
    pub full: Option<(&'a str, f32)>,
    pub scale: f32,
}

/// What each slot should play for `scene`. The full player, when open, is what the `Now`
/// slot serves (it covers the drawer); the page cover never shows under it.
pub fn wants(scene: &Scene) -> [Option<Want>; 2] {
    let scale = if scene.scale > 0.0 { scene.scale } else { 1.0 };
    let page = if scene.full.is_some() { None } else { scene.page };
    let now = scene.full.or(scene.drawer);
    [page, now].map(|c| c.and_then(|(uuid, pt)| Want::new(uuid, pt * scale)))
}

/// The playing track's animated cover (React `currentTrack.album.videoCover`); none while a
/// music video plays.
pub fn now_cover(v: &crate::controller::View) -> Option<&str> {
    if v.video.is_some() {
        return None;
    }
    v.current.as_ref()?.track["album"]["videoCover"].as_str().filter(|s| !s.is_empty())
}

/// An album page's animated cover (the backend's AlbumPageResponse: the header album's
/// `videoCover`, also given beside it).
pub fn album_cover(page: &serde_json::Value) -> Option<&str> {
    [&page["album"]["videoCover"], &page["videoCover"]].into_iter().filter_map(|v| v.as_str()).find(|s| !s.is_empty())
}

/// A slot's player (or download) as the lifecycle knows it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Running {
    pub want: Want,
    pub paused: bool,
}

/// One slot's next move.
#[derive(Debug, PartialEq, Eq)]
pub enum Step {
    Keep,
    /// Start (replacing whatever runs: a new cover, or another file size of the same one).
    Start { want: Want, paused: bool },
    Stop,
    /// The same file, drawn at another size.
    Resize(u32),
    Pause,
    Resume,
}

/// The lifecycle for one slot: `want` is what should play (already None when the toggle is
/// off, motion is off, the window is off screen or the cover failed), `focused` whether the
/// window has focus (unfocused, a cover holds its frame).
pub fn step(running: Option<&Running>, want: Option<&Want>, focused: bool) -> Step {
    match (running, want) {
        (None, None) => Step::Keep,
        (Some(_), None) => Step::Stop,
        (None, Some(w)) => Step::Start { want: w.clone(), paused: !focused },
        (Some(r), Some(w)) if r.want.uuid != w.uuid || r.want.variant != w.variant => Step::Start { want: w.clone(), paused: !focused },
        (Some(r), Some(w)) if r.want.px != w.px => Step::Resize(w.px),
        (Some(r), Some(_)) if r.paused == focused => if focused { Step::Resume } else { Step::Pause },
        _ => Step::Keep,
    }
}

/// The toggle's state and motion together: whether covers may animate at all.
pub fn on() -> bool {
    enabled() && crate::fx::on()
}

// ------------------------------------------------------------------ GPU / software detection

const RENDERER_UNKNOWN: u8 = 0;
const RENDERER_HARDWARE: u8 = 1;
const RENDERER_SOFTWARE: u8 = 2;

/// Observed from `Cx::gpu_adapter_info()` / `Cx::render_tier()` / `Cx::renderer_kind()` via
/// [`note_renderer`].
static RENDERER_STATE: AtomicU8 = AtomicU8::new(RENDERER_UNKNOWN);

/// Classifies whether Rune's active renderer is software-backed from `Cx` introspection:
/// `DeviceType::Cpu` on `Cx::gpu_adapter_info()`, `RenderTier::is_software()` (`SoftwareCpu` /
/// `SoftwareGpu`, e.g. lavapipe or WARP), or `RendererKind::Cpu`. Returns `None` while the
/// window is still probing or unclassified in a headless runtime.
fn classify_renderer(
    adapter: Option<&AdapterInfo>,
    tier: Option<RenderTier>,
    kind: RendererKind,
) -> Option<bool> {
    if kind.is_cpu() || adapter.is_some_and(|a| a.device_type == DeviceType::Cpu) {
        return Some(true);
    }
    if let Some(t) = tier {
        return Some(t.is_software());
    }
    adapter.map(|_| false)
}

/// Classifies candidate adapters from `rune::gpu_adapters()` before any window `Cx` has reported
/// its active adapter: software-only when no non-CPU adapter exists.
fn adapters_are_software(adapters: &[AdapterInfo]) -> bool {
    adapters.is_empty() || adapters.iter().all(|a| a.device_type == DeviceType::Cpu)
}

/// Captures Rune's active GPU adapter and render tier from `Cx` so [`software_renderer`] and the
/// default animated-cover setting reflect the real renderer without env-var or `/dev/dri`
/// heuristics. Safe to call every frame from `main::view`.
#[allow(dead_code)] // Wired from `main::view` during Phase 2 integration.
pub fn note_renderer<S>(cx: &Cx<S>) {
    let adapter = cx.gpu_adapter_info();
    let tier = cx.render_tier();
    let kind = cx.renderer_kind();
    let Some(is_sw) = classify_renderer(adapter, tier, kind) else { return };
    let next = if is_sw { RENDERER_SOFTWARE } else { RENDERER_HARDWARE };
    let prev = RENDERER_STATE.swap(next, Ordering::AcqRel);
    if prev != next {
        if is_sw {
            let name = adapter.map(|a| a.name.as_str()).filter(|s| !s.is_empty()).unwrap_or("software");
            log::info!("[cover] software rendering ({name}, tier={tier:?}): animated covers are off unless turned on in Settings");
        }
        if USER_ENABLED.load(Ordering::Relaxed) == PREF_UNSET {
            reconcile();
        }
    }
}

/// Whether this process draws on a software renderer. Uses Rune's live `Cx::gpu_adapter_info()` /
/// `Cx::render_tier()` / `Cx::renderer_kind()` once [`note_renderer`] has observed a window, and
/// falls back to `rune::gpu_adapters()` before any window has rendered.
pub fn software_renderer() -> bool {
    match RENDERER_STATE.load(Ordering::Acquire) {
        RENDERER_HARDWARE => false,
        RENDERER_SOFTWARE => true,
        _ => {
            static FALLBACK: OnceLock<bool> = OnceLock::new();
            *FALLBACK.get_or_init(|| {
                let adapters = rune::gpu_adapters();
                let software = adapters_are_software(&adapters);
                if software {
                    log::info!("[cover] software rendering (no hardware GPU adapter): animated covers are off unless turned on in Settings");
                }
                software
            })
        }
    }
}

const PREF_UNSET: u8 = 0;
const PREF_OFF: u8 = 1;
const PREF_ON: u8 = 2;

/// Explicit user preference from `rune-shell.json` (`PREF_UNSET` defers to `!software_renderer()`).
static USER_ENABLED: LazyLock<AtomicU8> = LazyLock::new(|| {
    let pref = match crate::shell::store_get(STORE_KEY).and_then(|v| v.as_bool()) {
        Some(true) => PREF_ON,
        Some(false) => PREF_OFF,
        None => PREF_UNSET,
    };
    AtomicU8::new(pref)
});

/// Settings' "Animated album covers" (React videoCoversAtom, default on unless software-rendered).
pub fn enabled() -> bool {
    match USER_ENABLED.load(Ordering::Relaxed) {
        PREF_ON => true,
        PREF_OFF => false,
        _ => !software_renderer(),
    }
}

pub fn set_enabled(on: bool) {
    USER_ENABLED.store(if on { PREF_ON } else { PREF_OFF }, Ordering::Relaxed);
    crate::shell::store_set(STORE_KEY, serde_json::Value::Bool(on));
    log::info!("[cover] animated covers {}", if on { "on" } else { "off" });
    reconcile();
}

// ------------------------------------------------------------------ surfaces & reactivity

static WAKER: OnceLock<Waker> = OnceLock::new();

/// Per-slot reactive invalidation token: read inside `showing` / `layer` so cached `pane` regions
/// rebuild whenever a slot swaps `rune::Player` instances (new cover, variant upgrade, failure,
/// stop), while pausing or resuming keeps the same `Player` mounted with zero rebuilds.
static SLOT_REV: [LazyLock<Tracked<()>>; 2] = [
    LazyLock::new(|| Tracked::new(())),
    LazyLock::new(|| Tracked::new(())),
];

fn touch_slot(slot: Slot) {
    Tracked::touch(&SLOT_REV[slot as usize]);
}

fn notify_ui() {
    crate::controller::bump();
    if let Some(w) = WAKER.get() {
        w();
    }
}

/// From the main window's setup: wakes the window immediately when a slot mounts, swaps, or stops
/// its `rune::Player` (video frames themselves wake mounted windows directly via `El::video`).
pub fn set_waker(w: Waker) {
    let _ = WAKER.set(w);
}

/// Whether `slot` currently has an active `rune::Player` to mount over the still cover.
///
/// Stays `true` while paused (unfocused): upstream `NativeSurface` uses revision-aware dirty
/// tracking and settles to `FrameOutcome::Unchanged`, and `rune::Player` parks its GStreamer
/// pipeline after 3 s while holding the last frame — eliminating unmount/remount churn. Before the
/// first frame lands, `El::video` paints transparent so the still cover underneath stays visible.
pub fn showing(slot: Slot) -> bool {
    let _ = *SLOT_REV[slot as usize];
    M.lock().unwrap().live[slot as usize].as_ref().is_some_and(|l| l.player.is_some())
}

/// The element that shows `slot`'s `rune::Player`, `side` points square with `radius` corners,
/// laid over the still cover while [`showing`].
pub fn layer(slot: Slot, side: f32, radius: f32) -> El {
    let _ = *SLOT_REV[slot as usize];
    let player = M.lock().unwrap().live[slot as usize].as_ref().and_then(|l| l.player.clone());
    let base = el().absolute(0.0, 0.0).size(side, side).radius(radius).clip_rounded(radius).a11y_hidden();
    match player {
        Some(p) => base.video(&p, rune::SurfaceFit::Fill),
        None => base,
    }
}

// ------------------------------------------------------------------ the lifecycle

struct Live {
    want: Want,
    paused: bool,
    /// Cleared when this slot entry is replaced or stopped: ignores late downloads / callbacks.
    alive: Arc<AtomicBool>,
    /// None while the file downloads.
    player: Option<Player>,
}

#[derive(Default)]
struct Module {
    wants: [Option<Want>; 2],
    hidden: bool,
    unfocused: bool,
    live: [Option<Live>; 2],
    failed: HashSet<String>,
}

static M: LazyLock<Mutex<Module>> = LazyLock::new(Default::default);

/// From `main::view`: what each slot should play now.
pub fn sync(wants: [Option<Want>; 2]) {
    {
        let mut m = M.lock().unwrap();
        if m.wants == wants {
            return;
        }
        m.wants = wants;
    }
    reconcile();
}

/// From `on_visibility`: off screen, every cover stops (and starts again when shown).
pub fn set_shown(shown: bool) {
    let changed = {
        let mut m = M.lock().unwrap();
        std::mem::replace(&mut m.hidden, !shown) != !shown
    };
    if changed {
        reconcile();
    }
}

/// From the window's focus hook: unfocused, covers hold their frame.
pub fn set_focused(focused: bool) {
    let changed = {
        let mut m = M.lock().unwrap();
        std::mem::replace(&mut m.unfocused, !focused) != !focused
    };
    if changed {
        reconcile();
    }
}

fn reconcile() {
    let mut retired = Vec::new();
    let mut starts = Vec::new();
    let mut toggles: Vec<(Player, bool)> = Vec::new();
    let mut touched = [false; 2];
    {
        let mut m = M.lock().unwrap();
        let gate = on() && !m.hidden;
        let focused = !m.unfocused;
        for slot in [Slot::Page, Slot::Now] {
            let i = slot as usize;
            let want = m.wants[i].clone().filter(|w| gate && !m.failed.contains(&w.uuid));
            let running = m.live[i].as_ref().map(|l| Running { want: l.want.clone(), paused: l.paused });
            match step(running.as_ref(), want.as_ref(), focused) {
                Step::Keep => {}
                Step::Stop => {
                    if let Some(l) = m.live[i].take() {
                        log::info!("[cover] stop {} {}", slot.name(), l.want.uuid);
                        retired.push(l);
                    }
                    touched[i] = true;
                }
                Step::Start { want, paused } => {
                    if let Some(old) = m.live[i].take() {
                        retired.push(old);
                    }
                    touched[i] = true;
                    log::info!("[cover] start {} {} {}px of {}{}", slot.name(), want.uuid, want.px, want.variant, if paused { " (paused)" } else { "" });
                    let alive = Arc::new(AtomicBool::new(true));
                    starts.push((slot, want.clone(), alive.clone()));
                    m.live[i] = Some(Live { want, paused, alive, player: None });
                }
                Step::Resize(px) => {
                    if let Some(l) = m.live[i].as_mut() {
                        l.want.px = px;
                    }
                }
                Step::Pause | Step::Resume => {
                    let paused = !focused;
                    if let Some(l) = m.live[i].as_mut() {
                        log::info!("[cover] {} {}", if paused { "pause" } else { "resume" }, slot.name());
                        l.paused = paused;
                        if let Some(p) = &l.player {
                            toggles.push((p.clone(), paused));
                        }
                    }
                }
            }
        }
    }
    for l in retired {
        retire(l);
    }
    for (p, paused) in toggles {
        if paused {
            p.pause();
        } else {
            p.play();
        }
    }
    let mut any_touched = false;
    for slot in [Slot::Page, Slot::Now] {
        if touched[slot as usize] {
            touch_slot(slot);
            any_touched = true;
        }
    }
    if any_touched {
        notify_ui();
    }
    // (after the lock: a cached file launches its player at once, which takes `M`)
    for (slot, want, alive) in starts {
        fetch(slot, want, alive);
    }
}

/// Retires a replaced or stopped `Player`: pauses immediately; dropping the last `Player` handle
/// (once the view rebuilds) stops its background worker thread and tears down GStreamer off-UI.
fn retire(l: Live) {
    l.alive.store(false, Ordering::Relaxed);
    if let Some(p) = l.player {
        p.pause();
        drop(p);
    }
}

/// A cover that can't play: the still stays, and this cover isn't tried again this run.
fn fail(slot: Slot, alive: &Arc<AtomicBool>, uuid: &str, why: &str) {
    let gone = {
        let mut m = M.lock().unwrap();
        if m.failed.insert(uuid.to_string()) {
            log::warn!("[cover] {uuid}: {why}; showing the still cover");
        }
        match &m.live[slot as usize] {
            Some(l) if Arc::ptr_eq(&l.alive, alive) => m.live[slot as usize].take(),
            _ => None,
        }
    };
    if let Some(l) = gone {
        retire(l);
        touch_slot(slot);
        notify_ui();
    }
}

// ------------------------------------------------------------------ download

fn cache_dir() -> PathBuf {
    let base = std::env::var_os("XDG_CACHE_HOME").map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".cache")))
        .unwrap_or_else(std::env::temp_dir);
    base.join("sone-rune").join("covers")
}

/// The cached file's name: the uuid and size (a URL is hashed).
fn file_name(uuid: &str, variant: u32) -> String {
    if !uuid.is_empty() && uuid.chars().all(|c| c.is_ascii_alphanumeric() || c == '-') {
        format!("{uuid}-{variant}.mp4")
    } else {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        uuid.hash(&mut h);
        format!("{:016x}-{variant}.mp4", h.finish())
    }
}

/// Fetches the cover's file if it isn't cached, then starts its player (unless the slot
/// moved on meanwhile).
fn fetch(slot: Slot, want: Want, alive: Arc<AtomicBool>) {
    let path = cache_dir().join(file_name(&want.uuid, want.variant));
    if path.is_file() {
        // (touched, so the pruning keeps covers in use)
        let _ = std::fs::File::options().append(true).open(&path).and_then(|f| f.set_modified(std::time::SystemTime::now()));
        launch(slot, &want, &alive, &path);
        return;
    }
    let Some(url) = video_url(&want.uuid, want.variant) else { return };
    sone_core::host::async_runtime::spawn(async move {
        let got: Result<Vec<u8>, String> = async {
            let client = crate::host().state::<AppState>().proxied_http.client().map_err(|e| e.to_string())?;
            let r = client.get(&url).send().await.map_err(|e| e.to_string())?;
            if !r.status().is_success() {
                return Err(format!("HTTP {}", r.status()));
            }
            r.bytes().await.map(|b| b.to_vec()).map_err(|e| e.to_string())
        }.await;
        if !alive.load(Ordering::Relaxed) {
            return;
        }
        let bytes = match got {
            Ok(b) => b,
            Err(e) => return fail(slot, &alive, &want.uuid, &e),
        };
        let tmp = path.with_extension(format!("part{}", std::process::id()));
        let saved = std::fs::create_dir_all(cache_dir()).and_then(|_| std::fs::write(&tmp, &bytes)).and_then(|_| std::fs::rename(&tmp, &path));
        if let Err(e) = saved {
            let _ = std::fs::remove_file(&tmp);
            return fail(slot, &alive, &want.uuid, &format!("couldn't cache it: {e}"));
        }
        launch(slot, &want, &alive, &path);
    });
}

/// Trims the cover cache to `DISK_BUDGET`, oldest first (at startup, off the UI thread).
pub fn prune_disk_cache() {
    std::thread::spawn(|| {
        let Ok(rd) = std::fs::read_dir(cache_dir()) else { return };
        let mut files: Vec<(std::time::SystemTime, u64, PathBuf)> = rd.filter_map(|e| e.ok())
            .filter_map(|e| {
                let m = e.metadata().ok()?;
                m.is_file().then(|| (m.modified().unwrap_or(std::time::UNIX_EPOCH), m.len(), e.path()))
            })
            .collect();
        let mut total: u64 = files.iter().map(|f| f.1).sum();
        files.sort_by_key(|f| f.0);
        for (_, len, path) in files {
            if total <= DISK_BUDGET {
                break;
            }
            if std::fs::remove_file(&path).is_ok() {
                total -= len;
            }
        }
    });
}

// ------------------------------------------------------------------ rune::Player launch

/// Starts a looping, video-only `rune::Player` for the cached local mp4 file.
fn launch(slot: Slot, want: &Want, alive: &Arc<AtomicBool>, path: &std::path::Path) {
    let player = Player::video_only(MediaSource::File(path.to_path_buf()));
    player.set_looping(true);
    let paused = {
        let mut m = M.lock().unwrap();
        match m.live[slot as usize].as_mut() {
            Some(l) if Arc::ptr_eq(&l.alive, alive) => {
                l.player = Some(player.clone());
                l.paused
            }
            // the slot moved on while this downloaded
            _ => return,
        }
    };
    if !paused {
        player.play();
    }
    // Never capture `player` in the waker closure (that would form an `Arc<Shared>` cycle); look
    // up the slot's current player via `M` outside `Player`'s locks.
    let (live, uuid) = (alive.clone(), want.uuid.clone());
    let first_ready = Arc::new(AtomicBool::new(true));
    player.set_waker(Arc::new(move || {
        if !live.load(Ordering::Relaxed) {
            return;
        }
        let current = {
            let m = M.lock().unwrap();
            m.live[slot as usize]
                .as_ref()
                .filter(|l| Arc::ptr_eq(&l.alive, &live))
                .and_then(|l| l.player.clone())
        };
        let Some(p) = current else { return };
        match p.state() {
            PlayerState::Failed(err) => fail(slot, &live, &uuid, &err),
            PlayerState::Ready | PlayerState::Playing => {
                if let Some((w, h)) = p.natural_size()
                    && first_ready.swap(false, Ordering::Relaxed)
                {
                    log::info!("[cover] ready {} {uuid} {w}x{h} ({:?})", slot.name(), p.decode_path());
                }
            }
            _ => {}
        }
    }));
    if alive.load(Ordering::Relaxed) {
        touch_slot(slot);
        notify_ui();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renderer_classification_uses_gpu_adapter_and_tier() {
        let cpu = AdapterInfo::new(DeviceType::Cpu, rune::wgpu::Backend::Vulkan);
        let dgpu = AdapterInfo::new(DeviceType::DiscreteGpu, rune::wgpu::Backend::Vulkan);
        let igpu = AdapterInfo::new(DeviceType::IntegratedGpu, rune::wgpu::Backend::Vulkan);

        assert_eq!(classify_renderer(None, None, RendererKind::Gpu), None);
        assert_eq!(classify_renderer(None, None, RendererKind::Cpu), Some(true));
        assert_eq!(classify_renderer(Some(&cpu), None, RendererKind::Gpu), Some(true));
        assert_eq!(classify_renderer(Some(&dgpu), Some(RenderTier::HardwareGpu), RendererKind::Gpu), Some(false));
        assert_eq!(classify_renderer(Some(&igpu), None, RendererKind::Gpu), Some(false));
        assert_eq!(classify_renderer(None, Some(RenderTier::SoftwareGpu), RendererKind::Gpu), Some(true));
        assert_eq!(classify_renderer(None, Some(RenderTier::SoftwareCpu), RendererKind::Gpu), Some(true));
        assert_eq!(classify_renderer(None, Some(RenderTier::HardwareGpu), RendererKind::Gpu), Some(false));

        assert!(adapters_are_software(&[]));
        assert!(adapters_are_software(std::slice::from_ref(&cpu)));
        assert!(!adapters_are_software(&[dgpu, cpu]));
    }

    #[test]
    fn note_renderer_reads_cx_render_tier() {
        let mut rt = rune::Runtime::new(
            (),
            |_, cx| {
                note_renderer(cx);
                el()
            },
            (200.0, 100.0),
            rune::Env::default(),
        );
        rt.set_render_tier(Some(RenderTier::SoftwareGpu));
        rt.frame(0.0);
        assert!(software_renderer());

        rt.set_render_tier(Some(RenderTier::HardwareGpu));
        rt.frame(1.0 / 60.0);
        assert!(!software_renderer());

        RENDERER_STATE.store(RENDERER_UNKNOWN, Ordering::Release);
    }

    #[test]
    fn urls_follow_get_tidal_video_url() {
        assert_eq!(video_url("ab-cd-ef", 640).as_deref(), Some("https://resources.tidal.com/videos/ab/cd/ef/640x640.mp4"));
        assert_eq!(video_url("ab-cd-ef", 1280).as_deref(), Some("https://resources.tidal.com/videos/ab/cd/ef/1280x1280.mp4"));
        assert_eq!(video_url("https://x.test/a.mp4", 640).as_deref(), Some("https://x.test/a.mp4"));
        assert_eq!(video_url("", 640), None);
    }

    #[test]
    fn the_file_follows_the_drawn_pixels() {
        assert_eq!(variant_for(180.0), 640);
        assert_eq!(variant_for(640.0), 640);
        assert_eq!(variant_for(641.0), 1280);
        // the album page's 180 pt cover at 2x: the 640 file, scaled to 384 px (a 32 px step)
        assert_eq!(Want::new("u", 360.0), Some(Want { uuid: "u".into(), variant: 640, px: 384 }));
        // never scaled above the file
        assert_eq!(Want::new("u", 630.0).unwrap().px, 640);
        assert_eq!(Want::new("u", 1500.0), Some(Want { uuid: "u".into(), variant: 1280, px: 1280 }));
        assert_eq!(Want::new("", 300.0), None);
        assert_eq!(Want::new("u", 0.0), None);
    }

    #[test]
    fn the_full_player_takes_the_shared_slot_and_hides_the_page() {
        let page = Some(("p", 180.0));
        let drawer = Some(("n", 300.0));
        let s = Scene { page, drawer, full: None, scale: 1.0 };
        let [p, n] = wants(&s);
        assert_eq!(p.unwrap().uuid, "p");
        assert_eq!(n.as_ref().unwrap().px, 320);
        assert_eq!(n.unwrap().variant, 640);
        // the full player opens over both, drawn large: one decode, the 1280 file
        let s = Scene { full: Some(("n", 868.0)), ..s };
        let [p, n] = wants(&s);
        assert_eq!(p, None);
        assert_eq!(n, Some(Want { uuid: "n".into(), variant: 1280, px: 896 }));
        assert_eq!(wants(&Scene::default()), [None, None]);
    }

    #[test]
    fn lifecycle() {
        let w = Want::new("a", 180.0).unwrap();
        let run = |want: &Want, paused| Running { want: want.clone(), paused };
        // nothing wanted, nothing running
        assert_eq!(step(None, None, true), Step::Keep);
        // shows: start, paused if the window is unfocused
        assert_eq!(step(None, Some(&w), true), Step::Start { want: w.clone(), paused: false });
        assert_eq!(step(None, Some(&w), false), Step::Start { want: w.clone(), paused: true });
        // steady
        assert_eq!(step(Some(&run(&w, false)), Some(&w), true), Step::Keep);
        assert_eq!(step(Some(&run(&w, true)), Some(&w), false), Step::Keep);
        // focus
        assert_eq!(step(Some(&run(&w, false)), Some(&w), false), Step::Pause);
        assert_eq!(step(Some(&run(&w, true)), Some(&w), true), Step::Resume);
        // hidden, toggled off, page left, failed: the want is gone, so it stops
        assert_eq!(step(Some(&run(&w, false)), None, true), Step::Stop);
        // another album (a track change, another page): restart
        let b = Want::new("b", 180.0).unwrap();
        assert_eq!(step(Some(&run(&w, false)), Some(&b), true), Step::Start { want: b, paused: false });
        // the same cover drawn larger than its file: the 1280 file
        let big = Want::new("a", 900.0).unwrap();
        assert_eq!(step(Some(&run(&w, false)), Some(&big), true), Step::Start { want: big, paused: false });
        // the same file at another size: rescale in place
        let wider = Want::new("a", 300.0).unwrap();
        assert_eq!(step(Some(&run(&w, false)), Some(&wider), true), Step::Resize(320));
    }

    #[test]
    fn cache_names() {
        assert_eq!(file_name("ab-cd", 640), "ab-cd-640.mp4");
        assert!(file_name("https://x/y.mp4", 1280).ends_with("-1280.mp4"));
        assert!(!file_name("../../etc", 640).contains('/'));
    }
}
