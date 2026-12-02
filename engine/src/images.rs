//! Image decoding + caching for the Uniq engine.
//!
//! `<img>` elements used to be grey placeholder boxes. Now the engine
//! decodes PNG / JPEG / GIF / WebP (via the `image` crate, reused — we
//! don't write decoders) into premultiplied-RGBA `tiny-skia` pixmaps,
//! caches them by URL, and paints the real pixels (scaled to the laid
//! out size).
//!
//! The embedder (or `Engine::load_url`) fetches image bytes; the cache
//! is keyed by the resolved URL so the same image is decoded once.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;

use tiny_skia::{IntSize, Pixmap};

/// A decoded image: its intrinsic size and premultiplied RGBA pixels
/// as a tiny-skia pixmap (ready to `draw_pixmap`).
pub struct DecodedImage {
    pub width: u32,
    pub height: u32,
    pub pixmap: Pixmap,
}

impl std::fmt::Debug for DecodedImage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("DecodedImage")
            .field("width", &self.width)
            .field("height", &self.height)
            .finish_non_exhaustive()
    }
}

impl DecodedImage {
    /// Decode image bytes (PNG/JPEG/GIF/WebP) into a pixmap.
    pub fn decode(bytes: &[u8]) -> Result<Rc<DecodedImage>, String> {
        let img = image::load_from_memory(bytes)
            .map_err(|e| format!("image decode failed: {e}"))?;
        let rgba = img.to_rgba8();
        let (width, height) = (rgba.width(), rgba.height());
        // Premultiply for tiny-skia.
        let mut premul = Vec::with_capacity((width * height * 4) as usize);
        for px in rgba.pixels() {
            let a = px[3] as u32;
            premul.push((px[0] as u32 * a / 255) as u8);
            premul.push((px[1] as u32 * a / 255) as u8);
            premul.push((px[2] as u32 * a / 255) as u8);
            premul.push(px[3]);
        }
        let pixmap = Pixmap::from_vec(premul, IntSize::from_wh(width, height).ok_or("bad image size")?)
            .ok_or("pixmap alloc failed")?;
        Ok(Rc::new(DecodedImage {
            width,
            height,
            pixmap,
        }))
    }

    /// Intrinsic aspect ratio (width / height), for layout.
    pub fn aspect_ratio(&self) -> f32 {
        if self.height == 0 {
            1.0
        } else {
            self.width as f32 / self.height as f32
        }
    }
}

/// Cache of decoded images, keyed by resolved URL.
#[derive(Default)]
pub struct ImageCache {
    map: RefCell<HashMap<String, Rc<DecodedImage>>>,
}

impl ImageCache {
    pub fn new() -> Self {
        ImageCache::default()
    }

    pub fn get(&self, url: &str) -> Option<Rc<DecodedImage>> {
        self.map.borrow().get(url).cloned()
    }

    /// Decode and cache image bytes under `url`. Returns the decoded
    /// image, or the error (the cache keeps nothing on failure).
    pub fn insert(&self, url: &str, bytes: &[u8]) -> Result<Rc<DecodedImage>, String> {
        if let Some(img) = self.get(url) {
            return Ok(img);
        }
        let decoded = DecodedImage::decode(bytes)?;
        self.map
            .borrow_mut()
            .insert(url.to_string(), decoded.clone());
        Ok(decoded)
    }

    /// Cache an already-decoded image.
    pub fn insert_decoded(&self, url: &str, image: Rc<DecodedImage>) {
        self.map.borrow_mut().insert(url.to_string(), image);
    }

    pub fn count(&self) -> usize {
        self.map.borrow().len()
    }
}
