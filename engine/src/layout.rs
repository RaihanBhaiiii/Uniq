//! Layout: a small block-layout pass over the DOM.
//!
//! This is the part of the engine we write ourselves (the "thin glue"
//! from the brief). It is deliberately simple and honest about it:
//!
//! * Block boxes stack vertically; inline text wraps inside them.
//! * Inline elements (`<a>`, `<b>`, `<span>`, …) contribute styled text
//!   runs to their parent block's line boxes.
//! * Images are inline replaced boxes with intrinsic / attribute / CSS size.
//! * `width`/`height`/`margin`/`padding`/`border` are honoured; percentages
//!   resolve against the containing block width.
//!
//! It does NOT do: flexbox, grid, floats, margin collapsing, `position`,
//! `z-index`, or table layout. Those are phase 2 (see README).

use std::cell::RefCell;
use std::rc::Rc;

use crate::css::{ComputedStyle, Display, Rgba, StyleSheet, compute_style};
use crate::dom::{self, Handle};

/// Something that can measure text. Implemented for `fontdue::Font` below
/// so the layout pass stays decoupled from the font backend.
pub trait TextMeasurer {
    fn char_width(&self, ch: char, px: f32) -> f32;
    fn line_height(&self, px: f32) -> f32;
}

impl TextMeasurer for fontdue::Font {
    fn char_width(&self, ch: char, px: f32) -> f32 {
        self.metrics(ch, px).advance_width
    }

    fn line_height(&self, px: f32) -> f32 {
        self.horizontal_line_metrics(px)
            .map(|m| m.new_line_size)
            .unwrap_or(px * 1.2)
    }
}

/// Fallback measurer used when no font file is available: assumes every
/// glyph is 0.6em wide. Layout stays roughly correct; rendering skips
/// text (there is no font to rasterize with).
pub struct Estimator;

impl TextMeasurer for Estimator {
    fn char_width(&self, _ch: char, px: f32) -> f32 {
        px * 0.6
    }

    fn line_height(&self, px: f32) -> f32 {
        px * 1.2
    }
}

/// One piece of inline content inside a block box.
#[derive(Clone, Debug)]
pub enum InlineContent {
    /// A run of text with one style.
    Text {
        text: String,
        x: f32,
        y: f32,
        width: f32,
        color: Rgba,
        font_size: f32,
        font_weight: u16,
        link: Option<String>,
    },
    /// An `<img>` (placeholder — no image decoding yet).
    Image {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        alt: String,
        link: Option<String>,
    },
    /// A form control (`<input>` / `<button>`) drawn as a bordered box.
    Control {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        label: String,
        link: Option<String>,
    },
}

/// A laid-out box. `x`/`y` are the border-box origin in document space
/// (before scrolling); `content_width`/`content_height` are the content box.
#[derive(Debug)]
pub struct LayoutBox {
    pub node: Option<Handle>,
    pub style: ComputedStyle,
    pub x: f32,
    pub y: f32,
    pub content_width: f32,
    pub content_height: f32,
    pub children: Vec<Rc<RefCell<LayoutBox>>>,
    pub inline_items: Vec<InlineContent>,
    /// `href` of the nearest enclosing `<a>`, if any.
    pub link: Option<String>,
}

pub type BoxRef = Rc<RefCell<LayoutBox>>;

impl LayoutBox {
    pub fn border_width(&self) -> f32 {
        self.x + self.style.margin[3]
    }

    /// Total height including margins, borders and padding.
    pub fn total_height(&self) -> f32 {
        self.style.margin[0]
            + self.style.border_width[0]
            + self.style.padding[0]
            + self.content_height
            + self.style.padding[2]
            + self.style.border_width[2]
            + self.style.margin[2]
    }

    /// Total width including margins, borders and padding.
    pub fn total_width(&self) -> f32 {
        self.style.margin[3]
            + self.style.border_width[3]
            + self.style.padding[3]
            + self.content_width
            + self.style.padding[1]
            + self.style.border_width[1]
            + self.style.margin[1]
    }
}

/// The result of laying out a whole document.
pub struct LayoutTree {
    pub root: BoxRef,
    pub content_height: f32,
}

/// Lay out the document rooted at `dom_root` into a viewport of the given
/// width. `sheets` are the author stylesheets in document order.
pub fn layout_document(
    dom_root: &Handle,
    sheets: &[StyleSheet],
    viewport_width: f32,
    measurer: &dyn TextMeasurer,
) -> LayoutTree {
    let root_style = ComputedStyle::root();
    let root = layout_block(
        dom_root,
        &root_style,
        sheets,
        0.0,
        0.0,
        viewport_width,
        measurer,
        None,
    );
    let content_height = root.borrow().total_height();
    LayoutTree { root, content_height }
}

/// Lay out one block-level element. `x`/`y` are the margin-box origin
/// (the caller positions the box); `containing_width` is the width the
/// box's content may use before its own margins/borders/padding.
#[allow(clippy::too_many_arguments)]
fn layout_block(
    node: &Handle,
    parent_style: &ComputedStyle,
    sheets: &[StyleSheet],
    x: f32,
    y: f32,
    containing_width: f32,
    measurer: &dyn TextMeasurer,
    parent_link: Option<String>,
) -> BoxRef {
    let style = compute_style(node, parent_style, sheets);
    let tag = dom::tag_name(node).unwrap_or_default();

    let link = if tag == "a" {
        dom::attr(node, "href").or(parent_link)
    } else {
        parent_link
    };

    let margin = style.margin;
    let border = style.border_width;
    let padding = style.padding;

    let content_width = match style.width.resolve(containing_width) {
        Some(w) => w,
        None => (containing_width - margin[3] - margin[1] - border[3] - border[1] - padding[3]
            - padding[1])
            .max(0.0),
    };

    let content_x = x + margin[3] + border[3] + padding[3];
    let content_y = y + margin[0] + border[0] + padding[0];

    let bx = BoxRef::new(RefCell::new(LayoutBox {
        node: Some(node.clone()),
        style: style.clone(),
        x: x + margin[3],
        y: y + margin[0],
        content_width,
        content_height: 0.0,
        children: Vec::new(),
        inline_items: Vec::new(),
        link: link.clone(),
    }));

    // `<body>` and `<html>` are laid out like any other block.
    let mut cursor_y = content_y;
    let mut inliner = InlineLayout::new(content_x, cursor_y, content_width, &style);

    for child in dom::children(node) {
        if dom::is_text(&child) {
            inliner.add_text(
                &dom::text_content(&child),
                &style,
                link.clone(),
                measurer,
            );
            continue;
        }
        if !dom::is_element(&child) {
            continue;
        }
        let child_tag = dom::tag_name(&child).unwrap_or_default();
        let child_style = compute_style(&child, &style, sheets);
        match child_style.display {
            Display::None => continue,
            Display::Inline => {
                if child_tag == "img" {
                    inliner.add_image(&child, &child_style, link.clone());
                } else if child_tag == "input" || child_tag == "button" {
                    inliner.add_control(&child, &child_style, link.clone(), measurer);
                } else if child_tag == "br" {
                    inliner.line_break(measurer);
                } else {
                    inliner.add_inline_element(&child, &child_style, sheets, link.clone(), measurer);
                }
            }
            Display::Block => {
                inliner.finish_line(measurer);
                cursor_y = inliner.cursor_y;
                let child_box = layout_block(
                    &child,
                    &style,
                    sheets,
                    content_x,
                    cursor_y,
                    content_width,
                    measurer,
                    link.clone(),
                );
                let h = child_box.borrow().total_height();
                cursor_y += h;
                bx.borrow_mut().children.push(child_box);
                inliner.cursor_y = cursor_y;
            }
        }
    }
    inliner.finish_line(measurer);

    let mut b = bx.borrow_mut();
    b.inline_items = inliner.items;
    let inline_height = inliner.cursor_y - content_y;
    let block_children_height: f32 = b
        .children
        .iter()
        .map(|c| {
            let cb = c.borrow();
            cb.total_height()
        })
        .sum();
    // Children were positioned from content_y, so the content height is
    // however far the cursor advanced; inline content and block children
    // share the same cursor.
    let _ = block_children_height;
    b.content_height = match style.height.resolve(0.0) {
        Some(h) => h.max(inline_height),
        None => (inliner.cursor_y - content_y).max(0.0),
    };
    drop(b);
    bx
}

/// Accumulates inline content (text runs, images, controls) into lines,
/// wrapping at the block width.
struct InlineLayout {
    start_x: f32,
    max_width: f32,
    cursor_x: f32,
    cursor_y: f32,
    line_height: f32,
    line_start: usize, // index into `items` where the current line starts
    items: Vec<InlineContent>,
    align: crate::css::TextAlign,
}

impl InlineLayout {
    fn new(x: f32, y: f32, width: f32, style: &ComputedStyle) -> Self {
        InlineLayout {
            start_x: x,
            max_width: width,
            cursor_x: x,
            cursor_y: y,
            line_height: style.line_height.max(1.0),
            line_start: 0,
            items: Vec::new(),
            align: style.text_align,
        }
    }

    /// Add a run of text, wrapping word by word.
    fn add_text(
        &mut self,
        text: &str,
        style: &ComputedStyle,
        link: Option<String>,
        measurer: &dyn TextMeasurer,
    ) {
        let mut first_word = true;
        for word in text.split_whitespace() {
            let word_width: f32 = word
                .chars()
                .map(|c| measurer.char_width(c, style.font_size))
                .sum();
            let space = if first_word || self.cursor_x <= self.start_x + 0.5 {
                0.0
            } else {
                measurer.char_width(' ', style.font_size)
            };
            if self.cursor_x + space + word_width > self.start_x + self.max_width
                && self.cursor_x > self.start_x + 0.5
            {
                self.finish_line(measurer);
            }
            let x = self.cursor_x + space;
            self.items.push(InlineContent::Text {
                text: word.to_string(),
                x,
                y: self.cursor_y,
                width: word_width,
                color: style.color,
                font_size: style.font_size,
                font_weight: style.font_weight,
                link: link.clone(),
            });
            self.cursor_x = x + word_width;
            self.line_height = self.line_height.max(measurer.line_height(style.font_size));
            first_word = false;
        }
    }

    /// Recurse into an inline element, collecting its text with its style.
    fn add_inline_element(
        &mut self,
        node: &Handle,
        style: &ComputedStyle,
        sheets: &[StyleSheet],
        link: Option<String>,
        measurer: &dyn TextMeasurer,
    ) {
        let tag = dom::tag_name(node).unwrap_or_default();
        let link = if tag == "a" {
            dom::attr(node, "href").or(link)
        } else {
            link
        };
        for child in dom::children(node) {
            if dom::is_text(&child) {
                self.add_text(&dom::text_content(&child), style, link.clone(), measurer);
            } else if dom::is_element(&child) {
                let child_style = compute_style(&child, style, sheets);
                match child_style.display {
                    Display::None => continue,
                    Display::Inline => {
                        let ct = dom::tag_name(&child).unwrap_or_default();
                        if ct == "img" {
                            self.add_image(&child, &child_style, link.clone());
                        } else if ct == "br" {
                            self.line_break(measurer);
                        } else {
                            self.add_inline_element(&child, &child_style, sheets, link.clone(), measurer);
                        }
                    }
                    Display::Block => {
                        // A block inside inline content: end the line.
                        // (Real browsers would split the inline box; we
                        // just break the line — documented limitation.)
                        self.finish_line(measurer);
                        self.add_text(&dom::text_content(&child), style, link.clone(), measurer);
                    }
                }
            }
        }
    }

    fn add_image(&mut self, node: &Handle, style: &ComputedStyle, link: Option<String>) {
        let attr_px = |name: &str| -> Option<f32> {
            dom::attr(node, name).and_then(|v| v.trim().parse::<f32>().ok())
        };
        let mut w = style.width.resolve(self.max_width).unwrap_or(0.0);
        let mut h = style.height.resolve(0.0).unwrap_or(0.0);
        if w <= 0.0 {
            w = attr_px("width").unwrap_or(300.0);
        }
        if h <= 0.0 {
            h = attr_px("height").unwrap_or(150.0);
        }
        if self.cursor_x + w > self.start_x + self.max_width && self.cursor_x > self.start_x + 0.5
        {
            self.finish_line_raw();
        }
        let alt = dom::attr(node, "alt").unwrap_or_default();
        self.items.push(InlineContent::Image {
            x: self.cursor_x,
            y: self.cursor_y,
            width: w,
            height: h,
            alt,
            link,
        });
        self.cursor_x += w;
        self.line_height = self.line_height.max(h);
    }

    fn add_control(
        &mut self,
        node: &Handle,
        style: &ComputedStyle,
        link: Option<String>,
        measurer: &dyn TextMeasurer,
    ) {
        let tag = dom::tag_name(node).unwrap_or_default();
        let label = if tag == "button" {
            dom::text_content(node)
        } else {
            dom::attr(node, "value")
                .or_else(|| dom::attr(node, "placeholder"))
                .unwrap_or_default()
        };
        let text_w: f32 = label
            .chars()
            .map(|c| measurer.char_width(c, style.font_size))
            .sum();
        let w = style
            .width
            .resolve(self.max_width)
            .unwrap_or_else(|| text_w + 16.0);
        let h = style
            .height
            .resolve(0.0)
            .unwrap_or_else(|| measurer.line_height(style.font_size) + 8.0);
        if self.cursor_x + w > self.start_x + self.max_width && self.cursor_x > self.start_x + 0.5
        {
            self.finish_line_raw();
        }
        self.items.push(InlineContent::Control {
            x: self.cursor_x,
            y: self.cursor_y,
            width: w,
            height: h,
            label,
            link,
        });
        self.cursor_x += w;
        self.line_height = self.line_height.max(h);
    }

    fn line_break(&mut self, _measurer: &dyn TextMeasurer) {
        self.finish_line_raw();
    }

    /// Finish the current line: apply text alignment, advance the cursor.
    fn finish_line(&mut self, measurer: &dyn TextMeasurer) {
        let _ = measurer;
        self.finish_line_raw();
    }

    fn finish_line_raw(&mut self) {
        if self.cursor_x > self.start_x + 0.5 || self.line_start < self.items.len() {
            // Apply alignment to this line's items.
            let line_width = self.cursor_x - self.start_x;
            let shift = match self.align {
                crate::css::TextAlign::Center => (self.max_width - line_width) / 2.0,
                crate::css::TextAlign::Right => self.max_width - line_width,
                crate::css::TextAlign::Left => 0.0,
            };
            if shift > 0.0 {
                for item in &mut self.items[self.line_start..] {
                    match item {
                        InlineContent::Text { x, .. }
                        | InlineContent::Image { x, .. }
                        | InlineContent::Control { x, .. } => *x += shift,
                    }
                }
            }
            self.cursor_y += self.line_height;
        }
        self.cursor_x = self.start_x;
        self.line_height = 0.0;
        self.line_start = self.items.len();
    }
}

/// Hit-test a point (document space) against the layout tree.
/// Returns the `href` of the link at that point, if any.
pub fn hit_test(root: &BoxRef, x: f32, y: f32) -> Option<String> {
    let b = root.borrow();
    // Children first (they paint above their parent).
    for child in b.children.iter().rev() {
        if let Some(href) = hit_test(child, x, y) {
            return Some(href);
        }
    }
    // Inline items: text runs, images, controls.
    for item in &b.inline_items {
        let (ix, iy, iw, ih, link) = match item {
            InlineContent::Text {
                x,
                y,
                width,
                font_size,
                link,
                ..
            } => (*x, *y, *width, font_size * 1.2, link),
            InlineContent::Image {
                x,
                y,
                width,
                height,
                link,
                ..
            } => (*x, *y, *width, *height, link),
            InlineContent::Control {
                x,
                y,
                width,
                height,
                link,
                ..
            } => (*x, *y, *width, *height, link),
        };
        if let Some(href) = link {
            if x >= ix && x < ix + iw && y >= iy && y < iy + ih {
                return Some(href.clone());
            }
        }
    }
    // A block box itself is a link target if it (or an ancestor) is `<a>`.
    if let Some(link) = &b.link {
        let bx = b.x;
        let by = b.y;
        let bw = b.content_width
            + b.style.padding[1]
            + b.style.padding[3]
            + b.style.border_width[1]
            + b.style.border_width[3];
        let bh = b.content_height
            + b.style.padding[0]
            + b.style.padding[2]
            + b.style.border_width[0]
            + b.style.border_width[2];
        if x >= bx && x < bx + bw && y >= by && y < by + bh {
            return Some(link.clone());
        }
    }
    None
}
