//! Media (`<video>` / `<audio>`) support for the Uniq engine.
//!
//! What this module DOES do (real, working):
//! * `<video>` / `<audio>` / `<source>` parse and lay out as replaced
//!   boxes (default 300×150 for video, like browsers; audio is a
//!   300×30 control bar).
//! * The full `HTMLMediaElement` JS surface exists: `src`, `currentSrc`,
//!   `play()` / `pause()`, `paused`, `currentTime`, `duration`,
//!   `volume`, `muted`, `loop`, `autoplay`, `controls`, `load()`,
//!   `readyState`, `networkState`, `error`, `canPlayType()`.
//! * A `MediaBackend` trait is the hook a platform decoder plugs into:
//!   on Android the embedder implements it on top of `MediaCodec` /
//!   ExoPlayer and hands the decoded frames back to the engine.
//!   The built-in backend (`video::SoftwareBackend`) decodes
//!   progressive MP4 (H.264 + AAC) in-engine, so `<video src="...mp4">`
//!   plays for real with no platform backend at all.
//!
//! What it does NOT do (be honest about this — see README):
//! * No VP9 / AV1 / H.265 codec and no DASH / MSE / HLS: the built-in
//!   software decoder (`video::SoftwareBackend`) plays progressive
//!   MP4 files (H.264 video + AAC audio) only. YouTube's player
//!   needs MSE/DASH and usually serves VP9/AV1, so its own player
//!   does not play yet; a direct `<video src="...mp4">` does.
//! * No audio output device: decoded PCM is handed to the embedder
//!   through `MediaBackend::audio_samples()`; the engine itself makes
//!   no sound. On Android the embedder feeds it to AudioTrack.
//! * `duration` stays `NaN` until a backend reports metadata.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use crate::net::Fetcher;
use crate::video::SoftwareBackend;
use url::Url;

/// The state of one media element, shared between layout, render and
/// the JS bindings (keyed by the element's node id in js.rs).
#[derive(Clone, Debug)]
pub struct MediaState {
    pub src: String,
    /// The resolved source actually chosen (`<source>` fallback).
    pub current_src: String,
    pub paused: bool,
    pub ended: bool,
    pub current_time: f64,
    /// Seconds, or `None` (NaN to JS) when unknown.
    pub duration: Option<f64>,
    pub volume: f64,
    pub muted: bool,
    pub loop_: bool,
    pub autoplay: bool,
    pub controls: bool,
    /// 0 = empty, 1 = idle, 2 = loading, 3 = no source.
    pub network_state: u16,
    /// 0 = no info, 1 = metadata, 4 = enough data.
    pub ready_state: u16,
    /// Backend error message, if any.
    pub error: Option<String>,
    /// True when a real backend is attached and can play this source.
    pub playable: bool,
}

impl Default for MediaState {
    fn default() -> Self {
        MediaState {
            src: String::new(),
            current_src: String::new(),
            paused: true,
            ended: false,
            current_time: 0.0,
            duration: None,
            volume: 1.0,
            muted: false,
            loop_: false,
            autoplay: false,
            controls: false,
            network_state: 0,
            ready_state: 0,
            error: None,
            playable: false,
        }
    }
}

impl MediaState {
    /// `duration` as JS sees it (`NaN` when unknown).
    pub fn duration_js(&self) -> f64 {
        self.duration.unwrap_or(f64::NAN)
    }
}

/// A decoded video frame handed back by a backend, for painting.
/// (Unused until a backend exists; kept so the trait is complete.)
#[derive(Clone)]
pub struct VideoFrame {
    pub width: u32,
    pub height: u32,
    /// Premultiplied RGBA pixels.
    pub rgba: Vec<u8>,
    /// Presentation time in seconds.
    pub pts: f64,
}

/// The platform media backend. The engine calls these; a real backend
/// (Android `MediaCodec`) implements them. Returning `Err` means "not
/// playable here".
///
/// Backends manage one playback clock per loaded source internally:
/// `load`/`play`/`pause`/`seek` act on the most recently loaded source,
/// while the `*_for_src` methods address a source by its resolved URL
/// (that is how the renderer finds the frame for a particular
/// `<video>` element, and how several videos can play at once).
pub trait MediaBackend {
    /// Human-readable name, e.g. `"android-mediacodec"`.
    fn name(&self) -> &'static str;
    /// Start loading `src`. Returns metadata (duration) when known.
    fn load(&mut self, src: &str) -> Result<Option<f64>, String>;
    /// Start/resume playback.
    fn play(&mut self) -> Result<(), String>;
    /// Pause playback.
    fn pause(&mut self);
    /// Seek to `seconds`.
    fn seek(&mut self, seconds: f64) -> Result<(), String>;
    /// Current playback position, seconds.
    fn position(&self) -> f64;
    /// Latest decoded frame, if any.
    fn current_frame(&self) -> Option<VideoFrame>;
    /// Stop and release the source.
    fn stop(&mut self);
    /// Give the backend the engine's HTTP client (for fetching media
    /// bytes). Default: ignore — backends that decode in-engine
    /// (SoftwareBackend) use it; platform backends fetch themselves.
    fn set_fetcher(&mut self, _fetcher: Rc<RefCell<Fetcher>>) {}
    /// Give the backend the document base URL, for resolving relative
    /// `src` values. Default: ignore.
    fn set_base_url(&mut self, _url: Option<Url>) {}
    /// Latest decoded frame for the video at `src` (resolved URL).
    /// Default: the current frame (single-source backends).
    fn frame_for_src(&self, _src: &str) -> Option<VideoFrame> {
        self.current_frame()
    }
    /// Playback position of the video at `src` (resolved URL).
    /// Default: the current position.
    fn position_for_src(&self, _src: &str) -> Option<f64> {
        Some(self.position())
    }
    /// Intrinsic video size (width, height) for the video at `src`.
    fn video_size_for_src(&self, _src: &str) -> Option<(u32, u32)> {
        None
    }
    /// `canPlayType` answer: `""`, `"maybe"` or `"probably"`.
    fn can_play_type(&self, _mime: &str) -> &'static str {
        ""
    }
    /// Newly decoded audio since the last call: (sample rate Hz,
    /// interleaved s16 PCM samples). `None` when nothing is ready or
    /// the backend has no audio. Embedders pull this to feed audio out.
    fn audio_samples(&mut self) -> Option<(u32, Vec<i16>)> {
        None
    }
}

/// The built-in backend: no codecs, no audio. `play()` "succeeds"
/// (returns `Ok`) so page scripts keep running, but nothing is
/// actually decoded or heard. This is honest plumbing, not playback.
pub struct NoopBackend;

impl MediaBackend for NoopBackend {
    fn name(&self) -> &'static str {
        "none (no decoder in this engine)"
    }
    fn load(&mut self, _src: &str) -> Result<Option<f64>, String> {
        Err("no media decoder in this engine — a platform backend (e.g. Android MediaCodec) is required for playback".to_string())
    }
    fn play(&mut self) -> Result<(), String> {
        Ok(())
    }
    fn pause(&mut self) {}
    fn seek(&mut self, _seconds: f64) -> Result<(), String> {
        Ok(())
    }
    fn position(&self) -> f64 {
        0.0
    }
    fn current_frame(&self) -> Option<VideoFrame> {
        None
    }
    fn stop(&mut self) {}
}

/// Registry of media-element state, keyed by the element's JS id
/// (the same `__uniq_id` js.rs assigns). Also owns the platform media
/// backend (default: `SoftwareBackend` — progressive MP4, H.264+AAC,
/// decoded in-engine; see `video.rs` for its limits).
pub struct MediaRegistry {
    states: RefCell<HashMap<u32, Rc<RefCell<MediaState>>>>,
    backend: RefCell<Box<dyn MediaBackend>>,
}

impl Default for MediaRegistry {
    fn default() -> Self {
        MediaRegistry {
            states: RefCell::new(HashMap::new()),
            backend: RefCell::new(Box::new(SoftwareBackend::new())),
        }
    }
}

impl MediaRegistry {
    pub fn new() -> Self {
        MediaRegistry::default()
    }

    pub fn state_for(&self, id: u32) -> Rc<RefCell<MediaState>> {
        let mut states = self.states.borrow_mut();
        states
            .entry(id)
            .or_insert_with(|| Rc::new(RefCell::new(MediaState::default())))
            .clone()
    }

    pub fn get(&self, id: u32) -> Option<Rc<RefCell<MediaState>>> {
        self.states.borrow().get(&id).cloned()
    }

    /// Ask the backend to load `src`. Returns the duration when known.
    /// A successful load also starts playback: the JS `play()` call is
    /// what reaches here, and it never calls `play()` on the backend
    /// separately.
    pub fn load(&self, src: &str) -> Result<Option<f64>, String> {
        let result = self.backend.borrow_mut().load(src);
        if result.is_ok() {
            let _ = self.backend.borrow_mut().play();
        }
        result
    }

    /// Pause playback on the backend.
    pub fn pause(&self) {
        self.backend.borrow_mut().pause();
    }

    /// Install a real platform backend (e.g. Android MediaCodec).
    pub fn set_backend(&self, backend: Box<dyn MediaBackend>) {
        *self.backend.borrow_mut() = backend;
    }

    /// Name of the current backend.
    pub fn backend_name(&self) -> &'static str {
        self.backend.borrow().name()
    }

    /// Give the backend the engine's HTTP client + document base URL
    /// (used by the built-in software decoder to fetch media bytes).
    pub fn set_fetcher(&self, fetcher: Rc<RefCell<Fetcher>>) {
        self.backend.borrow_mut().set_fetcher(fetcher);
    }

    pub fn set_base_url(&self, url: Option<Url>) {
        self.backend.borrow_mut().set_base_url(url);
    }

    /// Latest decoded frame for the video at `src` (resolved URL), if any.
    pub fn frame_for_src(&self, src: &str) -> Option<VideoFrame> {
        self.backend.borrow().frame_for_src(src)
    }

    /// Playback position of the video at `src` (resolved URL).
    pub fn position_for_src(&self, src: &str) -> Option<f64> {
        self.backend.borrow().position_for_src(src)
    }

    /// Intrinsic video size for the video at `src` (resolved URL).
    pub fn video_size_for_src(&self, src: &str) -> Option<(u32, u32)> {
        self.backend.borrow().video_size_for_src(src)
    }

    /// `canPlayType` answer for a MIME type.
    pub fn can_play_type(&self, mime: &str) -> &'static str {
        self.backend.borrow().can_play_type(mime)
    }

    /// Newly decoded audio (sample rate Hz, interleaved s16 PCM).
    pub fn audio_samples(&self) -> Option<(u32, Vec<i16>)> {
        self.backend.borrow_mut().audio_samples()
    }

    /// Advance every un-paused element's `current_time` from its
    /// backend playback position. The JS runtime calls this after
    /// `eval` / timer pumps, so `video.currentTime` tracks real
    /// playback instead of freezing at 0.
    pub fn sync_times(&self) {
        let states: Vec<Rc<RefCell<MediaState>>> =
            self.states.borrow().values().cloned().collect();
        for state in states {
            let (paused, src) = {
                let st = state.borrow();
                (st.paused, st.current_src.clone())
            };
            if paused || src.is_empty() {
                continue;
            }
            if let Some(pos) = self.position_for_src(&src) {
                state.borrow_mut().current_time = pos;
            }
        }
    }

    /// Snapshot of every media element's state (for embedder status
    /// displays and the render CLI's `--shots` output).
    pub fn media_elements(&self) -> Vec<MediaState> {
        self.states
            .borrow()
            .values()
            .map(|s| s.borrow().clone())
            .collect()
    }
}

/// Default size of a `<video>` element with no CSS size (browsers use
/// 300×150).
pub const VIDEO_DEFAULT_WIDTH: f32 = 300.0;
pub const VIDEO_DEFAULT_HEIGHT: f32 = 150.0;
/// Default size of an `<audio>` element (control bar).
pub const AUDIO_DEFAULT_WIDTH: f32 = 300.0;
pub const AUDIO_DEFAULT_HEIGHT: f32 = 30.0;
