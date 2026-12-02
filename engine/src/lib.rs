//! Uniq engine — a small, embeddable browser engine core.
//!
//! Mostly Rust, software rendering, no GPU, no WebView. The engine is a
//! *library*: it takes HTML bytes in and hands a bitmap out. An embedder
//! (Android app, CLI, …) fetches pages, supplies a font, and displays the
//! bitmap. See `README.md` for the architecture and what works today.
//!
//! ```rust
//! let mut engine = uniq_engine::Engine::new();
//! engine.load_html(b"<h1>Hello</h1><p>Uniq.</p>", "https://example.com/");
//! let png = engine.render_png().unwrap();
//! ```

pub mod css;
pub mod dom;
pub mod layout;
pub mod render;
#[cfg(feature = "js")]
pub mod js;

use css::StyleSheet;
use dom::Handle;
use layout::{Estimator, LayoutTree};
use url::Url;

pub use css::{compute_style, ComputedStyle, StyleSheet as CssStyleSheet};
pub use dom::{parse_html, Handle as DomHandle};

/// Crate version, e.g. `"0.1.0"`.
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
        match html {
            Some(el) => compute_style(&el, &root_style, &self.sheets),
            None => root_style,
        }
    }
}

/// The engine: one document, its stylesheets, layout, and viewport.
pub struct Engine {
    document: Option<Handle>,
    /// Stylesheets added by the embedder (`add_stylesheet`).
    embedded_sheets: Vec<StyleSheet>,
    layout_tree: Option<LayoutTree>,
    font: Option<fontdue::Font>,
    viewport_width: f32,
    viewport_height: f32,
    scroll_y: f32,
    base_url: Option<Url>,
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
        Engine {
            document: None,
            embedded_sheets: Vec::new(),
            layout_tree: None,
            font: None,
            viewport_width: 800.0,
            viewport_height: 600.0,
            scroll_y: 0.0,
            base_url: None,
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

    /// Load an HTML document. Runs `<script>` blocks (no `src`) when the
    /// `js` feature is on, then lays out.
    pub fn load_html(&mut self, html: &[u8], base_url: &str) {
        let doc = dom::parse_html(html);
        self.base_url = Url::parse(base_url).ok();
        self.document = Some(doc.clone());
        self.scroll_y = 0.0;
        #[cfg(feature = "js")]
        {
            self.js = js::JsRuntime::new(doc.clone()).ok();
            if let Some(js) = &mut self.js {
                for script in extract_inline_scripts(&doc) {
                    let _ = js.eval(&script);
                }
            }
        }
        self.relayout();
    }

    /// Add an author stylesheet (e.g. fetched from a `<link>` URL by the
    /// embedder) and re-lay out.
    pub fn add_stylesheet(&mut self, css: &str) {
        self.embedded_sheets.push(StyleSheet::parse(css));
        self.relayout();
    }

    /// URLs of `<link rel="stylesheet">` in the document, resolved against
    /// the base URL. The embedder fetches them and calls `add_stylesheet`.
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

    /// URLs of `<script src="...">` in the document, resolved against the
    /// base URL. External scripts are NOT executed by the engine — the
    /// embedder may fetch them and run them via `evaluate_js`.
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
        // embedder-supplied sheets.
        let mut sheets: Vec<StyleSheet> = extract_styles(doc);
        sheets.extend(self.embedded_sheets.iter().cloned());
        let tree = match &self.font {
            Some(font) => layout::layout_document(doc, &sheets, self.viewport_width, font),
            None => {
                let estimator = Estimator;
                layout::layout_document(doc, &sheets, self.viewport_width, &estimator)
            }
        };
        self.scroll_y = self
            .scroll_y
            .clamp(0.0, (tree.content_height - self.viewport_height).max(0.0));
        self.layout_tree = Some(tree);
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
    }

    pub fn scroll_y(&self) -> f32 {
        self.scroll_y
    }

    /// Render the current viewport to premultiplied RGBA bytes
    /// (`width × height × 4`). Premultiplied is what Android `Bitmap`
    /// expects; PNG output (via `render_png`) is un-premultiplied.
    pub fn render_rgba(&self) -> Vec<u8> {
        let w = self.viewport_width as u32;
        let h = self.viewport_height as u32;
        match &self.layout_tree {
            Some(tree) => {
                let pixmap = render::render_to_pixmap(
                    &tree.root,
                    w,
                    h,
                    self.scroll_y,
                    self.font.as_ref(),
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
        let pixmap = render::render_to_pixmap(
            &tree.root,
            w,
            h,
            self.scroll_y,
            self.font.as_ref(),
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
fn extract_styles(doc: &Handle) -> Vec<StyleSheet> {
    dom::all_elements(doc)
        .into_iter()
        .filter(|el| dom::tag_name(el).as_deref() == Some("style"))
        .map(|el| StyleSheet::parse(&dom::text_content(&el)))
        .collect()
}

/// Collect the text of every `<script>` block without a `src`.
#[cfg(feature = "js")]
fn extract_inline_scripts(doc: &Handle) -> Vec<String> {
    dom::all_elements(doc)
        .into_iter()
        .filter(|el| {
            dom::tag_name(el).as_deref() == Some("script") && dom::attr(el, "src").is_none()
        })
        .map(|el| dom::text_content(&el))
        .collect()
}
