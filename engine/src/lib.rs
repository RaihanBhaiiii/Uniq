//! Uniq engine — a small, embeddable browser engine core.
//!
//! Mostly Rust, software rendering, no GPU, no WebView. The engine is a
//! *library*: it takes HTML bytes (or a URL) in and hands a bitmap out. An
//! embedder (Android app, CLI, …) supplies a font and displays the bitmap.
//! See `README.md` for the architecture and what works today.
//!
//! ```rust
//! let mut engine = uniq_engine::Engine::new();
//! engine.load_html(b"<h1>Hello</h1><p>Uniq.</p>", "https://example.com/");
//! let png = engine.render_png().unwrap();
//! ```

pub mod css;
pub mod dom;
pub mod images;
pub mod layout;
pub mod media;
pub mod net;
pub mod render;
pub mod storage;
pub mod video;
#[cfg(feature = "js")]
pub mod js;

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::Duration;

use css::{StyleCtx, StyleSheet};
use dom::Handle;
use images::ImageCache;
use layout::{Estimator, LayoutTree};
use media::MediaRegistry;
use net::Fetcher;
use storage::Storage;
use url::Url;

pub use css::{compute_style, ComputedStyle, StyleSheet as CssStyleSheet};
pub use dom::{parse_html, Handle as DomHandle};

/// Crate version, e.g. `"0.2.0"`.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");

/// Crate version.
pub fn version() -> &'static str {
    VERSION
}

/// A parsed document: its DOM root plus the stylesheets found in `<style>`
/// elements, so callers can compute styles without re-walking the tree.
pub struct Document {
    pub root: Handle,
    pub sheets: Vec<StyleSheet>,
}

impl Document {
    /// Parse HTML bytes into a document, collecting `<style>` contents.
    pub fn parse(html: &[u8]) -> Self {
        let root = parse_html(html);
        let mut sheets = Vec::new();
        for el in dom::all_elements(&root) {
            if dom::tag_name(&el).as_deref() == Some("style") {
                sheets.push(StyleSheet::parse(&dom::text_content(&el)));
            }
        }
        Document { root, sheets }
    }

    /// Number of elements in the document.
    pub fn element_count(&self) -> usize {
        dom::all_elements(&self.root).len()
    }

    /// Computed style of the document element (`<html>`).
    pub fn root_style(&self) -> ComputedStyle {
        let root_style = ComputedStyle::root();
        let html = dom::all_elements(&self.root)
            .into_iter()
            .find(|el| dom::tag_name(el).as_deref() == Some("html"));
        let ctx = StyleCtx {
            sheets: &self.sheets,
            viewport_width: 800.0,
            viewport_height: 600.0,
        };
        match html {
            Some(el) => compute_style(&el, &root_style, &ctx),
            None => root_style,
        }
    }
}

/// The engine: one document, its stylesheets, layout, and viewport.
///
/// The engine owns the network client, cookie jar, storage and media
/// registry, and shares them with the JS runtime, so cookies set by a page
/// are sent on the next fetch and `localStorage` survives navigation.
pub struct Engine {
    document: Option<Handle>,
    /// Stylesheets added by the embedder (`add_stylesheet`) or fetched by
    /// `load_url` from `<link rel="stylesheet">`.
    embedded_sheets: Vec<StyleSheet>,
    layout_tree: Option<LayoutTree>,
    font: Option<fontdue::Font>,
    viewport_width: f32,
    viewport_height: f32,
    scroll_y: f32,
    base_url: Option<Url>,
    fetcher: Rc<RefCell<Fetcher>>,
    storage: Rc<RefCell<Storage>>,
    media: Rc<MediaRegistry>,
    images: ImageCache,
    /// Non-fatal load problems (stylesheet / image / script fetch
    /// failures, recorded as `url: error`).
    load_errors: Vec<String>,
    /// JavaScript errors from scripts run during load.
    js_errors: Vec<String>,
    #[cfg(feature = "js")]
    js: Option<js::JsRuntime>,
}

impl Default for Engine {
    fn default() -> Self {
        Self::new()
    }
}

impl Engine {
    /// A new engine with an 800×600 viewport and no font (text is laid out
    /// with estimated widths and not drawn until a font is set).
    pub fn new() -> Self {
        let fetcher = Rc::new(RefCell::new(Fetcher::new()));
        let storage = Rc::new(RefCell::new(Storage::new()));
        let media = Rc::new(MediaRegistry::new());
        // The built-in software video decoder fetches media bytes
        // through the engine's HTTP client.
        media.set_fetcher(fetcher.clone());
        Engine {
            document: None,
            embedded_sheets: Vec::new(),
            layout_tree: None,
            font: None,
            viewport_width: 800.0,
            viewport_height: 600.0,
            scroll_y: 0.0,
            base_url: None,
            fetcher,
            storage,
            media,
            images: ImageCache::new(),
            load_errors: Vec::new(),
            js_errors: Vec::new(),
            #[cfg(feature = "js")]
            js: None,
        }
    }

    /// Load a font (TTF/OTF bytes) for text measurement and rendering.
    /// On Android this is typically `/system/fonts/Roboto-Regular.ttf`.
    pub fn set_font(&mut self, data: &[u8]) -> Result<(), String> {
        let font = fontdue::Font::from_bytes(data, fontdue::FontSettings::default())
            .map_err(|e| e.to_string())?;
        self.font = Some(font);
        self.relayout();
        Ok(())
    }

    /// Set the viewport size (CSS pixels) and re-lay out.
    pub fn set_viewport(&mut self, width: f32, height: f32) {
        self.viewport_width = width.max(1.0);
        self.viewport_height = height.max(1.0);
        self.relayout();
    }

    /// The current document URL (after redirects), or empty.
    pub fn current_url(&self) -> String {
        self.base_url
            .as_ref()
            .map(|u| u.to_string())
            .unwrap_or_default()
    }

    /// Non-fatal problems from the last load (stylesheet / image / script
    /// fetch failures). The page still loads; these explain what is missing.
    pub fn load_errors(&self) -> &[String] {
        &self.load_errors
    }

    /// JavaScript errors from scripts run during the last load.
    pub fn js_errors(&self) -> &[String] {
        &self.js_errors
    }

    /// Number of decoded images cached for the current document.
    pub fn images_decoded(&self) -> usize {
        self.images.count()
    }

    /// Name of the media backend in use (`"none"` unless an embedder
    /// installed a real decoder).
    pub fn media_backend_name(&self) -> &'static str {
        self.media.backend_name()
    }

    /// Snapshot of every `<video>` / `<audio>` element's playback
    /// state (src, current time, duration, paused).
    pub fn media_info(&self) -> Vec<media::MediaState> {
        self.media.media_elements()
    }

    /// Load an HTML document. Runs `<script>` blocks (no `src`) when the
    /// `js` feature is on, fires `DOMContentLoaded` then `load`, then
    /// lays out.
    pub fn load_html(&mut self, html: &[u8], base_url: &str) {
        let doc = dom::parse_html(html);
        self.base_url = Url::parse(base_url).ok();
        self.media.set_base_url(self.base_url.clone());
        self.document = Some(doc.clone());
        self.scroll_y = 0.0;
        self.load_errors.clear();
        self.js_errors.clear();
        self.init_js(&doc);
        // Lay out first so scripts see real `offsetWidth`/`offsetHeight`.
        self.relayout();
        #[cfg(feature = "js")]
        {
            for script in extract_inline_scripts(&doc) {
                if let Some(js) = &mut self.js {
                    if let Err(e) = js.eval(&script) {
                        self.js_errors.push(e.to_string());
                    }
                }
            }
            if let Some(js) = &mut self.js {
                js.set_ready_state("complete");
                let _ = js.dispatch_window_event("DOMContentLoaded");
                let _ = js.dispatch_window_event("load");
                let _ = js.pump_timers(Duration::from_millis(0));
            }
        }
        self.relayout();
    }

    /// Fetch a page over HTTP(S) and load it: linked stylesheets are
    /// fetched, images are fetched and decoded, scripts (inline and
    /// external, in document order) are executed, then
    /// `DOMContentLoaded` and `load` fire. Returns an error only when the
    /// page itself could not be fetched; missing subresources are recorded
    /// in `load_errors()` instead.
    pub fn load_url(&mut self, url: &str) -> Result<(), String> {
        let resp = self.fetcher.borrow_mut().get(url)?;
        if !resp.is_ok() {
            return Err(format!("{}: HTTP {}", url, resp.status));
        }
        let final_url = resp.url.clone();
        let doc = dom::parse_html(&resp.body);
        self.base_url = Url::parse(&final_url).ok();
        self.media.set_base_url(self.base_url.clone());
        self.document = Some(doc.clone());
        self.scroll_y = 0.0;
        self.embedded_sheets.clear();
        self.load_errors.clear();
        self.js_errors.clear();
        self.init_js(&doc);

        // Stylesheets first — layout depends on them. Fetched in
        // parallel, applied in document order.
        let sheet_urls = self.link_stylesheets();
        let sheet_results = self.fetcher.borrow_mut().get_many(&sheet_urls);
        for (sheet_url, result) in sheet_urls.iter().zip(sheet_results) {
            match result {
                Ok(r) if r.is_ok() => {
                    self.embedded_sheets.push(StyleSheet::parse(&r.text()));
                }
                Ok(r) => self
                    .load_errors
                    .push(format!("{sheet_url}: HTTP {}", r.status)),
                Err(e) => self.load_errors.push(format!("{sheet_url}: {e}")),
            }
        }
        // Images: fetch + decode now so layout/paint can use them.
        // `data:` URIs are decoded inline, never fetched. The rest are
        // fetched in parallel, decoded in document order.
        let mut http_imgs: Vec<String> = Vec::new();
        for img_url in self.image_sources() {
            if let Some(data) = img_url.strip_prefix("data:image/") {
                if let Some((meta, payload)) = data.split_once(',') {
                    if meta.ends_with(";base64") {
                        use base64::Engine as _;
                        match base64::engine::general_purpose::STANDARD.decode(payload) {
                            Ok(bytes) => {
                                if let Err(e) = self.images.insert(&img_url, &bytes) {
                                    self.load_errors.push(format!("{img_url}: {e}"));
                                }
                            }
                            Err(e) => self
                                .load_errors
                                .push(format!("{img_url}: bad data URI: {e}")),
                        }
                    }
                }
                continue;
            }
            http_imgs.push(img_url);
        }
        let img_results = self.fetcher.borrow_mut().get_many(&http_imgs);
        for (img_url, result) in http_imgs.iter().zip(img_results) {
            match result {
                Ok(r) if r.is_ok() => {
                    if let Err(e) = self.images.insert(&img_url, &r.body) {
                        self.load_errors.push(format!("{img_url}: {e}"));
                    }
                }
                Ok(r) => self
                    .load_errors
                    .push(format!("{img_url}: HTTP {}", r.status)),
                Err(e) => self.load_errors.push(format!("{img_url}: {e}")),
            }
        }
        self.relayout();

        // Scripts in document order (inline + external). External
        // scripts are pre-fetched in parallel; execution stays in
        // document order.
        #[cfg(feature = "js")]
        {
            let scripts = extract_scripts(&doc);
            let ext_urls: Vec<String> = scripts
                .iter()
                .filter_map(|s| match s {
                    ScriptSource::External(src) => Some(self.resolve_url(src)),
                    ScriptSource::Inline(_) => None,
                })
                .collect();
            let ext_results = self.fetcher.borrow_mut().get_many(&ext_urls);
            let mut fetched: HashMap<String, Result<net::FetchResponse, String>> =
                HashMap::new();
            for (url, result) in ext_urls.into_iter().zip(ext_results) {
                fetched.insert(url, result);
            }
            for script in scripts {
                let code = match script {
                    ScriptSource::Inline(code) => Some(code),
                    ScriptSource::External(src) => {
                        let resolved = self.resolve_url(&src);
                        match fetched.remove(&resolved) {
                            Some(Ok(r)) if r.is_ok() => Some(r.text()),
                            Some(Ok(r)) => {
                                self.load_errors
                                    .push(format!("{resolved}: HTTP {}", r.status));
                                None
                            }
                            Some(Err(e)) => {
                                self.load_errors.push(format!("{resolved}: {e}"));
                                None
                            }
                            None => None,
                        }
                    }
                };
                if let Some(code) = code {
                    if let Some(js) = &mut self.js {
                        if let Err(e) = js.eval(&code) {
                            self.js_errors.push(e.to_string());
                        }
                    }
                }
            }
            if let Some(js) = &mut self.js {
                js.set_ready_state("complete");
                let _ = js.dispatch_window_event("DOMContentLoaded");
                let _ = js.dispatch_window_event("load");
                // Let `setTimeout(fn, 0)` / promise callbacks run.
                let _ = js.pump_timers(Duration::from_millis(50));
            }
        }
        self.relayout();
        Ok(())
    }

    /// Create the JS runtime for a freshly parsed document, sharing the
    /// engine's fetcher / storage / media state.
    #[cfg(feature = "js")]
    fn init_js(&mut self, doc: &Handle) {
        let base = self
            .base_url
            .as_ref()
            .map(|u| u.to_string())
            .unwrap_or_default();
        self.js = js::JsRuntime::new(
            doc.clone(),
            self.fetcher.clone(),
            self.storage.clone(),
            self.media.clone(),
            &base,
            (self.viewport_width, self.viewport_height),
        )
        .ok();
    }

    #[cfg(not(feature = "js"))]
    fn init_js(&mut self, _doc: &Handle) {}

    /// Add an author stylesheet (e.g. fetched from a `<link>` URL by the
    /// embedder) and re-lay out.
    pub fn add_stylesheet(&mut self, css: &str) {
        self.embedded_sheets.push(StyleSheet::parse(css));
        self.relayout();
    }

    /// URLs of `<link rel="stylesheet">` in the document, resolved against
    /// the base URL. The embedder fetches them and calls `add_stylesheet`
    /// (or use `load_url`, which fetches them itself).
    pub fn link_stylesheets(&self) -> Vec<String> {
        let Some(doc) = &self.document else {
            return Vec::new();
        };
        dom::all_elements(doc)
            .into_iter()
            .filter(|el| {
                dom::tag_name(el).as_deref() == Some("link")
                    && dom::attr(el, "rel")
                        .map(|r| r.eq_ignore_ascii_case("stylesheet"))
                        .unwrap_or(false)
            })
            .filter_map(|el| dom::attr(&el, "href"))
            .map(|href| self.resolve_url(&href))
            .collect()
    }

    /// URLs of `<img src="...">` in the document, resolved against the
    /// base URL.
    pub fn image_sources(&self) -> Vec<String> {
        let Some(doc) = &self.document else {
            return Vec::new();
        };
        dom::all_elements(doc)
            .into_iter()
            .filter(|el| dom::tag_name(el).as_deref() == Some("img"))
            .filter_map(|el| dom::attr(&el, "src"))
            .map(|src| self.resolve_url(&src))
            .collect()
    }

    /// URLs of `<script src="...">` in the document, resolved against the
    /// base URL.
    pub fn script_sources(&self) -> Vec<String> {
        let Some(doc) = &self.document else {
            return Vec::new();
        };
        dom::all_elements(doc)
            .into_iter()
            .filter(|el| dom::tag_name(el).as_deref() == Some("script"))
            .filter_map(|el| dom::attr(&el, "src"))
            .map(|src| self.resolve_url(&src))
            .collect()
    }

    /// The document title (`<title>` text), or empty.
    pub fn title(&self) -> String {
        let Some(doc) = &self.document else {
            return String::new();
        };
        dom::all_elements(doc)
            .into_iter()
            .find(|el| dom::tag_name(el).as_deref() == Some("title"))
            .map(|el| dom::text_content(&el))
            .unwrap_or_default()
    }

    /// Number of DOM nodes (for stats / debugging).
    pub fn node_count(&self) -> usize {
        fn count(node: &Handle) -> usize {
            1 + dom::children(node).iter().map(count).sum::<usize>()
        }
        self.document.as_ref().map(count).unwrap_or(0)
    }

    /// Re-run layout (e.g. after the DOM changed via JS).
    pub fn relayout(&mut self) {
        let Some(doc) = &self.document else {
            self.layout_tree = None;
            return;
        };
        // `<style>` blocks come from the document itself, in order, then
        // embedder-supplied / fetched sheets.
        let mut sheets: Vec<StyleSheet> = extract_styles(doc);
        sheets.extend(self.embedded_sheets.iter().cloned());
        let tree = match &self.font {
            Some(font) => layout::layout_document(
                doc,
                &sheets,
                self.viewport_width,
                self.viewport_height,
                font,
                &self.images,
                self.base_url.clone(),
            ),
            None => {
                let estimator = Estimator;
                layout::layout_document(
                    doc,
                    &sheets,
                    self.viewport_width,
                    self.viewport_height,
                    &estimator,
                    &self.images,
                    self.base_url.clone(),
                )
            }
        };
        self.scroll_y = self
            .scroll_y
            .clamp(0.0, (tree.content_height - self.viewport_height).max(0.0));
        self.layout_tree = Some(tree);
        #[cfg(feature = "js")]
        self.check_intersections_now();
    }

    /// Run pending IntersectionObserver checks with real laid-out
    /// rects (viewport-relative). Called after relayout and after
    /// scrolling; the JS layer's best-effort check (no positions,
    /// during eval/pump) runs first and is corrected here.
    #[cfg(feature = "js")]
    fn check_intersections_now(&mut self) {
        let (Some(js), Some(tree)) = (&mut self.js, &self.layout_tree) else {
            return;
        };
        let root = tree.root.clone();
        let scroll_y = self.scroll_y;
        let viewport = (self.viewport_width, self.viewport_height);
        let mut rect_of = |handle: &Handle| -> Option<(f32, f32, f32, f32)> {
            find_box(&root, handle).map(|b| {
                let b = b.borrow();
                let (w, h) = b.border_box_size();
                let y = if b.fixed { b.y } else { b.y - scroll_y };
                (b.x, y, w, h)
            })
        };
        js.check_intersections(&mut rect_of, viewport);
    }

    /// Total content height in CSS pixels.
    pub fn content_height(&self) -> f32 {
        self.layout_tree
            .as_ref()
            .map(|t| t.content_height)
            .unwrap_or(0.0)
    }

    /// Scroll the viewport to `y` (document space), clamped to the content.
    pub fn scroll_to(&mut self, y: f32) {
        let max = (self.content_height() - self.viewport_height).max(0.0);
        self.scroll_y = y.clamp(0.0, max);
        #[cfg(feature = "js")]
        self.check_intersections_now();
    }

    pub fn scroll_y(&self) -> f32 {
        self.scroll_y
    }

    /// Render the current viewport to premultiplied RGBA bytes
    /// (`width × height × 4`). Premultiplied is what Android `Bitmap`
    /// expects; PNG output (via `render_png`) is un-premultiplied.
    /// Video elements paint their current decoded frame when the media
    /// backend has one.
    pub fn render_rgba(&self) -> Vec<u8> {
        let w = self.viewport_width as u32;
        let h = self.viewport_height as u32;
        match &self.layout_tree {
            Some(tree) => {
                let media = self.media.clone();
                let lookup = move |src: &str| media.frame_for_src(src);
                let pixmap = render::render_to_pixmap(
                    &tree.root,
                    w,
                    h,
                    self.scroll_y,
                    self.font.as_ref(),
                    Some(&lookup),
                );
                pixmap.data().to_vec()
            }
            None => vec![0u8; (w * h * 4) as usize],
        }
    }

    /// Render the current viewport to PNG bytes, or `None` if nothing is
    /// loaded.
    pub fn render_png(&self) -> Option<Vec<u8>> {
        let w = self.viewport_width as u32;
        let h = self.viewport_height as u32;
        let tree = self.layout_tree.as_ref()?;
        let media = self.media.clone();
        let lookup = move |src: &str| media.frame_for_src(src);
        let pixmap = render::render_to_pixmap(
            &tree.root,
            w,
            h,
            self.scroll_y,
            self.font.as_ref(),
            Some(&lookup),
        );
        pixmap.encode_png().ok()
    }

    /// Hit-test a point in *viewport* coordinates. Returns the resolved
    /// link URL at that point, if any.
    pub fn click(&self, x: f32, y: f32) -> Option<String> {
        let tree = self.layout_tree.as_ref()?;
        let href = layout::hit_test(&tree.root, x, y + self.scroll_y)?;
        Some(self.resolve_url(&href))
    }

    /// Dispatch a `click` at a point in *viewport* coordinates: runs any
    /// JS `click` handlers on the element (and its ancestors), then
    /// re-lays out. Returns the resolved link URL when the clicked
    /// element is inside an `<a href>`, so the embedder can navigate.
    pub fn dispatch_click(&mut self, x: f32, y: f32) -> Option<String> {
        let node = {
            let tree = self.layout_tree.as_ref()?;
            layout::hit_test_node(&tree.root, x, y + self.scroll_y)?
        };
        #[cfg(feature = "js")]
        {
            if let Some(js) = &mut self.js {
                let _ = js.dispatch_event(node.clone(), "click");
            }
        }
        self.relayout();
        // Walk up to the nearest <a href>.
        let mut cur = Some(node);
        while let Some(n) = cur {
            if dom::tag_name(&n).as_deref() == Some("a") {
                if let Some(href) = dom::attr(&n, "href") {
                    return Some(self.resolve_url(&href));
                }
            }
            cur = dom::parent(&n);
        }
        None
    }

    /// Run due JS timers (and XHR completions) for up to `ms`
    /// milliseconds, then re-lay out (timers may have changed the DOM).
    pub fn pump_timers(&mut self, ms: u64) {
        #[cfg(feature = "js")]
        {
            if let Some(js) = &mut self.js {
                let _ = js.pump_timers(Duration::from_millis(ms));
            }
        }
        self.relayout();
    }

    /// Navigation requested by JS (`location.href = ...`), if any. The
    /// embedder should call `load_url` with it.
    pub fn pending_navigation(&self) -> Option<String> {
        #[cfg(feature = "js")]
        {
            self.js.as_ref().and_then(|js| js.pending_navigation())
        }
        #[cfg(not(feature = "js"))]
        {
            None
        }
    }

    /// Evaluate JavaScript in the document's context. Returns the result
    /// as a string. The DOM may have changed, so this re-lays out.
    /// Returns an error when the `js` feature is off or no document is
    /// loaded.
    pub fn evaluate_js(&mut self, code: &str) -> Result<String, String> {
        #[cfg(feature = "js")]
        {
            let Some(js) = &mut self.js else {
                return Err("no document loaded".to_string());
            };
            let result = js.eval_to_string(code).map_err(|e| e.to_string())?;
            self.relayout();
            Ok(result)
        }
        #[cfg(not(feature = "js"))]
        {
            let _ = code;
            Err("JS support is not compiled in (feature `js` is off)".to_string())
        }
    }

    fn resolve_url(&self, href: &str) -> String {
        match &self.base_url {
            Some(base) => base
                .join(href)
                .map(|u| u.to_string())
                .unwrap_or_else(|_| href.to_string()),
            None => href.to_string(),
        }
    }
}

/// Collect the text of every inline `<style>` block, in document order.
/// Find the laid-out box for a DOM node (first match, depth-first).
/// Used by the IntersectionObserver embedder hook in `relayout`.
fn find_box(root: &layout::BoxRef, node: &Handle) -> Option<layout::BoxRef> {
    let b = root.borrow();
    if let Some(n) = &b.node {
        if Rc::ptr_eq(n, node) {
            return Some(root.clone());
        }
    }
    for child in &b.children {
        if let Some(found) = find_box(child, node) {
            return Some(found);
        }
    }
    None
}

fn extract_styles(doc: &Handle) -> Vec<StyleSheet> {
    dom::all_elements(doc)
        .into_iter()
        .filter(|el| dom::tag_name(el).as_deref() == Some("style"))
        .map(|el| StyleSheet::parse(&dom::text_content(&el)))
        .collect()
}

/// A `<script>` in document order: inline code, or an external `src`.
enum ScriptSource {
    Inline(String),
    External(String),
}

/// Collect every `<script>` in document order, inline or external.
fn extract_scripts(doc: &Handle) -> Vec<ScriptSource> {
    dom::all_elements(doc)
        .into_iter()
        .filter(|el| dom::tag_name(el).as_deref() == Some("script"))
        .map(|el| match dom::attr(&el, "src") {
            Some(src) => ScriptSource::External(src),
            None => ScriptSource::Inline(dom::text_content(&el)),
        })
        .collect()
}

/// Collect the text of every `<script>` block without a `src`.
#[cfg(feature = "js")]
fn extract_inline_scripts(doc: &Handle) -> Vec<String> {
    extract_scripts(doc)
        .into_iter()
        .filter_map(|s| match s {
            ScriptSource::Inline(code) => Some(code),
            ScriptSource::External(_) => None,
        })
        .collect()
}
