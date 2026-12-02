//! Software media decoding: progressive MP4 files (H.264 video +
//! AAC audio), decoded in-engine with no system libraries.
//!
//! * Demuxing: the `mp4` crate (pure Rust, progressive MP4 only).
//! * Video: OpenH264 via the `openh264` crate (decoder only). The C
//!   decoder source is bundled in `openh264-sys2` and compiled with
//!   the C compiler at build time — no downloads, no `ffmpeg`, no
//!   `libclang`, no pkg-config. It builds without nasm (SIMD asm is
//!   just disabled, decode is still faster than realtime at 720p).
//! * Audio: Symphonia's pure-Rust AAC decoder, fed raw AAC frames
//!   demuxed by the `mp4` crate (Symphonia's own MP4 demuxer does
//!   not recognise the AAC track in some real ffmpeg-produced
//!   files, so the engine does not use it).
//!
//! What this does NOT do (be honest — see README):
//! * VP9 / AV1 / H.265: no decoder for them in this stack. YouTube's
//!   player serves those by default; only its H.264 (avc1) renditions
//!   and direct progressive-MP4 links play.
//! * DASH / MSE / HLS: YouTube's adaptive streaming needs
//!   `MediaSource` + a DASH client, which the engine does not have
//!   yet. A direct `<video src="...mp4">` (progressive download)
//!   plays for real; YouTube's own player does not — yet.
//! * No audio output device: decoded PCM is handed to the embedder
//!   through `MediaBackend::audio_samples()`; the render CLI just
//!   decodes it (and reports the rate / sample count) without playing
//!   sound. On Android the embedder feeds it to AudioTrack.
//!
//! Memory: the whole file is held in memory once (shared between the
//! video demuxer and the audio reader), plus one copy of the video
//! samples. Files over 256 MiB are refused. Two `<video>` elements
//! with the same resolved `src` share one player (one clock) —
//! browsers give each element its own clock; that is a known v0.3
//! limitation, not a bug in the page.

use std::cell::RefCell;
use std::collections::{HashMap, VecDeque};
use std::io::Cursor;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Instant;

use crate::media::{MediaBackend, VideoFrame};
use crate::net::Fetcher;
use symphonia::core::audio::Signal as _;
use url::Url;

/// Refuse media files larger than this (they are held in memory).
const MAX_MEDIA_BYTES: usize = 256 * 1024 * 1024;

/// One coded video sample, in decode order.
struct VideoSample {
    /// Presentation time, seconds.
    pts: f64,
    /// Keyframe (sync sample): decoding can start here.
    is_sync: bool,
    /// Raw sample bytes (AVCC length-prefixed NAL units).
    bytes: Vec<u8>,
}

/// One coded AAC frame, in decode order.
struct AudioPacket {
    /// Presentation time, seconds.
    pts: f64,
    /// Duration, seconds.
    dur: f64,
    /// Raw AAC frame bytes (no ADTS header; the decoder is configured
    /// from the AudioSpecificConfig in the file).
    bytes: Vec<u8>,
}

/// Symphonia AAC decode state for one file. Audio is demuxed by the
/// `mp4` crate (not Symphonia's own MP4 reader — it fails to
/// recognise the AAC track in some real files) and fed to the decoder
/// as raw frames.
struct AudioState {
    decoder: Box<dyn symphonia::core::codecs::Decoder>,
    /// All AAC frames, in decode order.
    packets: Vec<AudioPacket>,
    /// Next packet index to decode.
    next_packet: usize,
    /// Track timescale (ticks per second; packet timestamps are
    /// `pts * timescale`).
    timescale: u32,
}

/// Sample rate in Hz for an AAC sampling-frequency index.
fn freq_hz(idx: u8) -> u32 {
    match idx {
        0 => 96000,
        1 => 88200,
        2 => 64000,
        3 => 48000,
        4 => 44100,
        5 => 32000,
        6 => 24000,
        7 => 22050,
        8 => 16000,
        9 => 12000,
        10 => 11025,
        11 => 8000,
        12 => 7350,
        _ => 44100,
    }
}

/// One loaded media file: its decoded-video state, playback clock and
/// audio decode state.
struct Player {
    width: u32,
    height: u32,
    duration: f64,
    samples: Vec<VideoSample>,
    /// Sample indices (into `samples`, decode order) sorted by
    /// presentation time.
    presentation: Vec<usize>,
    sps: Vec<u8>,
    pps: Vec<u8>,
    // --- decode state ---
    decoder: Option<openh264::decoder::Decoder>,
    /// Next sample (decode order) to feed.
    next_decode: usize,
    /// Next presentation-order index to assign to a decoded frame.
    next_presentation: usize,
    /// Decoded frames waiting to be shown, in presentation order.
    pending: VecDeque<VideoFrame>,
    /// Last frame shown (held when the clock is between frames).
    current: Option<VideoFrame>,
    /// Decoder already flushed at end of stream.
    flushed: bool,
    // --- playback clock ---
    started_at: Option<Instant>,
    /// Accumulated playback time (pauses / seeks).
    offset: f64,
    paused: bool,
    // --- audio ---
    audio: Option<AudioState>,
    audio_rate: u32,
    /// Decoded PCM not yet pulled by the embedder (interleaved s16).
    pending_audio: Vec<i16>,
    /// Presentation time up to which audio has been decoded.
    audio_decoded_until: f64,
}

/// File bytes shared (zero-copy) between the video demuxer and the
/// audio reader. `Cursor<SharedBytes>` is `Read + Seek + Send + Sync`,
/// which is what both the `mp4` crate and Symphonia need.
struct SharedBytes(Arc<Vec<u8>>);

impl AsRef<[u8]> for SharedBytes {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl Player {
    /// Parse a whole MP4 file (video and/or audio) into a player.
    fn from_bytes(bytes: Arc<Vec<u8>>) -> Result<Player, String> {
        let size = bytes.len() as u64;
        let mut cursor = Cursor::new(SharedBytes(bytes.clone()));
        let mut reader = mp4::Mp4Reader::read_header(&mut cursor, size)
            .map_err(|e| format!("not a playable MP4 file: {e}"))?;

        let mut video_id = None;
        let mut audio_id = None;
        for (id, track) in reader.tracks().iter() {
            match track.track_type() {
                Ok(mp4::TrackType::Video) => video_id = Some(*id),
                Ok(mp4::TrackType::Audio) => audio_id = Some(*id),
                _ => {}
            }
        }
        if video_id.is_none() && audio_id.is_none() {
            return Err("MP4 has no video or audio track".to_string());
        }

        let mut width = 0u32;
        let mut height = 0u32;
        let mut duration = 0f64;
        let mut samples = Vec::new();
        let mut presentation = Vec::new();
        let mut sps = Vec::new();
        let mut pps = Vec::new();

        if let Some(vid) = video_id {
            let track = reader
                .tracks()
                .get(&vid)
                .ok_or("video track vanished")?;
            if track.media_type().map_err(|e| e.to_string())? != mp4::MediaType::H264 {
                return Err(format!(
                    "unsupported video codec {:?} — this engine only decodes H.264 (avc1)",
                    track.media_type().map_err(|e| e.to_string())?
                ));
            }
            width = track.width() as u32;
            height = track.height() as u32;
            duration = duration.max(track.duration().as_secs_f64());
            sps = track
                .sequence_parameter_set()
                .map_err(|e| e.to_string())?
                .to_vec();
            pps = track
                .picture_parameter_set()
                .map_err(|e| e.to_string())?
                .to_vec();
            let timescale = track.timescale() as f64;
            let count = reader.sample_count(vid).map_err(|e| e.to_string())?;
            for i in 1..=count {
                let sample = reader
                    .read_sample(vid, i)
                    .map_err(|e| e.to_string())?
                    .ok_or("short video track")?;
                let pts = (sample.start_time as i64 + sample.rendering_offset as i64) as f64
                    / timescale;
                samples.push(VideoSample {
                    pts,
                    is_sync: sample.is_sync,
                    bytes: sample.bytes.to_vec(),
                });
            }
            presentation = (0..samples.len()).collect();
            presentation.sort_by(|&a, &b| {
                samples[a]
                    .pts
                    .partial_cmp(&samples[b].pts)
                    .unwrap_or(std::cmp::Ordering::Equal)
            });
        }

        if let Some(aid) = audio_id {
            if let Some(track) = reader.tracks().get(&aid) {
                duration = duration.max(track.duration().as_secs_f64());
            }
        }

        // Audio: demux with the `mp4` crate and decode raw AAC frames
        // with Symphonia. (Symphonia's own MP4 demuxer does not
        // recognise the AAC track in some real ffmpeg-produced files,
        // so it is not used; the `mp4` crate path is verified.)
        let mut audio = None;
        if let Some(aid) = audio_id {
            // Copy the track metadata out first: reading samples
            // below needs `&mut reader`.
            let meta = reader.tracks().get(&aid).map(|track| {
                (
                    track.timescale(),
                    track.audio_profile().map(|p| p as u8),
                    track.sample_freq_index().map(|f| f as u8),
                    track.channel_config().map(|c| c as u8),
                )
            });
            if let Some((timescale, Ok(profile), Ok(freq_idx), Ok(channels))) = meta {
                let audio_setup = (|| -> Result<AudioState, String> {
                    let rate = freq_hz(freq_idx);
                    // 2-byte AudioSpecificConfig: profile(5) |
                    // freq_index(4) | channel_config(4).
                    let asc = vec![
                        (profile << 3) | (freq_idx >> 1),
                        ((freq_idx & 1) << 7) | (channels << 3),
                    ];
                    let mut codec_params =
                        symphonia::core::codecs::CodecParameters::new();
                    codec_params.codec = symphonia::core::codecs::CODEC_TYPE_AAC;
                    codec_params.sample_rate = Some(rate);
                    codec_params.time_base =
                        Some(symphonia::core::units::TimeBase::new(1, timescale));
                    codec_params.extra_data = Some(asc.into_boxed_slice());
                    use symphonia::core::audio::Channels;
                    codec_params.channels = match channels {
                        1 => Some(Channels::FRONT_LEFT),
                        2 => Some(Channels::FRONT_LEFT | Channels::FRONT_RIGHT),
                        _ => None,
                    };
                    let decoder = symphonia::default::get_codecs()
                        .make(&codec_params, &Default::default())
                        .map_err(|e| e.to_string())?;
                    let count = reader.sample_count(aid).map_err(|e| e.to_string())?;
                    let mut packets = Vec::with_capacity(count as usize);
                    for i in 1..=count {
                        let sample = reader
                            .read_sample(aid, i)
                            .map_err(|e| e.to_string())?
                            .ok_or("short audio track")?;
                        let pts = (sample.start_time as i64
                            + sample.rendering_offset as i64)
                            as f64
                            / timescale as f64;
                        let dur = sample.duration as f64 / timescale as f64;
                        packets.push(AudioPacket {
                            pts,
                            dur,
                            bytes: sample.bytes.to_vec(),
                        });
                    }
                    Ok(AudioState {
                        decoder,
                        packets,
                        next_packet: 0,
                        timescale,
                    })
                })();
                if let Ok(state) = audio_setup {
                    audio = Some(state);
                }
                // Audio is best-effort: a bad audio track must not
                // break video playback.
            }
        }

        Ok(Player {
            width,
            height,
            duration,
            samples,
            presentation,
            sps,
            pps,
            decoder: None,
            next_decode: 0,
            next_presentation: 0,
            pending: VecDeque::new(),
            current: None,
            flushed: false,
            started_at: None,
            offset: 0.0,
            paused: true,
            audio,
            audio_rate: 0,
            pending_audio: Vec::new(),
            audio_decoded_until: 0.0,
        })
    }

    /// Current playback position, seconds (clamped to the duration).
    fn position(&self) -> f64 {
        let pos = if self.paused {
            self.offset
        } else {
            self.offset
                + self
                    .started_at
                    .map(|a| a.elapsed().as_secs_f64())
                    .unwrap_or(0.0)
        };
        if self.duration > 0.0 {
            pos.min(self.duration)
        } else {
            pos
        }
    }

    fn play(&mut self) {
        if self.duration > 0.0 && self.offset >= self.duration {
            // Replay from the start (loop is handled by the JS layer
            // calling play() again; here we just restart).
            self.offset = 0.0;
            self.reset_decode(0.0);
            self.seek_audio(0.0);
        }
        self.started_at = Some(Instant::now());
        self.paused = false;
    }

    fn pause(&mut self) {
        self.offset = self.position();
        self.started_at = None;
        self.paused = true;
    }

    fn seek(&mut self, seconds: f64) {
        let t = seconds.clamp(0.0, self.duration.max(0.0));
        self.offset = t;
        if !self.paused {
            self.started_at = Some(Instant::now());
        }
        self.reset_decode(t);
        self.seek_audio(t);
    }

    /// Reset video decode state so the next frame request decodes
    /// from the last keyframe at or before `t`.
    fn reset_decode(&mut self, t: f64) {
        if self.samples.is_empty() {
            return;
        }
        // Target sample: last one (presentation order) with pts <= t.
        let d_target = self
            .presentation
            .iter()
            .rev()
            .find(|&&d| self.samples[d].pts <= t)
            .copied()
            .unwrap_or(0);
        // Last keyframe at or before it (decode order).
        let mut d_sync = 0;
        for d in 0..=d_target {
            if self.samples[d].is_sync {
                d_sync = d;
            }
        }
        self.decoder = openh264::decoder::Decoder::new().ok();
        self.next_decode = d_sync;
        // First presentation-order frame produced from here on is the
        // earliest-presenting sample with decode index >= d_sync.
        self.next_presentation = self
            .presentation
            .iter()
            .position(|&d| d >= d_sync)
            .unwrap_or(self.presentation.len());
        self.pending.clear();
        self.current = None;
        self.flushed = false;
    }

    /// Feed one more coded sample to the decoder, pushing any decoded
    /// frame (in presentation order) onto `pending`.
    fn feed_next(&mut self) {
        if self.decoder.is_none() {
            // Lazy creation: the first frame request creates the
            // decoder (a fresh player has none until a seek).
            self.decoder = openh264::decoder::Decoder::new().ok();
            if self.decoder.is_none() {
                return;
            }
        }
        if self.next_decode >= self.samples.len() {
            return;
        }
        let idx = self.next_decode;
        self.next_decode += 1;
        let sample = &self.samples[idx];
        let annexb = avcc_to_annexb(&sample.bytes, &self.sps, &self.pps, sample.is_sync);
        let Some(decoder) = &mut self.decoder else {
            return;
        };
        match decoder.decode(&annexb) {
            Ok(Some(yuv)) => {
                let (w, h) = yuv.dimension_y();
                let mut rgba = vec![0u8; (w * h * 4) as usize];
                yuv.write_rgba8(&mut rgba);
                let pts = if self.next_presentation < self.presentation.len() {
                    self.samples[self.presentation[self.next_presentation]].pts
                } else {
                    // More frames out than samples in (should not
                    // happen); reuse the last presentation time.
                    self.samples
                        .get(*self.presentation.last().unwrap_or(&0))
                        .map(|s| s.pts)
                        .unwrap_or(0.0)
                };
                self.next_presentation += 1;
                self.pending.push_back(VideoFrame {
                    width: w as u32,
                    height: h as u32,
                    rgba,
                    pts,
                });
            }
            Ok(None) | Err(_) => {}
        }
    }

    /// Flush the decoder's reorder buffer at end of stream (best
    /// effort — recovers the last B-frames).
    fn flush_decoder(&mut self) {
        if self.flushed || self.decoder.is_none() {
            return;
        }
        self.flushed = true;
        for _ in 0..16 {
            let Some(decoder) = &mut self.decoder else {
                return;
            };
            match decoder.decode(&[]) {
                Ok(Some(yuv)) => {
                    let (w, h) = yuv.dimension_y();
                    let mut rgba = vec![0u8; (w * h * 4) as usize];
                    yuv.write_rgba8(&mut rgba);
                    let pts = if self.next_presentation < self.presentation.len() {
                        self.samples[self.presentation[self.next_presentation]].pts
                    } else {
                        self.current.as_ref().map(|f| f.pts).unwrap_or(0.0)
                    };
                    self.next_presentation += 1;
                    self.pending.push_back(VideoFrame {
                        width: w as u32,
                        height: h as u32,
                        rgba,
                        pts,
                    });
                }
                _ => break,
            }
        }
    }

    /// Frame for playback time `t` (decodes on demand; holds the last
    /// frame between frames, and the first frame before its pts).
    fn frame_at(&mut self, mut t: f64) -> Option<VideoFrame> {
        if self.samples.is_empty() {
            return None;
        }
        if t < 0.0 {
            t = 0.0;
        }
        if self.duration > 0.0 && t > self.duration {
            t = self.duration;
        }
        // Seeking backwards restarts decode from a keyframe.
        if let Some(cur) = &self.current {
            if t < cur.pts {
                self.reset_decode(t);
            }
        }
        // Feed until a frame at or after `t` exists, or we run out.
        while self.next_decode < self.samples.len() {
            if let Some(back) = self.pending.back() {
                if back.pts >= t {
                    break;
                }
            }
            self.feed_next();
        }
        if self.next_decode >= self.samples.len() {
            self.flush_decoder();
        }
        // Advance to the latest frame with pts <= t.
        while let Some(f) = self.pending.front() {
            if f.pts <= t {
                self.current = Some(self.pending.pop_front().unwrap());
            } else {
                break;
            }
        }
        if self.current.is_none() {
            // Before the first frame's pts: show the first frame.
            self.current = self.pending.front().cloned();
        }
        self.current.clone()
    }

    /// Decode audio packets up to presentation time `t` into
    /// `pending_audio` (interleaved s16 PCM).
    fn advance_audio_until(&mut self, t: f64) {
        let Some(audio) = &mut self.audio else {
            return;
        };
        while self.audio_decoded_until < t {
            if audio.next_packet >= audio.packets.len() {
                break; // End of audio.
            }
            let pkt = &audio.packets[audio.next_packet];
            if pkt.pts > t {
                break; // Next frame starts after `t`.
            }
            let (pts, dur, bytes, timescale) =
                (pkt.pts, pkt.dur, pkt.bytes.clone(), audio.timescale);
            audio.next_packet += 1;
            let ts = (pts * timescale as f64) as u64;
            let dur_ticks = (dur * timescale as f64) as u64;
            let packet = symphonia::core::formats::Packet::new_from_slice(
                0, ts, dur_ticks, &bytes,
            );
            match audio.decoder.decode(&packet) {
                Ok(decoded) => {
                    let spec = *decoded.spec();
                    self.audio_rate = spec.rate;
                    let frames = decoded.frames();
                    let mut buf = symphonia::core::audio::AudioBuffer::<i16>::new(
                        frames as u64,
                        spec,
                    );
                    decoded.convert(&mut buf);
                    let channels = spec.channels.count();
                    let mut interleaved = Vec::with_capacity(frames * channels);
                    for i in 0..frames {
                        for c in 0..channels {
                            interleaved.push(buf.chan(c)[i]);
                        }
                    }
                    self.pending_audio.extend_from_slice(&interleaved);
                    self.audio_decoded_until = pts + frames as f64 / spec.rate as f64;
                }
                Err(_) => {
                    // Skip a bad packet rather than stalling audio.
                    self.audio_decoded_until = pts + 0.02;
                }
            }
        }
    }

    /// Seek the audio decoder to `t`: rewind the packet cursor to the
    /// first frame at or after `t` and reset the decoder (it re-primes
    /// from the ASC, no seek in a container reader needed).
    fn seek_audio(&mut self, t: f64) {
        self.pending_audio.clear();
        self.audio_decoded_until = t.max(0.0);
        if let Some(audio) = &mut self.audio {
            audio.next_packet = audio
                .packets
                .iter()
                .position(|p| p.pts >= t.max(0.0))
                .unwrap_or(audio.packets.len());
            audio.decoder.reset();
        }
    }
}

/// Convert one AVCC sample (length-prefixed NAL units) to Annex B
/// (start-code prefixed). The NAL length size is auto-detected (4,
/// then 2, then 1 bytes) since the `mp4` crate does not expose it.
/// SPS/PPS are prepended before keyframes so the decoder always has
/// its parameter sets after a seek.
fn avcc_to_annexb(data: &[u8], sps: &[u8], pps: &[u8], is_sync: bool) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + 64);
    if is_sync && !sps.is_empty() {
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(sps);
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(pps);
    }
    let prefix_len = out.len();
    for len_size in [4usize, 2, 1] {
        if parse_avcc(data, len_size, &mut out) {
            return out;
        }
        out.truncate(prefix_len);
    }
    // Not length-prefixed at all (already Annex B?): pass through
    // with a start code; decoders tolerate the extra empty NAL.
    out.extend_from_slice(&[0, 0, 0, 1]);
    out.extend_from_slice(data);
    out
}

/// Append `data`'s NAL units (each prefixed by a big-endian length
/// of `len_size` bytes) to `out` as Annex B. Returns false (and
/// truncates what it appended) when the sample does not parse
/// cleanly with this length size.
fn parse_avcc(data: &[u8], len_size: usize, out: &mut Vec<u8>) -> bool {
    let start = out.len();
    let mut off = 0;
    while off + len_size <= data.len() {
        let mut len = 0usize;
        for i in 0..len_size {
            len = (len << 8) | data[off + i] as usize;
        }
        off += len_size;
        if len == 0 || off + len > data.len() {
            out.truncate(start);
            return false;
        }
        out.extend_from_slice(&[0, 0, 0, 1]);
        out.extend_from_slice(&data[off..off + len]);
        off += len;
    }
    if off != data.len() {
        out.truncate(start);
        return false;
    }
    true
}

/// The built-in software media backend: progressive MP4 (H.264 +
/// AAC) decoded in-engine. See the module docs for what it cannot do
/// (VP9/AV1, DASH/MSE/HLS, audio output device).
pub struct SoftwareBackend {
    fetcher: Option<Rc<RefCell<Fetcher>>>,
    base_url: Option<Url>,
    players: RefCell<HashMap<String, Player>>,
    current_src: RefCell<String>,
}

impl SoftwareBackend {
    pub fn new() -> Self {
        SoftwareBackend {
            fetcher: None,
            base_url: None,
            players: RefCell::new(HashMap::new()),
            current_src: RefCell::new(String::new()),
        }
    }

    /// Resolve `src` against the document base URL (absolute URLs
    /// pass through unchanged). Players are keyed by resolved URL —
    /// the same key the renderer uses for frame lookup.
    fn resolve(&self, src: &str) -> String {
        if let Ok(u) = Url::parse(src) {
            return u.to_string();
        }
        if let Some(base) = &self.base_url {
            if let Ok(u) = base.join(src) {
                return u.to_string();
            }
        }
        src.to_string()
    }

    fn current_player_pos(&self) -> Option<f64> {
        let src = self.current_src.borrow().clone();
        self.players.borrow().get(&src).map(|p| p.position())
    }
}

impl MediaBackend for SoftwareBackend {
    fn name(&self) -> &'static str {
        "software (openh264 + symphonia)"
    }

    fn load(&mut self, src: &str) -> Result<Option<f64>, String> {
        let resolved = self.resolve(src);
        if let Some(p) = self.players.borrow().get(&resolved) {
            *self.current_src.borrow_mut() = resolved;
            return Ok(Some(p.duration));
        }
        let fetcher = self
            .fetcher
            .clone()
            .ok_or("software media backend has no fetcher (engine bug)")?;
        let url = Url::parse(&resolved)
            .map_err(|e| format!("bad media URL {resolved}: {e}"))?;
        if url.scheme() != "http" && url.scheme() != "https" {
            return Err(format!(
                "unsupported media URL scheme '{}' (only http(s) progressive MP4)",
                url.scheme()
            ));
        }
        let resp = fetcher
            .borrow_mut()
            .get(&resolved)
            .map_err(|e| format!("media fetch failed: {e}"))?;
        if !resp.is_ok() {
            return Err(format!("media fetch failed: HTTP {}", resp.status));
        }
        if resp.body.len() > MAX_MEDIA_BYTES {
            return Err(format!(
                "media file too large: {} bytes (limit {} MiB)",
                resp.body.len(),
                MAX_MEDIA_BYTES / (1024 * 1024)
            ));
        }
        let player = Player::from_bytes(Arc::new(resp.body))?;
        let duration = player.duration;
        self.players.borrow_mut().insert(resolved.clone(), player);
        *self.current_src.borrow_mut() = resolved;
        Ok(Some(duration))
    }

    fn play(&mut self) -> Result<(), String> {
        let src = self.current_src.borrow().clone();
        let mut players = self.players.borrow_mut();
        let player = players
            .get_mut(&src)
            .ok_or("play() with no media loaded")?;
        player.play();
        Ok(())
    }

    fn pause(&mut self) {
        let src = self.current_src.borrow().clone();
        if let Some(player) = self.players.borrow_mut().get_mut(&src) {
            player.pause();
        }
    }

    fn seek(&mut self, seconds: f64) -> Result<(), String> {
        let src = self.current_src.borrow().clone();
        let mut players = self.players.borrow_mut();
        let player = players
            .get_mut(&src)
            .ok_or("seek() with no media loaded")?;
        player.seek(seconds);
        Ok(())
    }

    fn position(&self) -> f64 {
        self.current_player_pos().unwrap_or(0.0)
    }

    fn current_frame(&self) -> Option<VideoFrame> {
        let src = self.current_src.borrow().clone();
        if src.is_empty() {
            return None;
        }
        self.frame_for_src(&src)
    }

    fn stop(&mut self) {
        let src = self.current_src.borrow().clone();
        self.players.borrow_mut().remove(&src);
        self.current_src.borrow_mut().clear();
    }

    fn set_fetcher(&mut self, fetcher: Rc<RefCell<Fetcher>>) {
        self.fetcher = Some(fetcher);
    }

    fn set_base_url(&mut self, url: Option<Url>) {
        self.base_url = url;
    }

    fn frame_for_src(&self, src: &str) -> Option<VideoFrame> {
        let resolved = self.resolve(src);
        let mut players = self.players.borrow_mut();
        let player = players.get_mut(&resolved)?;
        let pos = player.position();
        let frame = player.frame_at(pos);
        player.advance_audio_until(pos);
        frame
    }

    fn position_for_src(&self, src: &str) -> Option<f64> {
        let resolved = self.resolve(src);
        let mut players = self.players.borrow_mut();
        let player = players.get_mut(&resolved)?;
        let pos = player.position();
        player.advance_audio_until(pos);
        Some(pos)
    }

    fn video_size_for_src(&self, src: &str) -> Option<(u32, u32)> {
        let resolved = self.resolve(src);
        let players = self.players.borrow();
        let player = players.get(&resolved)?;
        if player.width == 0 || player.height == 0 {
            None
        } else {
            Some((player.width, player.height))
        }
    }

    fn can_play_type(&self, mime: &str) -> &'static str {
        let m = mime
            .split(';')
            .next()
            .unwrap_or(mime)
            .trim()
            .to_ascii_lowercase();
        match m.as_str() {
            "video/mp4" | "video/x-m4v" | "video/m4v" | "audio/mp4" | "audio/aac"
            | "audio/x-aac" => "probably",
            _ => "",
        }
    }

    fn audio_samples(&mut self) -> Option<(u32, Vec<i16>)> {
        let src = self.current_src.borrow().clone();
        let mut players = self.players.borrow_mut();
        let player = players.get_mut(&src)?;
        if player.pending_audio.is_empty() || player.audio_rate == 0 {
            return None;
        }
        let samples = std::mem::take(&mut player.pending_audio);
        Some((player.audio_rate, samples))
    }
}
