//! Music videos: TIDAL serves HLS (H.264 + AAC, 180p to 1080p). GStreamer plays it: `playbin3`
//! downloads and demuxes, decodes in software (`avdec_h264`; see `init` for why not the GPU),
//! and plays the sound through the default output. Pictures go to an
//! `appsink`, which hands each frame over on the pipeline clock; we copy its NV12 planes into a
//! Rune [`NativeSurface`], which converts them to colour on the GPU and wakes the window.
//!
//! Pacing: the window runs at the display's refresh (120 Hz here) whatever the video's rate.
//! A frame is released when its presentation time comes up, `RENDER_DELAY` early to cover the
//! wake, the draw and the compositor, and Rune shows it at the next refresh, so each frame stays
//! up for the refreshes until the next one is due (25 fps at 120 Hz: 5, 5, 5, 5, 4). Sound and
//! picture share GStreamer's clock, which keeps them in sync. Nothing redraws between frames,
//! and a paused video draws nothing at all.
//!
//! Kept on SONE's dedicated `playbin3` pipeline rather than `rune::Player`: TIDAL's HLS music
//! videos rely on `playbin3` + `hlsdemux2` `start-bitrate = 50_000_000` (starting at High instead
//! of 180p/360p), `appsink` `render-delay = 12 ms` + `qos` for 120 Hz A-V pacing, `SONE_VIDEO_TRACE`
//! per-frame PTS telemetry, and paused-preroll quality-switch start-seeks. HW decoders are demoted
//! to `Rank::MARGINAL` (not `Rank::NONE`) so `playbin3` picks `avdec_h264` (`PRIMARY`) while
//! `rune::Player`'s per-pipeline `autoplug-sort` in `cover_video.rs` can still promote matching-GPU
//! zero-copy `memory:DMABuf` decoders.

use gstreamer as gst;
use gstreamer_app as gst_app;
use gstreamer_video as gst_video;
use gst::prelude::*;
use gst_video::prelude::*;
use rune::native_surface::{ByteFrame, ColorInfo, Format, Matrix, Transfer};
use rune::{NativeSurface, Waker};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

/// How early a frame leaves the pipeline: about one 120 Hz refresh for the wake and draw, plus
/// a little for the compositor. Lip sync tolerates far more; this keeps the picture on time.
const RENDER_DELAY: Duration = Duration::from_millis(12);

#[derive(Clone, Debug, PartialEq)]
pub enum State {
    /// Opening, buffering, or seeking: show the poster or the last frame with a spinner.
    Loading,
    Playing,
    Paused,
    Ended,
    Failed(String),
}

struct Shared {
    state: Mutex<Inner>,
    frames: AtomicU64,
    generation: u64,
}

struct Inner {
    want_play: bool,
    buffering: bool,
    seeking: bool,
    first_frame: bool,
    ended: bool,
    failed: Option<String>,
    size: Option<(u32, u32)>,
    /// Where to start once the pipeline has prerolled (a quality switch carries on from here).
    start: Option<f64>,
}

struct Session {
    pipeline: gst::Element,
    shared: Arc<Shared>,
}

static SURFACE: OnceLock<NativeSurface> = OnceLock::new();
static SESSION: Mutex<Option<Session>> = Mutex::new(None);
static GENERATION: AtomicU64 = AtomicU64::new(0);
static TRACE: OnceLock<Option<Mutex<std::fs::File>>> = OnceLock::new();

/// The surface every video draws into (one video plays at a time).
pub fn surface() -> &'static NativeSurface {
    SURFACE.get_or_init(NativeSurface::new)
}

/// From the main window's setup: each pushed frame wakes it to draw.
pub fn set_waker(w: Waker) {
    surface().set_waker(w);
}

fn changed() {
    crate::controller::bump();
}

fn notify(name: &str, payload: String) {
    crate::controller::on_backend_event(name, &payload);
}

/// `SONE_VIDEO_TRACE=path`: one line per frame handed to the surface and per frame Rune
/// submitted to the GPU (`push`/`draw`, frame id, monotonic ms, pts ms), to check pacing.
fn trace(kind: &str, id: u64, pts_ms: f64) {
    let t = TRACE.get_or_init(|| std::env::var_os("SONE_VIDEO_TRACE").and_then(|p| std::fs::File::create(p).ok()).map(Mutex::new));
    if let Some(f) = t {
        use std::io::Write;
        static T0: OnceLock<Instant> = OnceLock::new();
        let ms = T0.get_or_init(Instant::now).elapsed().as_secs_f64() * 1000.0;
        let _ = writeln!(f.lock().unwrap(), "{kind} {id} {ms:.3} {pts_ms:.3}");
    }
}

/// Whether `SONE_VIDEO_HW` explicitly opts back into hardware video decoding.
fn hw_decode_enabled(val: Option<&str>) -> bool {
    let Some(v) = val.map(str::trim) else { return false };
    !v.is_empty() && v != "0" && !v.eq_ignore_ascii_case("false")
}

/// Feature names explicitly configured in `GST_PLUGIN_FEATURE_RANK`, left untouched.
fn user_ranked_features(env: Option<&str>) -> std::collections::HashSet<&str> {
    env.unwrap_or("")
        .split(',')
        .filter_map(|e| e.split(':').next())
        .map(str::trim)
        .filter(|f| !f.is_empty())
        .collect()
}

/// GStreamer initialization for music videos (`playbin3`).
fn init() -> Result<(), String> {
    static INIT: OnceLock<Result<(), String>> = OnceLock::new();
    INIT.get_or_init(|| {
        gst::init().map_err(|e| e.to_string())?;
        // Software decoding for `playbin3`. TIDAL's videos stop at 1080p H.264, which libav
        // decodes for about 1% of a core here, while GPU decoders (`nvcodec` across 1.22 `*sldec`
        // / 1.24+ `nvautogpu*` / `nv*dec`, VA-API, QSV, V4L2, Vulkan) cost more on this CPU-bytes
        // `appsink` path: every frame is copied back from the GPU on the CPU (6-7% at 720p) and a
        // CUDA/VA context adds ~130-300 MB (measured 2026-11-09 with video_check.py, and upstream
        // 8ea067dc).
        //
        // Demote to `Rank::MARGINAL` (64) rather than `Rank::NONE` (0): `playbin3` still picks
        // `avdec_h264` (`PRIMARY` = 256) strictly ahead of `MARGINAL`, while `decodebin` still
        // includes `MARGINAL` factories in `autoplug-sort` so `cover_video.rs`'s `rune::Player`
        // can promote matching-GPU zero-copy `memory:DMABuf` decoders per pipeline.
        // `SONE_VIDEO_HW=1` keeps GStreamer's natural ranks; features named in
        // `GST_PLUGIN_FEATURE_RANK` keep the rank the user gave them.
        let hw = hw_decode_enabled(std::env::var("SONE_VIDEO_HW").ok().as_deref());
        if !hw {
            let rank_env = std::env::var("GST_PLUGIN_FEATURE_RANK").ok();
            let user_named = user_ranked_features(rank_env.as_deref());
            // Query video decoders first, then check `HARDWARE` per factory (`DECODER | HARDWARE`
            // in `factories_with_type` ORs non-media flags and would match `avdec_*` too).
            let factories = gst::ElementFactory::factories_with_type(
                gst::ElementFactoryType::DECODER | gst::ElementFactoryType::MEDIA_VIDEO,
                gst::Rank::MARGINAL,
            );
            for f in factories {
                let is_hw = f.has_type(gst::ElementFactoryType::HARDWARE)
                    || f.plugin_name().is_some_and(|p| {
                        matches!(
                            p.as_str(),
                            "nvcodec" | "va" | "vaapi" | "qsv" | "v4l2codecs" | "vulkan"
                        )
                    });
                if is_hw && !user_named.contains(f.name().as_str()) {
                    f.set_rank(gst::Rank::MARGINAL);
                }
            }
        }
        if std::env::var_os("SONE_VIDEO_TRACE").is_some() {
            surface().set_observer(Arc::new(|t| {
                if t.completed_at.is_none() {
                    trace("draw", t.frame_id, 0.0);
                }
            }));
        }
        Ok(())
    })
    .clone()
}

/// Start playing `url` (an HLS master playlist, through hls_relay.rs) from `at` seconds,
/// replacing whatever video was open.
pub fn open(url: &str, volume: f32, at: f64) -> Result<(), String> {
    close();
    init()?;
    let generation = GENERATION.fetch_add(1, Ordering::Relaxed) + 1;
    let shared = Arc::new(Shared {
        state: Mutex::new(Inner { want_play: true, buffering: false, seeking: false, first_frame: false, ended: false, failed: None, size: None, start: (at > 0.5).then_some(at) }),
        frames: AtomicU64::new(0),
        generation,
    });

    let pipeline = gst::ElementFactory::make("playbin3").property("uri", url).build().map_err(|e| e.to_string())?;
    // Start on the best variant the master playlist offers (React's hls.js player shows High
    // from the first segment); adaptive streaming still steps down if the network can't keep up.
    pipeline.downcast_ref::<gst::Bin>().ok_or("playbin3 is not a bin")?.connect_deep_element_added(|_, _, e| {
        let factory = e.factory().map(|f| f.name().to_string()).unwrap_or_default();
        if e.factory().is_some_and(|f| f.klass().contains("Decoder")) {
            log::info!("[video] decoder: {factory}");
        }
        if factory == "hlsdemux2" || factory == "hlsdemux" {
            if e.find_property("start-bitrate").is_some() {
                e.set_property("start-bitrate", 50_000_000u32);
            }
        }
    });
    // No subtitles; sound and picture only, with the software volume (it follows the app's).
    pipeline.set_property_from_str("flags", "video+audio+soft-volume");
    pipeline.set_property("volume", volume.clamp(0.0, 1.0) as f64);

    let sink = gst_app::AppSink::builder()
        .caps(&gst::Caps::builder("video/x-raw").field("format", gst::List::new(["NV12", "I420"])).build())
        .sync(true)
        .max_buffers(2)
        .enable_last_sample(false)
        .build();
    sink.set_property("render-delay", RENDER_DELAY.as_nanos() as u64);
    sink.set_property("qos", true);
    let sh = shared.clone();
    sink.set_callbacks(
        gst_app::AppSinkCallbacks::builder()
            .new_sample(move |s| {
                let sample = s.pull_sample().map_err(|_| gst::FlowError::Eos)?;
                push_sample(&sh, &sample);
                Ok(gst::FlowSuccess::Ok)
            })
            .build(),
    );
    let convert = gst::ElementFactory::make("videoconvert").build().map_err(|e| e.to_string())?;
    let bin = gst::Bin::new();
    bin.add_many([&convert, sink.upcast_ref()]).map_err(|e| e.to_string())?;
    convert.link(&sink).map_err(|e| e.to_string())?;
    let pad = convert.static_pad("sink").ok_or("videoconvert has no sink pad")?;
    bin.add_pad(&gst::GhostPad::with_target(&pad).map_err(|e| e.to_string())?).map_err(|e| e.to_string())?;
    pipeline.set_property("video-sink", &bin);

    let bus = pipeline.bus().ok_or("no bus")?;
    *SESSION.lock().unwrap() = Some(Session { pipeline: pipeline.clone(), shared: shared.clone() });
    let sh = shared.clone();
    let pl = pipeline.downgrade();
    std::thread::Builder::new().name("video-bus".into()).spawn(move || watch(bus, sh, pl)).map_err(|e| e.to_string())?;
    // Starting later in the video: preroll paused, seek, then play (see `watch`).
    let first = if at > 0.5 { gst::State::Paused } else { gst::State::Playing };
    pipeline.set_state(first).map_err(|e| format!("could not start: {e}"))?;
    changed();
    Ok(())
}

fn current() -> Option<(gst::Element, Arc<Shared>)> {
    SESSION.lock().unwrap().as_ref().map(|s| (s.pipeline.clone(), s.shared.clone()))
}

fn alive(sh: &Shared) -> bool {
    GENERATION.load(Ordering::Relaxed) == sh.generation
}

/// The bus, on its own thread for the session's lifetime: end, errors, buffering, seeks.
fn watch(bus: gst::Bus, sh: Arc<Shared>, pipeline: gst::glib::WeakRef<gst::Element>) {
    use gst::MessageView as M;
    while alive(&sh) {
        let Some(msg) = bus.timed_pop(gst::ClockTime::from_mseconds(100)) else { continue };
        let Some(pl) = pipeline.upgrade() else { break };
        match msg.view() {
            M::Eos(_) => {
                sh.state.lock().unwrap().ended = true;
                changed();
                notify("video-ended", String::new());
            }
            M::Error(e) => {
                let text = e.error().to_string();
                log::warn!("[video] error: {text} ({:?})", e.debug());
                sh.state.lock().unwrap().failed = Some(text.clone());
                let _ = pl.set_state(gst::State::Null);
                changed();
                notify("video-error", serde_json::json!({ "message": text }).to_string());
            }
            // Network streams: hold playback while the buffer refills, as playbin asks.
            M::Buffering(b) => {
                let p = b.percent();
                let mut st = sh.state.lock().unwrap();
                if p < 100 && !st.buffering {
                    st.buffering = true;
                    drop(st);
                    let _ = pl.set_state(gst::State::Paused);
                    changed();
                } else if p >= 100 && st.buffering {
                    st.buffering = false;
                    // Not while a start position is still to be sought: playing first would
                    // show the opening frames (the seek's own AsyncDone starts playback).
                    let play = st.want_play && st.start.is_none() && !st.seeking;
                    drop(st);
                    if play {
                        let _ = pl.set_state(gst::State::Playing);
                    }
                    changed();
                }
            }
            M::AsyncDone(_) => {
                let mut st = sh.state.lock().unwrap();
                if let Some(at) = st.start.take() {
                    st.seeking = true;
                    drop(st);
                    let _ = pl.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE, gst::ClockTime::from_nseconds((at * 1e9) as u64));
                    continue;
                }
                if st.seeking && st.want_play && pl.current_state() != gst::State::Playing && !st.buffering {
                    st.seeking = false;
                    drop(st);
                    let _ = pl.set_state(gst::State::Playing);
                    changed();
                    continue;
                }
                if st.seeking {
                    st.seeking = false;
                    drop(st);
                    changed();
                }
            }
            M::StateChanged(s) if msg.src().is_some_and(|src| src == pl.upcast_ref::<gst::Object>()) => {
                if s.current() == gst::State::Playing || s.current() == gst::State::Paused {
                    changed();
                }
            }
            _ => {}
        }
    }
}

/// Copy one decoded frame's planes, tightly packed, into the surface (NV12; I420's two chroma
/// planes are interleaved on the way, which costs less than converting in the pipeline).
fn push_sample(sh: &Arc<Shared>, sample: &gst::Sample) {
    if !alive(sh) {
        return;
    }
    let (Some(buffer), Some(caps)) = (sample.buffer(), sample.caps()) else { return };
    let Ok(info) = gst_video::VideoInfo::from_caps(caps) else { return };
    let Ok(frame) = gst_video::VideoFrameRef::from_buffer_ref_readable(buffer, &info) else { return };
    // NV12 needs even dimensions; drop a stray last row or column.
    let (w, h) = ((info.width() & !1) as usize, (info.height() & !1) as usize);
    if w == 0 || h == 0 {
        return;
    }
    let mut y = Vec::with_capacity(w * h);
    let mut uv = Vec::with_capacity(w * h / 2);
    let Ok(py) = frame.plane_data(0) else { return };
    let sy = frame.plane_stride()[0] as usize;
    for r in 0..h {
        y.extend_from_slice(&py[r * sy..r * sy + w]);
    }
    match info.format() {
        gst_video::VideoFormat::Nv12 => {
            let Ok(p) = frame.plane_data(1) else { return };
            let s = frame.plane_stride()[1] as usize;
            for r in 0..h / 2 {
                uv.extend_from_slice(&p[r * s..r * s + w]);
            }
        }
        gst_video::VideoFormat::I420 => {
            let (Ok(pu), Ok(pv)) = (frame.plane_data(1), frame.plane_data(2)) else { return };
            let (su, sv) = (frame.plane_stride()[1] as usize, frame.plane_stride()[2] as usize);
            for r in 0..h / 2 {
                let (ru, rv) = (&pu[r * su..r * su + w / 2], &pv[r * sv..r * sv + w / 2]);
                for c in 0..w / 2 {
                    uv.push(ru[c]);
                    uv.push(rv[c]);
                }
            }
        }
        _ => return,
    }
    let c = info.colorimetry();
    let matrix = if c.matrix() == gst_video::VideoColorMatrix::Bt601 || (c.matrix() == gst_video::VideoColorMatrix::Unknown && h < 720) { Matrix::Bt601 } else { Matrix::Bt709 };
    let format = if c.range() == gst_video::VideoColorRange::Range0_255 { Format::Nv12Full } else { Format::Nv12Video };
    // Displayed as browsers and mpv do on an sRGB screen: no transfer conversion of its own.
    let color = ColorInfo { matrix, transfer: Transfer::Srgb, ..ColorInfo::default() };
    let id = sh.frames.fetch_add(1, Ordering::Relaxed) + 1;
    let pts = buffer.pts().map(|t| t.nseconds() as f64 / 1e6).unwrap_or(0.0);
    if let Err(e) = surface().push_bytes(ByteFrame { width: w as u32, height: h as u32, format, color, planes: [y, uv] }, id) {
        log::warn!("[video] frame rejected: {e}");
        return;
    }
    trace("push", id, pts);
    let mut st = sh.state.lock().unwrap();
    let first = !st.first_frame || st.size != Some((w as u32, h as u32));
    st.first_frame = true;
    st.size = Some((w as u32, h as u32));
    drop(st);
    if first {
        changed();
    }
}

pub fn close() {
    let old = SESSION.lock().unwrap().take();
    GENERATION.fetch_add(1, Ordering::Relaxed);
    if let Some(s) = old {
        let _ = s.pipeline.set_state(gst::State::Null);
    }
    surface().clear();
    changed();
}

pub fn is_open() -> bool {
    SESSION.lock().unwrap().is_some()
}

pub fn play() {
    let Some((pl, sh)) = current() else { return };
    let mut st = sh.state.lock().unwrap();
    st.want_play = true;
    if st.ended {
        // Play after the end starts over, as the <video> element does.
        st.ended = false;
        st.seeking = true;
        drop(st);
        let _ = pl.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::KEY_UNIT, gst::ClockTime::ZERO);
    } else {
        let buffering = st.buffering;
        drop(st);
        if buffering {
            changed();
            return;
        }
    }
    let _ = pl.set_state(gst::State::Playing);
    changed();
}

pub fn pause() {
    let Some((pl, sh)) = current() else { return };
    sh.state.lock().unwrap().want_play = false;
    let _ = pl.set_state(gst::State::Paused);
    changed();
}

pub fn seek(secs: f64) {
    let Some((pl, sh)) = current() else { return };
    {
        let mut st = sh.state.lock().unwrap();
        st.seeking = true;
        st.ended = false;
    }
    let t = gst::ClockTime::from_nseconds((secs.max(0.0) * 1e9) as u64);
    let _ = pl.seek_simple(gst::SeekFlags::FLUSH | gst::SeekFlags::ACCURATE, t);
    changed();
}

pub fn set_volume(v: f32) {
    if let Some((pl, _)) = current() {
        pl.set_property("volume", v.clamp(0.0, 1.0) as f64);
    }
}

/// Playback position in seconds, if the pipeline knows it yet.
pub fn position() -> Option<f64> {
    let (pl, _) = current()?;
    pl.query_position::<gst::ClockTime>().map(|t| t.nseconds() as f64 / 1e9)
}

pub fn duration() -> Option<f64> {
    let (pl, _) = current()?;
    pl.query_duration::<gst::ClockTime>().map(|t| t.nseconds() as f64 / 1e9)
}

pub fn state() -> Option<State> {
    let (pl, sh) = current()?;
    let st = sh.state.lock().unwrap();
    Some(if let Some(e) = &st.failed {
        State::Failed(e.clone())
    } else if st.ended {
        State::Ended
    } else if !st.first_frame || st.buffering || st.seeking {
        if st.want_play || !st.first_frame { State::Loading } else { State::Paused }
    } else if st.want_play && pl.current_state() == gst::State::Playing {
        State::Playing
    } else if st.want_play {
        State::Loading
    } else {
        State::Paused
    })
}

/// The picture's size in pixels, once the first frame arrived.
pub fn size() -> Option<(u32, u32)> {
    let (_, sh) = current()?;
    let s = sh.state.lock().unwrap().size;
    s
}

#[cfg(test)]
mod tests {
    use super::{hw_decode_enabled, user_ranked_features};

    #[test]
    fn hw_decode_env_parses_truthy_values_only() {
        assert!(!hw_decode_enabled(None));
        assert!(!hw_decode_enabled(Some("")));
        assert!(!hw_decode_enabled(Some("0")));
        assert!(!hw_decode_enabled(Some("false")));
        assert!(!hw_decode_enabled(Some("FALSE")));
        assert!(hw_decode_enabled(Some("1")));
        assert!(hw_decode_enabled(Some("true")));
    }

    #[test]
    fn user_rank_entries_preserve_named_features() {
        assert!(user_ranked_features(None).is_empty());
        let set = user_ranked_features(Some("qtdemux:256, nvh264dec:MAX , , vah264dec:NONE"));
        assert!(set.contains("qtdemux"));
        assert!(set.contains("nvh264dec"));
        assert!(set.contains("vah264dec"));
        assert!(!set.contains("nvh265dec"));
    }
}
