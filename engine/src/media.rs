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
//!
//! What it does NOT do (be honest about this — see README):
//! * This crate ships with `NoopBackend` only: there is **no codec and
//!   no audio output in the engine itself**. `play()` resolves its
//!   promise (so page scripts don't crash) but no frames are decoded
//!   and no sound comes out; `duration` stays `NaN` until a backend
//!   reports metadata. A real browser needs a media stack — that is a
//!   platform integration, not something to fake in a layout engine.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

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
/// backend (default: `NoopBackend` — no decoder).
pub struct MediaRegistry {
    states: RefCell<HashMap<u32, Rc<RefCell<MediaState>>>>,
    backend: RefCell<Box<dyn MediaBackend>>,
}

impl Default for MediaRegistry {
    fn default() -> Self {
        MediaRegistry {
            states: RefCell::new(HashMap::new()),
            backend: RefCell::new(Box::new(NoopBackend)),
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
    pub fn load(&self, src: &str) -> Result<Option<f64>, String> {
        self.backend.borrow_mut().load(src)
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
}

/// Default size of a `<video>` element with no CSS size (browsers use
/// 300×150).
pub const VIDEO_DEFAULT_WIDTH: f32 = 300.0;
pub const VIDEO_DEFAULT_HEIGHT: f32 = 150.0;
/// Default size of an `<audio>` element (control bar).
pub const AUDIO_DEFAULT_WIDTH: f32 = 300.0;
pub const AUDIO_DEFAULT_HEIGHT: f32 = 30.0;
