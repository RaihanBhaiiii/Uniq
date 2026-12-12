//! Layout: block, flexbox, grid, and positioned layout over the DOM.
//!
//! This is the part of the engine we write ourselves. It is honest about
//! what it does and does not do:
//!
//! * Block boxes stack vertically; inline text wraps inside them.
//! * **Flexbox**: row/column, wrap, `justify-content`, `align-items`,
//!   `align-content`, `flex-grow`/`shrink`/`basis`, `order`, `gap`.
//! * **Grid**: explicit tracks (`px`/`%`/`fr`/`auto`/`repeat()`/
//!   `minmax()`), row-major auto-placement, `grid-column`/`grid-row`
//!   spans, `gap`.
//! * `position: relative` (offset after layout), `absolute` / `fixed`
//!   (positioned against the nearest positioned ancestor / viewport).
//! * **Floats**: `float: left | right` takes a block-level box out of
//!   normal flow at shrink-to-fit width; following line boxes shorten
//!   to avoid the float and return to full width below it; `clear`
//!   pushes a block below the relevant floats; a block container's
//!   height includes floats that extend past its last in-flow child.
//!   Block boxes themselves are NOT narrowed beside a float (only
//!   their inline content avoids it), and a float never intrudes into
//!   a different block formatting context (flex/grid item, table cell,
//!   floated or absolutely-positioned box).
//! * **Tables**: real CSS auto table layout — rows are collected from
//!   the table and its row groups (header groups first, footer groups
//!   last), column widths come from min/max-content measurement with
//!   explicit widths honoured, cells lay out as block containers at
//!   their column x, and a row's height is its tallest cell. `colspan`
//!   is supported; `rowspan` is not (the cell occupies one row).
//!   `border-spacing` / `border-collapse` are ignored, and a table
//!   with `width: auto` fills its containing width.
//! * Shadow DOM: a host lays out its shadow tree (via
//!   `dom::render_children`, with `<slot>` distribution) instead of
//!   its light-DOM children.
//! * `width`/`height`/`min/max-width/height`/`margin`/`padding`/
//!   `border`/`box-sizing` are honoured; percentages resolve against the
//!   containing block; percentage heights resolve when the containing
//!   height is definite.
//! * Images are real decoded images (or placeholders when unfetched);
//!   `<video>`/`<audio>` are replaced boxes with a player overlay.
//!
//! It does NOT do: margin collapsing, `z-index` paint order,
//! multi-column layout, or `overflow` clipping. Those are documented
//! gaps (see README).

use std::cell::RefCell;
use std::rc::Rc;

use crate::css::{
    compute_style, resolve_len, AlignContent, AlignItems, Clear, ComputedStyle, Display, Float,
    FlexDirection, FlexWrap, JustifyContent, Length, Position, StyleCtx, StyleSheet, TextAlign,
    TextDecoration, TrackSize, WhiteSpace,
};
use crate::dom::{self, Handle};
use crate::images::{DecodedImage, ImageCache};
use crate::media::{AUDIO_DEFAULT_HEIGHT, AUDIO_DEFAULT_WIDTH, VIDEO_DEFAULT_HEIGHT, VIDEO_DEFAULT_WIDTH};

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
        underline: bool,
        link: Option<String>,
    },
    /// An `<img>`: the decoded image when available, else a placeholder.
    Image {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        alt: String,
        image: Option<Rc<DecodedImage>>,
        /// `object-fit` — how the image fills the box when scaled.
        fit: crate::css::ObjectFit,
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
    /// A `<video>` / `<audio>` element (replaced box + player overlay).
    Media {
        x: f32,
        y: f32,
        width: f32,
        height: f32,
        kind: MediaKind,
        src: String,
        link: Option<String>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MediaKind {
    Video,
    Audio,
}

use crate::css::Rgba;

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
    /// Resolved margins [top, right, bottom, left] in px (percentages
    /// resolved against the containing width at layout time).
    pub margin: [f32; 4],
    pub children: Vec<Rc<RefCell<LayoutBox>>>,
    pub inline_items: Vec<InlineContent>,
    /// `href` of the nearest enclosing `<a>`, if any.
    pub link: Option<String>,
    /// `position: fixed` — painted without the scroll offset.
    pub fixed: bool,
}

pub type BoxRef = Rc<RefCell<LayoutBox>>;

impl LayoutBox {
    /// Total height including margins, borders and padding.
    pub fn total_height(&self) -> f32 {
        self.margin[0]
            + self.style.border_width[0]
            + self.style.padding[0].resolve(0.0).unwrap_or(0.0)
            + self.content_height
            + self.style.padding[2].resolve(0.0).unwrap_or(0.0)
            + self.style.border_width[2]
            + self.margin[2]
    }

    /// Total width including margins, borders and padding.
    pub fn total_width(&self) -> f32 {
        self.margin[3]
            + self.style.border_width[3]
            + self.style.padding[3].resolve(0.0).unwrap_or(0.0)
            + self.content_width
            + self.style.padding[1].resolve(0.0).unwrap_or(0.0)
            + self.style.border_width[1]
            + self.margin[1]
    }

    /// Border-box width / height.
    pub fn border_box_size(&self) -> (f32, f32) {
        (
            self.content_width
                + self.style.padding[1].resolve(0.0).unwrap_or(0.0)
                + self.style.padding[3].resolve(0.0).unwrap_or(0.0)
                + self.style.border_width[1]
                + self.style.border_width[3],
            self.content_height
                + self.style.padding[0].resolve(0.0).unwrap_or(0.0)
                + self.style.padding[2].resolve(0.0).unwrap_or(0.0)
                + self.style.border_width[0]
                + self.style.border_width[2],
        )
    }
}

/// The result of laying out a whole document.
pub struct LayoutTree {
    pub root: BoxRef,
    pub content_height: f32,
}

/// The containing block for absolutely-positioned descendants.
#[derive(Clone, Copy, Debug)]
pub struct AbsCtx {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: Option<f32>,
}

/// A placed float: its margin-box rect in document space, plus which
/// side it floats to. Line boxes shorten to avoid these rects, and
/// `clear` pushes a block below them.
#[derive(Clone, Copy, Debug)]
pub struct FloatBox {
    pub side: Float,
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl FloatBox {
    pub fn right(&self) -> f32 {
        self.x + self.width
    }
    pub fn bottom(&self) -> f32 {
        self.y + self.height
    }
    /// True when this float overlaps the vertical range `[y, y + h)`.
    fn intrudes_vertically(&self, y: f32, h: f32) -> bool {
        self.y < y + h && self.bottom() > y
    }
}

/// How far floats intrude into the horizontal range `[x, x + width)` on
/// the vertical range `[y, y + h)`: `(left_inset, right_inset)` in px,
/// measured from the range's own edges.
fn float_insets(floats: &[FloatBox], x: f32, width: f32, y: f32, h: f32) -> (f32, f32) {
    let mut left = 0.0f32;
    let mut right = 0.0f32;
    for f in floats {
        if !f.intrudes_vertically(y, h) {
            continue;
        }
        match f.side {
            Float::Left => left = left.max((f.right() - x).clamp(0.0, width)),
            Float::Right => right = right.max((x + width - f.x).clamp(0.0, width)),
            Float::None => {}
        }
    }
    (left, right)
}

/// The y a block with the given `clear` must start at so its top border
/// edge is below the bottom of the relevant floats (or `y` unchanged
/// when no relevant float reaches below `y`).
fn clearance_y(floats: &[FloatBox], clear: Clear, y: f32) -> f32 {
    let mut bottom = y;
    for f in floats {
        let relevant = match clear {
            Clear::None => false,
            Clear::Left => f.side == Float::Left,
            Clear::Right => f.side == Float::Right,
            Clear::Both => f.side != Float::None,
        };
        if relevant {
            bottom = bottom.max(f.bottom());
        }
    }
    bottom
}

/// Place a float's margin box of size (`margin_w`, `margin_h`) at the
/// given side, as high as possible starting at `cursor_y` inside the
/// horizontal range `[cx, cx + cw)`. When it does not fit beside the
/// floats already there, it drops below the blocking float and retries.
fn place_float(
    floats: &[FloatBox],
    side: Float,
    margin_w: f32,
    margin_h: f32,
    cursor_y: f32,
    cx: f32,
    cw: f32,
) -> (f32, f32) {
    let mut y = cursor_y;
    loop {
        let (left_inset, right_inset) = float_insets(floats, cx, cw, y, margin_h.max(1.0));
        let avail_x = cx + left_inset;
        let avail_w = (cw - left_inset - right_inset).max(0.0);
        if margin_w <= avail_w {
            let x = match side {
                Float::Right => avail_x + avail_w - margin_w,
                _ => avail_x,
            };
            return (x, y);
        }
        // Does not fit: drop below the lowest bottom among the floats
        // intruding at this y.
        let mut next_y: Option<f32> = None;
        for f in floats {
            if f.intrudes_vertically(y, margin_h.max(1.0)) {
                next_y = Some(next_y.map_or(f.bottom(), |b: f32| b.min(f.bottom())));
            }
        }
        match next_y {
            Some(b) if b > y => y = b,
            _ => {
                // No intruding float explains the lack of room (the
                // float is simply wider than the container): place it
                // at the edge anyway rather than looping forever.
                let x = match side {
                    Float::Right => cx + cw - margin_w,
                    _ => cx,
                };
                return (x, y);
            }
        }
    }
}

/// Everything the layout pass needs, threaded through the recursion.
pub struct LayoutCtx<'a> {
    pub style: StyleCtx<'a>,
    pub measurer: &'a dyn TextMeasurer,
    pub images: &'a ImageCache,
    pub base_url: Option<url::Url>,
    /// Nearest positioned ancestor's content box (for `absolute`).
    pub abs_ctx: Option<AbsCtx>,
    /// Floats placed so far in the current block formatting context.
    /// A new formatting context (floated / absolutely-positioned box,
    /// flex or grid container, table cell) starts with an empty list;
    /// ordinary block boxes share their parent's list, so a float can
    /// stick out of its container and shorten later siblings' lines.
    pub floats: Vec<FloatBox>,
}

/// Lay out the document rooted at `dom_root` into a viewport of the given
/// width. `sheets` are the author stylesheets in document order.
pub fn layout_document(
    dom_root: &Handle,
    sheets: &[StyleSheet],
    viewport_width: f32,
    viewport_height: f32,
    measurer: &dyn TextMeasurer,
    images: &ImageCache,
    base_url: Option<url::Url>,
) -> LayoutTree {
    let style_ctx = StyleCtx {
        sheets,
        viewport_width,
        viewport_height,
    };
    let mut ctx = LayoutCtx {
        style: style_ctx,
        measurer,
        images,
        base_url,
        abs_ctx: None,
        floats: Vec::new(),
    };
    let root_style = ComputedStyle::root();
    let root = layout_block(
        dom_root,
        &root_style,
        0.0,
        0.0,
        viewport_width,
        Some(viewport_height),
        &mut ctx,
        None,
    );
    let content_height = root.borrow().total_height();
    LayoutTree { root, content_height }
}

/// Resolve a box's content width from its style and the containing width.
/// Returns (content_width, margin_left, margin_right).
fn content_width_for(style: &ComputedStyle, containing_width: f32) -> f32 {
    let pad_h = resolve_len(style.padding[3], containing_width)
        + resolve_len(style.padding[1], containing_width);
    let border_h = style.border_width[3] + style.border_width[1];
    let margin_h = resolve_len(style.margin[3], containing_width)
        + resolve_len(style.margin[1], containing_width);
    let mut w = match style.width.resolve(containing_width) {
        Some(specified) => match style.box_sizing {
            crate::css::BoxSizing::BorderBox => (specified - pad_h - border_h).max(0.0),
            crate::css::BoxSizing::ContentBox => specified,
        },
        None => (containing_width - margin_h - border_h - pad_h).max(0.0),
    };
    // min/max-width apply to the border-box width in border-box sizing,
    // to the content width otherwise; approximate by clamping the
    // content width against the resolved min/max (converted the same way).
    let to_content = |l: Length| -> Option<f32> {
        l.resolve(containing_width).map(|v| match style.box_sizing {
            crate::css::BoxSizing::BorderBox => (v - pad_h - border_h).max(0.0),
            crate::css::BoxSizing::ContentBox => v,
        })
    };
    if let Some(min) = to_content(style.min_width) {
        w = w.max(min);
    }
    if let Some(max) = to_content(style.max_width) {
        w = w.min(max);
    }
    w.max(0.0)
}

/// Resolve a box's content height from its style and the (possibly
/// definite) containing height. `None` = auto.
fn content_height_for(style: &ComputedStyle, containing_height: Option<f32>) -> Option<f32> {
    let ch = containing_height?;
    let pad_v = resolve_len(style.padding[0], ch) + resolve_len(style.padding[2], ch);
    let border_v = style.border_width[0] + style.border_width[2];
    let mut h = style.height.resolve(ch).map(|specified| match style.box_sizing {
        crate::css::BoxSizing::BorderBox => (specified - pad_v - border_v).max(0.0),
        crate::css::BoxSizing::ContentBox => specified,
    })?;
    let to_content = |l: Length| -> Option<f32> {
        l.resolve(ch).map(|v| match style.box_sizing {
            crate::css::BoxSizing::BorderBox => (v - pad_v - border_v).max(0.0),
            crate::css::BoxSizing::ContentBox => v,
        })
    };
    if let Some(min) = to_content(style.min_height) {
        h = h.max(min);
    }
    if let Some(max) = to_content(style.max_height) {
        h = h.min(max);
    }
    Some(h.max(0.0))
}

/// Lay out one element as a box. `x`/`y` are the margin-box origin (the
/// caller positions the box); `containing_width` is the width the box's
/// content may use before its own margins/borders/padding;
/// `containing_height` is the definite containing height, if any
/// (`None` when the containing height is auto — percentage heights then
/// resolve to auto).
#[allow(clippy::too_many_arguments)]
pub fn layout_block(
    node: &Handle,
    parent_style: &ComputedStyle,
    x: f32,
    y: f32,
    containing_width: f32,
    containing_height: Option<f32>,
    ctx: &mut LayoutCtx,
    parent_link: Option<String>,
) -> BoxRef {
    let style = compute_style(node, parent_style, &ctx.style);
    layout_block_with_style(
        node,
        style,
        x,
        y,
        containing_width,
        containing_height,
        None,
        ctx,
        parent_link,
    )
}

/// Like `layout_block`, but the style is already computed (used by the
/// absolute-positioning path, which needs the style to work out the
/// position before laying out) and the content width can be forced
/// (used by flex/grid, where the resolved main size overrides `width`).
#[allow(clippy::too_many_arguments)]
fn layout_block_with_style(
    node: &Handle,
    style: ComputedStyle,
    x: f32,
    y: f32,
    containing_width: f32,
    containing_height: Option<f32>,
    forced_content_width: Option<f32>,
    ctx: &mut LayoutCtx,
    parent_link: Option<String>,
) -> BoxRef {
    let tag = dom::tag_name(node).unwrap_or_default();
    let link = if tag == "a" {
        dom::attr(node, "href").or(parent_link)
    } else {
        parent_link
    };

    let margin = [
        resolve_len(style.margin[0], containing_width),
        resolve_len(style.margin[1], containing_width),
        resolve_len(style.margin[2], containing_width),
        resolve_len(style.margin[3], containing_width),
    ];
    let border = style.border_width;
    let padding = [
        resolve_len(style.padding[0], containing_width),
        resolve_len(style.padding[1], containing_width),
        resolve_len(style.padding[2], containing_width),
        resolve_len(style.padding[3], containing_width),
    ];

    let content_width = match forced_content_width {
        Some(w) => w.max(0.0),
        None => content_width_for(&style, containing_width),
    };
    // `margin: 0 auto` on a box with a definite width centres it inside
    // its containing block (or pushes it to the right when only the
    // left margin is auto). Real CSS treats auto margins as free space.
    let mut x_shift = 0.0;
    if forced_content_width.is_none() && style.width != Length::Auto {
        let left_auto = style.margin[3] == Length::Auto;
        let right_auto = style.margin[1] == Length::Auto;
        if left_auto || right_auto {
            let pad_h = padding[3] + padding[1];
            let border_h = border[3] + border[1];
            let border_box_w = content_width + pad_h + border_h;
            let free = (containing_width - border_box_w - margin[3] - margin[1]).max(0.0);
            x_shift = match (left_auto, right_auto) {
                (true, true) => free / 2.0,
                (true, false) => free,
                _ => 0.0,
            };
        }
    }
    let content_x = x + x_shift + margin[3] + border[3] + padding[3];
    let content_y = y + margin[0] + border[0] + padding[0];
    let fixed = style.position == Position::Fixed;

    let bx = BoxRef::new(RefCell::new(LayoutBox {
        node: Some(node.clone()),
        style: style.clone(),
        x: x + x_shift + margin[3],
        y: y + margin[0],
        content_width,
        content_height: 0.0,
        margin,
        children: Vec::new(),
        inline_items: Vec::new(),
        link: link.clone(),
        fixed,
    }));

    // The containing block for absolutely-positioned descendants: this
    // box, if it is positioned; otherwise whatever we inherited.
    let my_abs_ctx = if style.position != Position::Static {
        Some(AbsCtx {
            x: content_x,
            y: content_y,
            width: content_width,
            height: content_height_for(&style, containing_height),
        })
    } else {
        ctx.abs_ctx
    };
    let saved_abs = ctx.abs_ctx;
    ctx.abs_ctx = my_abs_ctx;

    let mut abs_children: Vec<(Handle, ComputedStyle)> = Vec::new();
    let mut content_height: f32;

    // A new block formatting context starts with no floats: floats from
    // outside must not intrude into it, and floats inside it must not
    // leak out to following siblings.
    let bfc_root = style.float != Float::None
        || matches!(style.position, Position::Absolute | Position::Fixed)
        || matches!(
            style.display,
            Display::Flex
                | Display::Grid
                | Display::Table
                | Display::TableCell
                | Display::InlineTable
        );
    let saved_floats = if bfc_root {
        Some(std::mem::take(&mut ctx.floats))
    } else {
        None
    };

    match style.display {
        Display::Table | Display::InlineTable => {
            content_height = layout_table(
                node,
                &style,
                content_x,
                content_y,
                content_width,
                containing_height,
                ctx,
                link.clone(),
                &bx,
                &mut abs_children,
            );
        }
        Display::Flex => {
            content_height = layout_flex_children(
                node,
                &style,
                content_x,
                content_y,
                content_width,
                containing_height,
                ctx,
                link.clone(),
                &bx,
                &mut abs_children,
            );
        }
        Display::Grid => {
            content_height = layout_grid_children(
                node,
                &style,
                content_x,
                content_y,
                content_width,
                containing_height,
                ctx,
                link.clone(),
                &bx,
                &mut abs_children,
            );
        }
        Display::None => {
            content_height = 0.0;
        }
        _ => {
            content_height = layout_flow_children(
                node,
                &style,
                content_x,
                content_y,
                content_width,
                containing_height,
                ctx,
                link.clone(),
                &bx,
                &mut abs_children,
            );
        }
    }

    // Restore the outer float list: floats placed inside a new
    // formatting context do not leak out (see above).
    if let Some(saved) = saved_floats {
        ctx.floats = saved;
    }

    // Absolutely-positioned children are laid out after the normal flow,
    // against this box (if positioned) or the inherited context.
    let abs_ctx = ctx.abs_ctx;
    for (child, child_style) in abs_children {
        let child_box = layout_absolute(
            &child,
            child_style,
            &style,
            abs_ctx,
            ctx.viewport_size(),
            ctx,
            link.clone(),
        );
        bx.borrow_mut().children.push(child_box);
    }

    // Definite height wins over content height.
    if let Some(h) = content_height_for(&style, containing_height) {
        content_height = h.max(content_height);
    }

    // `position: relative` offsets the whole box (children included —
    // they are positioned relative to the box origin).
    if style.position == Position::Relative {
        let dx = resolve_len(style.left, containing_width)
            - resolve_len(style.right, containing_width);
        let dy = resolve_len(style.top, containing_height.unwrap_or(0.0))
            - resolve_len(style.bottom, containing_height.unwrap_or(0.0));
        if dx != 0.0 || dy != 0.0 {
            translate_box(&bx, dx, dy);
        }
    }

    {
        let mut b = bx.borrow_mut();
        b.content_height = content_height;
    }
    let (bb_w, bb_h) = bx.borrow().border_box_size();
    dom::set_layout_size(node, bb_w, bb_h);

    ctx.abs_ctx = saved_abs;
    bx
}

/// Viewport size helper (used by the absolute-positioning path).
impl<'a> LayoutCtx<'a> {
    fn viewport_size(&self) -> (f32, f32) {
        (
            self.style.viewport_width,
            self.style.viewport_height,
        )
    }
}

/// Lay out an absolutely- or fixed-positioned element against its
/// containing block (`abs_ctx`, or the viewport when `fixed`).
#[allow(clippy::too_many_arguments)]
fn layout_absolute(
    node: &Handle,
    style: ComputedStyle,
    _parent_style: &ComputedStyle,
    abs_ctx: Option<AbsCtx>,
    viewport: (f32, f32),
    ctx: &mut LayoutCtx,
    parent_link: Option<String>,
) -> BoxRef {
    let fixed = style.position == Position::Fixed;
    let cb = if fixed {
        AbsCtx {
            x: 0.0,
            y: 0.0,
            width: viewport.0,
            height: Some(viewport.1),
        }
    } else {
        abs_ctx.unwrap_or(AbsCtx {
            x: 0.0,
            y: 0.0,
            width: viewport.0,
            height: Some(viewport.1),
        })
    };
    let pad_h = resolve_len(style.padding[3], cb.width) + resolve_len(style.padding[1], cb.width);
    let border_h = style.border_width[3] + style.border_width[1];
    let margin_h =
        resolve_len(style.margin[3], cb.width) + resolve_len(style.margin[1], cb.width);
    let left = style.left.resolve(cb.width);
    let right = style.right.resolve(cb.width);
    let top = style.top.resolve(cb.height.unwrap_or(0.0));
    let bottom = style.bottom.resolve(cb.height.unwrap_or(0.0));

    // Width: explicit, else (left+right) stretches, else shrink-to-fit
    // (measure max-content, clamped to the containing block).
    let width = match style.width.resolve(cb.width) {
        Some(w) => match style.box_sizing {
            crate::css::BoxSizing::BorderBox => (w - pad_h - border_h).max(0.0),
            crate::css::BoxSizing::ContentBox => w,
        },
        None => {
            if let (Some(l), Some(r)) = (left, right) {
                (cb.width - l - r - margin_h - pad_h - border_h).max(0.0)
            } else {
                let (mc, _) = measure_max_content(node, &style, ctx, parent_link.clone());
                let mc_content = (mc - pad_h - border_h).max(0.0);
                let max_w = (cb.width
                    - left.unwrap_or(0.0)
                    - right.unwrap_or(0.0)
                    - margin_h
                    - pad_h
                    - border_h)
                    .max(0.0);
                mc_content.min(max_w)
            }
        }
    };
    let x = match (left, right) {
        (Some(l), _) => cb.x + l,
        (None, Some(r)) => cb.x + cb.width - r - width - pad_h - border_h - margin_h,
        (None, None) => cb.x,
    };
    let y = match (top, bottom) {
        (Some(t), _) => cb.y + t,
        (None, Some(b)) => {
            // Bottom-anchored: height is unknown until laid out; use the
            // static position (top of the containing block) as a
            // fallback — browsers would use the static position too
            // when neither top nor height is definite.
            let _ = b;
            cb.y
        }
        (None, None) => cb.y,
    };
    // Lay the box out at its final position, forcing the computed
    // width (shrink-to-fit or stretched). Its own containing height
    // is the containing block's height (for % heights).
    layout_block_with_style(
        node,
        style,
        x,
        y,
        width,
        cb.height,
        Some(width),
        ctx,
        parent_link,
    )
}

/// Move a box (and everything inside it) by (dx, dy).
fn translate_box(b: &BoxRef, dx: f32, dy: f32) {
    let mut b = b.borrow_mut();
    b.x += dx;
    b.y += dy;
    for item in &mut b.inline_items {
        match item {
            InlineContent::Text { x, y, .. }
            | InlineContent::Image { x, y, .. }
            | InlineContent::Control { x, y, .. }
            | InlineContent::Media { x, y, .. } => {
                *x += dx;
                *y += dy;
            }
        }
    }
    for child in &b.children {
        translate_box(child, dx, dy);
    }
}

// ---------------------------------------------------------------------------
// Block flow layout.
// ---------------------------------------------------------------------------

/// Lay out a block container's children in normal flow. Returns the
/// content height. Absolutely-positioned children are collected into
/// `abs_children` for the caller to position.
#[allow(clippy::too_many_arguments)]
fn layout_flow_children(
    node: &Handle,
    style: &ComputedStyle,
    content_x: f32,
    content_y: f32,
    content_width: f32,
    containing_height: Option<f32>,
    ctx: &mut LayoutCtx,
    link: Option<String>,
    bx: &BoxRef,
    abs_children: &mut Vec<(Handle, ComputedStyle)>,
) -> f32 {
    let child_containing_height = content_height_for(style, containing_height);
    let mut cursor_y = content_y;
    let mut inliner = InlineLayout::new(content_x, cursor_y, content_width, style, ctx);
    // Floats placed by this container (and its in-flow descendants):
    // the container's height must include them even when they stick out
    // below the last in-flow child.
    let floats_start = ctx.floats.len();

    for child in dom::render_children(node) {
        if dom::is_text(&child) {
            inliner.add_text(
                &dom::text_content(&child),
                style,
                link.clone(),
                &ctx.floats,
                ctx.measurer,
            );
            continue;
        }
        if !dom::is_element(&child) {
            continue;
        }
        let child_style = compute_style(&child, style, &ctx.style);
        if child_style.display == Display::None {
            continue;
        }
        if child_style.position == Position::Absolute
            || child_style.position == Position::Fixed
        {
            abs_children.push((child, child_style));
            continue;
        }
        // A floated box leaves normal flow: finish the current line,
        // place it at the edge at the current cursor, and record it so
        // following line boxes shorten around it. (The float itself
        // does not advance the cursor.)
        if child_style.float != Float::None {
            inliner.finish_line(&ctx.floats, ctx.measurer);
            cursor_y = inliner.cursor_y;
            let float_box = layout_float(
                &child,
                child_style,
                style,
                content_x,
                cursor_y,
                content_width,
                child_containing_height,
                ctx,
                link.clone(),
            );
            bx.borrow_mut().children.push(float_box);
            continue;
        }
        let child_tag = dom::tag_name(&child).unwrap_or_default();
        match child_style.display {
            Display::None => continue,
            Display::Inline => {
                if child_tag == "img" {
                    inliner.add_image(&child, &child_style, link.clone(), ctx);
                } else if child_tag == "video" || child_tag == "audio" {
                    inliner.add_media(&child, &child_style, link.clone(), ctx);
                } else if child_tag == "input" || child_tag == "button" {
                    inliner.add_control(
                        &child,
                        &child_style,
                        link.clone(),
                        &ctx.floats,
                        ctx.measurer,
                    );
                } else if child_tag == "br" {
                    inliner.line_break(&ctx.floats);
                } else {
                    inliner.add_inline_element(&child, &child_style, link.clone(), ctx);
                }
            }
            _ => {
                inliner.finish_line(&ctx.floats, ctx.measurer);
                cursor_y = inliner.cursor_y;
                // `clear` pushes the block below the bottom of the
                // relevant floats.
                if child_style.clear != Clear::None {
                    cursor_y = cursor_y
                        .max(clearance_y(&ctx.floats, child_style.clear, cursor_y));
                    inliner.cursor_y = cursor_y;
                }
                let child_box = layout_block(
                    &child,
                    style,
                    content_x,
                    cursor_y,
                    content_width,
                    child_containing_height,
                    ctx,
                    link.clone(),
                );
                let h = child_box.borrow().total_height();
                cursor_y += h;
                bx.borrow_mut().children.push(child_box);
                inliner.cursor_y = cursor_y;
            }
        }
    }
    inliner.finish_line(&ctx.floats, ctx.measurer);

    let mut b = bx.borrow_mut();
    b.inline_items = inliner.items;
    let mut height = inliner.cursor_y - content_y;
    for f in &ctx.floats[floats_start..] {
        height = height.max(f.bottom() - content_y);
    }
    height
}

/// Lay out a floated element at shrink-to-fit width and place it at
/// the given side, as high as possible starting at `cursor_y` inside
/// the containing range `[content_x, content_x + content_width)`.
/// The placed float is recorded in `ctx.floats` and the laid-out box is
/// returned (the caller adds it to the parent's children). The float
/// does not advance the caller's cursor.
#[allow(clippy::too_many_arguments)]
fn layout_float(
    node: &Handle,
    style: ComputedStyle,
    parent_style: &ComputedStyle,
    content_x: f32,
    cursor_y: f32,
    content_width: f32,
    containing_height: Option<f32>,
    ctx: &mut LayoutCtx,
    link: Option<String>,
) -> BoxRef {
    let tag = dom::tag_name(node).unwrap_or_default();
    let pad_h = resolve_len(style.padding[3], content_width)
        + resolve_len(style.padding[1], content_width);
    let border_h = style.border_width[3] + style.border_width[1];
    let margin_h = resolve_len(style.margin[3], content_width)
        + resolve_len(style.margin[1], content_width);
    // Shrink-to-fit width: an explicit `width` wins; replaced elements
    // use their intrinsic size; anything else measures max-content,
    // clamped to the containing width.
    let forced_content_width: f32 = if style.width != Length::Auto {
        content_width_for(&style, content_width)
    } else if matches!(tag.as_str(), "img" | "video" | "audio") {
        replaced_size(node, &style, content_width, ctx).0
    } else {
        let (mc, _) = measure_max_content(node, parent_style, ctx, link.clone());
        let mc_content = (mc - pad_h - border_h).max(0.0);
        mc_content.min((content_width - margin_h - pad_h - border_h).max(0.0))
    };
    // Lay out at (0,0) to learn the height, then move to the placed
    // position (the height is needed to place it around other floats).
    let bx = layout_block_with_style(
        node,
        style.clone(),
        0.0,
        0.0,
        content_width,
        containing_height,
        Some(forced_content_width),
        ctx,
        link.clone(),
    );
    // A floated replaced element (or form control) has no children, so
    // block flow gives it no height: force its intrinsic height.
    let forced_h = match tag.as_str() {
        "img" | "video" | "audio" => Some(replaced_size(node, &style, content_width, ctx).1),
        "input" | "button" => {
            let (_, mh) = measure_max_content(node, parent_style, ctx, link);
            let pad_v = resolve_len(style.padding[0], content_width)
                + resolve_len(style.padding[2], content_width);
            let border_v = style.border_width[0] + style.border_width[2];
            Some((mh - pad_v - border_v).max(0.0))
        }
        _ => None,
    };
    if let Some(h) = forced_h {
        bx.borrow_mut().content_height = h;
    }
    // An explicit px height is definite even when the containing height
    // is not: the shared `content_height_for` only resolves heights
    // against a definite containing height, so a floated box would
    // otherwise lose its `height` (and its container would collapse
    // around it). Apply it here, as a floor like the shared path does.
    // (Replaced elements are already handled by `forced_h` above.)
    if forced_h.is_none() {
        if let Length::Px(px) = style.height {
            let pad_v = resolve_len(style.padding[0], content_width)
                + resolve_len(style.padding[2], content_width);
            let border_v = style.border_width[0] + style.border_width[2];
            let h = match style.box_sizing {
                crate::css::BoxSizing::BorderBox => (px - pad_v - border_v).max(0.0),
                crate::css::BoxSizing::ContentBox => px,
            };
            let mut b = bx.borrow_mut();
            b.content_height = h.max(b.content_height);
        }
    }
    let total_h = bx.borrow().total_height();
    let total_w = bx.borrow().total_width();
    let (x, y) = place_float(
        &ctx.floats,
        style.float,
        total_w,
        total_h,
        cursor_y,
        content_x,
        content_width,
    );
    translate_box(&bx, x, y);
    ctx.floats.push(FloatBox {
        side: style.float,
        x,
        y,
        width: total_w,
        height: total_h,
    });
    bx
}

/// Accumulates inline content (text runs, images, controls) into lines,
/// wrapping at the block width. Line boxes shorten to avoid floats: the
/// current line's available segment (`line_x`, `line_width`) is
/// recomputed from the float list whenever a new line starts.
struct InlineLayout<'a> {
    start_x: f32,
    max_width: f32,
    cursor_x: f32,
    cursor_y: f32,
    line_height: f32,
    line_start: usize, // index into `items` where the current line starts
    items: Vec<InlineContent>,
    align: TextAlign,
    white_space: WhiteSpace,
    /// Fallback line height from the block's style (used to size the
    /// float-intrusion query before the line has any content).
    base_line_height: f32,
    /// The current line's available segment (document space), shortened
    /// by floats intruding at this line's y.
    line_x: f32,
    line_width: f32,
    /// True once content has been added to the current line; while false
    /// the line segment is recomputed from the current floats on demand.
    line_started: bool,
    /// A collapsible space is owed before the next word: the previous
    /// text run ended with whitespace (or was whitespace-only, e.g.
    /// the `" "` text node between two links). Without this, spaces
    /// between inline elements vanish (`<a>News</a> <a>new</a>` would
    /// paint as `Newsnew`). Consumed by the next word / replaced
    /// element, dropped at the start of a line.
    pending_space: bool,
    _phantom: std::marker::PhantomData<&'a ()>,
}

impl<'a> InlineLayout<'a> {
    fn new(x: f32, y: f32, width: f32, style: &ComputedStyle, _ctx: &LayoutCtx) -> Self {
        InlineLayout {
            start_x: x,
            max_width: width,
            cursor_x: x,
            cursor_y: y,
            line_height: style.line_height.max(1.0),
            line_start: 0,
            items: Vec::new(),
            align: style.text_align,
            white_space: style.white_space,
            base_line_height: style.line_height.max(1.0),
            line_x: x,
            line_width: width,
            line_started: false,
            pending_space: false,
            _phantom: std::marker::PhantomData,
        }
    }

    /// (Re)compute the current line's available segment from the floats
    /// intruding at the line's y. When the whole line is blocked, drop
    /// below the intruding floats and retry.
    fn begin_line(&mut self, floats: &[FloatBox]) {
        let mut y = self.cursor_y;
        loop {
            let lh = self.line_height.max(self.base_line_height).max(1.0);
            let (left, right) = float_insets(floats, self.start_x, self.max_width, y, lh);
            let w = (self.max_width - left - right).max(0.0);
            if w > 0.0 {
                self.line_x = self.start_x + left;
                self.line_width = w;
                self.cursor_x = self.line_x;
                self.cursor_y = y;
                return;
            }
            let mut next_y: Option<f32> = None;
            for f in floats {
                if f.intrudes_vertically(y, lh) {
                    next_y = Some(next_y.map_or(f.bottom(), |b: f32| b.min(f.bottom())));
                }
            }
            match next_y {
                Some(b) if b > y => y = b,
                // No float explains the blockage (or there are no
                // floats): keep a zero-width line rather than looping.
                _ => {
                    self.line_x = self.start_x + left;
                    self.line_width = 0.0;
                    self.cursor_x = self.line_x;
                    self.cursor_y = y;
                    return;
                }
            }
        }
    }

    /// Make sure the current line's segment reflects the floats at this
    /// y (called before adding content to a fresh line).
    fn ensure_line(&mut self, floats: &[FloatBox]) {
        if !self.line_started {
            self.begin_line(floats);
            self.line_started = true;
        }
    }

    /// Add a run of text, wrapping word by word (or not, per
    /// `white-space`).
    fn add_text(
        &mut self,
        text: &str,
        style: &ComputedStyle,
        link: Option<String>,
        floats: &[FloatBox],
        measurer: &dyn TextMeasurer,
    ) {
        match self.white_space {
            WhiteSpace::Pre => {
                // No wrapping, no collapsing; newlines break lines.
                for (i, line) in text.split('\n').enumerate() {
                    if i > 0 {
                        self.finish_line_raw(floats);
                    }
                    self.add_text_run(line, style, link.clone(), floats, measurer, false);
                }
            }
            WhiteSpace::NoWrap => {
                self.add_text_run(text, style, link.clone(), floats, measurer, false);
            }
            WhiteSpace::PreWrap | WhiteSpace::PreLine => {
                for (i, line) in text.split('\n').enumerate() {
                    if i > 0 {
                        self.finish_line_raw(floats);
                    }
                    self.add_text_run(line, style, link.clone(), floats, measurer, true);
                }
            }
            WhiteSpace::Normal => {
                self.add_text_run(text, style, link, floats, measurer, true);
            }
        }
    }

    /// Add text; `wrap` splits on whitespace and wraps at the width,
    /// `!wrap` keeps the text as one run (may overflow).
    fn add_text_run(
        &mut self,
        text: &str,
        style: &ComputedStyle,
        link: Option<String>,
        floats: &[FloatBox],
        measurer: &dyn TextMeasurer,
        wrap: bool,
    ) {
        self.ensure_line(floats);
        if wrap {
            // Whitespace collapses to one space between words — and a
            // run that is only whitespace still owes that space to the
            // next word (it is the space between two inline elements).
            let starts_ws = text
                .chars()
                .next()
                .map(|c| c.is_whitespace())
                .unwrap_or(false);
            let mut first_word = true;
            for word in text.split_whitespace() {
                let word_width: f32 = word
                    .chars()
                    .map(|c| measurer.char_width(c, style.font_size))
                    .sum();
                let mut space = if self.cursor_x <= self.line_x + 0.5 {
                    // Start of line: leading whitespace collapses away.
                    0.0
                } else if first_word {
                    if starts_ws || self.pending_space {
                        measurer.char_width(' ', style.font_size)
                    } else {
                        0.0
                    }
                } else {
                    measurer.char_width(' ', style.font_size)
                };
                if self.cursor_x + space + word_width > self.line_x + self.line_width
                    && self.cursor_x > self.line_x + 0.5
                {
                    self.finish_line(floats, measurer);
                    // No leading space at the start of a wrapped line.
                    space = 0.0;
                }
                self.push_text(word, word_width, style, link.clone(), space, floats, measurer);
                first_word = false;
            }
            // Remember a trailing space for the next run (also true for
            // a whitespace-only run, which pushed no words at all).
            self.pending_space = text
                .chars()
                .last()
                .map(|c| c.is_whitespace())
                .unwrap_or(false);
        } else {
            // One run, preserving spaces (for `pre` / `nowrap`).
            let width: f32 = text
                .chars()
                .map(|c| measurer.char_width(c, style.font_size))
                .sum();
            if !text.is_empty() {
                self.push_text(text, width, style, link, 0.0, floats, measurer);
            }
            // Spaces inside the run were painted verbatim; nothing is
            // owed to the next run.
            self.pending_space = false;
        }
    }

    fn push_text(
        &mut self,
        text: &str,
        width: f32,
        style: &ComputedStyle,
        link: Option<String>,
        space: f32,
        floats: &[FloatBox],
        measurer: &dyn TextMeasurer,
    ) {
        self.ensure_line(floats);
        let x = self.cursor_x + space;
        self.items.push(InlineContent::Text {
            text: text.to_string(),
            x,
            y: self.cursor_y,
            width,
            color: style.color,
            font_size: style.font_size,
            font_weight: style.font_weight,
            underline: style.text_decoration == TextDecoration::Underline,
            link,
        });
        self.cursor_x = x + width;
        self.line_height = self.line_height.max(measurer.line_height(style.font_size));
    }

    /// Recurse into an inline element, collecting its text with its style.
    fn add_inline_element(
        &mut self,
        node: &Handle,
        style: &ComputedStyle,
        link: Option<String>,
        ctx: &mut LayoutCtx,
    ) {
        let tag = dom::tag_name(node).unwrap_or_default();
        let link = if tag == "a" {
            dom::attr(node, "href").or(link)
        } else {
            link
        };
        // Horizontal margins apply to inline boxes (vertical ones do
        // not). E.g. Hacker News' `.hnname { margin-right: 5px }` is
        // the only gap between "Hacker News" and the "new" link.
        // Dropped at the start of a line, like a leading space.
        let ml = crate::css::resolve_len(style.margin[3], self.max_width);
        if ml > 0.0 && self.cursor_x > self.line_x + 0.5 {
            self.cursor_x += ml;
        }
        for child in dom::render_children(node) {
            if dom::is_text(&child) {
                self.add_text(
                    &dom::text_content(&child),
                    style,
                    link.clone(),
                    &ctx.floats,
                    ctx.measurer,
                );
            } else if dom::is_element(&child) {
                let child_style = compute_style(&child, style, &ctx.style);
                match child_style.display {
                    Display::None => continue,
                    Display::Inline => {
                        let ct = dom::tag_name(&child).unwrap_or_default();
                        if ct == "img" {
                            self.add_image(&child, &child_style, link.clone(), ctx);
                        } else if ct == "video" || ct == "audio" {
                            self.add_media(&child, &child_style, link.clone(), ctx);
                        } else if ct == "br" {
                            self.line_break(&ctx.floats);
                        } else {
                            self.add_inline_element(&child, &child_style, link.clone(), ctx);
                        }
                    }
                    _ => {
                        // A block inside inline content: end the line,
                        // then add the child's text node by node — NOT
                        // via `text_content`, which concatenates across
                        // element boundaries with no separator ("News" +
                        // "new" would become "Newsnew"). Walking the
                        // text nodes keeps whitespace-only nodes as the
                        // pending space between words.
                        // (Real browsers would split the inline box; we
                        // just break the line — documented limitation.)
                        self.finish_line(&ctx.floats, ctx.measurer);
                        self.add_descendant_text(&child, style, link.clone(), ctx);
                    }
                }
            }
        }
        let mr = crate::css::resolve_len(style.margin[1], self.max_width);
        if mr > 0.0 && self.cursor_x > self.line_x + 0.5 {
            self.cursor_x += mr;
        }
    }

    /// Add every descendant text node of `node` as its own text run.
    /// Used for block content nested inside an inline element, where
    /// `dom::text_content` would glue words across element boundaries.
    /// Whitespace-only nodes flow through `add_text` and become the
    /// pending space between the neighbouring words.
    fn add_descendant_text(
        &mut self,
        node: &Handle,
        style: &ComputedStyle,
        link: Option<String>,
        ctx: &mut LayoutCtx,
    ) {
        for child in dom::render_children(node) {
            if dom::is_text(&child) {
                self.add_text(
                    &dom::text_content(&child),
                    style,
                    link.clone(),
                    &ctx.floats,
                    ctx.measurer,
                );
            } else if dom::is_element(&child) {
                let child_style = compute_style(&child, style, &ctx.style);
                if child_style.display == Display::None {
                    continue;
                }
                self.add_descendant_text(&child, &child_style, link.clone(), ctx);
            }
        }
    }

    fn add_image(
        &mut self,
        node: &Handle,
        style: &ComputedStyle,
        link: Option<String>,
        ctx: &mut LayoutCtx,
    ) {
        self.ensure_line(&ctx.floats);
        // A space owed from a preceding whitespace-only text node
        // separates the image from the previous word.
        if self.pending_space && self.cursor_x > self.line_x + 0.5 {
            self.cursor_x += ctx.measurer.char_width(' ', style.font_size);
        }
        self.pending_space = false;
        // The decoded image, when fetched.
        let mut decoded: Option<Rc<DecodedImage>> = None;
        if let Some(src) = dom::attr(node, "src") {
            let url = resolve_src(&src, &ctx.base_url);
            if let Some(img) = ctx.images.get(&url) {
                decoded = Some(img);
            }
        }
        let (w, h) = replaced_size(node, style, self.max_width, ctx);
        if self.cursor_x + w > self.line_x + self.line_width
            && self.cursor_x > self.line_x + 0.5
        {
            self.finish_line_raw(&ctx.floats);
        }
        let alt = dom::attr(node, "alt").unwrap_or_default();
        self.items.push(InlineContent::Image {
            x: self.cursor_x,
            y: self.cursor_y,
            width: w,
            height: h,
            alt,
            image: decoded,
            fit: style.object_fit,
            link,
        });
        self.cursor_x += w;
        self.line_height = self.line_height.max(h);
    }

    fn add_media(
        &mut self,
        node: &Handle,
        style: &ComputedStyle,
        link: Option<String>,
        ctx: &mut LayoutCtx,
    ) {
        self.ensure_line(&ctx.floats);
        // A space owed from a preceding whitespace-only text node
        // separates the media box from the previous word.
        if self.pending_space && self.cursor_x > self.line_x + 0.5 {
            self.cursor_x += ctx.measurer.char_width(' ', style.font_size);
        }
        self.pending_space = false;
        let tag = dom::tag_name(node).unwrap_or_default();
        let kind = if tag == "audio" {
            MediaKind::Audio
        } else {
            MediaKind::Video
        };
        let (w, h) = replaced_size(node, style, self.max_width, ctx);
        if self.cursor_x + w > self.line_x + self.line_width
            && self.cursor_x > self.line_x + 0.5
        {
            self.finish_line_raw(&ctx.floats);
        }
        let src = dom::attr(node, "src").unwrap_or_else(|| {
            dom::element_children(node)
                .into_iter()
                .find(|c| dom::tag_name(c).as_deref() == Some("source"))
                .and_then(|s| dom::attr(&s, "src"))
                .unwrap_or_default()
        });
        // Store the resolved absolute URL: the render pass looks the
        // decoded video frame up by this string.
        let src = resolve_src(&src, &ctx.base_url);
        self.items.push(InlineContent::Media {
            x: self.cursor_x,
            y: self.cursor_y,
            width: w,
            height: h,
            kind,
            src,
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
        floats: &[FloatBox],
        measurer: &dyn TextMeasurer,
    ) {
        self.ensure_line(floats);
        // A space owed from a preceding whitespace-only text node
        // separates the control from the previous word.
        if self.pending_space && self.cursor_x > self.line_x + 0.5 {
            self.cursor_x += measurer.char_width(' ', style.font_size);
        }
        self.pending_space = false;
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
        if self.cursor_x + w > self.line_x + self.line_width
            && self.cursor_x > self.line_x + 0.5
        {
            self.finish_line_raw(floats);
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

    fn line_break(&mut self, floats: &[FloatBox]) {
        self.finish_line_raw(floats);
    }

    /// Finish the current line: apply text alignment, advance the cursor.
    fn finish_line(&mut self, floats: &[FloatBox], measurer: &dyn TextMeasurer) {
        let _ = measurer;
        self.finish_line_raw(floats);
    }

    fn finish_line_raw(&mut self, floats: &[FloatBox]) {
        if self.cursor_x > self.line_x + 0.5 || self.line_start < self.items.len() {
            // Apply alignment to this line's items.
            let line_width = self.cursor_x - self.line_x;
            let shift = match self.align {
                TextAlign::Center => (self.line_width - line_width) / 2.0,
                TextAlign::Right | TextAlign::Justify => self.line_width - line_width,
                TextAlign::Left => 0.0,
            };
            if shift > 0.0 {
                for item in &mut self.items[self.line_start..] {
                    match item {
                        InlineContent::Text { x, .. }
                        | InlineContent::Image { x, .. }
                        | InlineContent::Control { x, .. }
                        | InlineContent::Media { x, .. } => *x += shift,
                    }
                }
            }
            self.cursor_y += self.line_height;
        }
        self.cursor_x = self.line_x;
        self.line_height = 0.0;
        self.line_start = self.items.len();
        self.line_started = false;
        self.begin_line(floats);
    }
}

/// Resolve an element `src`/`href` against the document base URL.
fn resolve_src(src: &str, base_url: &Option<url::Url>) -> String {
    match base_url {
        Some(base) => base
            .join(src)
            .map(|u| u.to_string())
            .unwrap_or_else(|_| src.to_string()),
        None => src.to_string(),
    }
}

/// Intrinsic (content-box) size of a replaced element (`img`, `video`,
/// `audio`): explicit style size, else width/height attributes, else
/// the decoded image's size, else the element's default size. Aspect
/// ratio is preserved when only one dimension is given.
fn replaced_size(
    node: &Handle,
    style: &ComputedStyle,
    max_width: f32,
    ctx: &LayoutCtx,
) -> (f32, f32) {
    let tag = dom::tag_name(node).unwrap_or_default();
    let (def_w, def_h) = match tag.as_str() {
        "video" => (VIDEO_DEFAULT_WIDTH, VIDEO_DEFAULT_HEIGHT),
        "audio" => (AUDIO_DEFAULT_WIDTH, AUDIO_DEFAULT_HEIGHT),
        _ => (300.0, 150.0),
    };
    let attr_px = |name: &str| -> Option<f32> {
        dom::attr(node, name).and_then(|v| v.trim().parse::<f32>().ok())
    };
    let mut intrinsic: Option<(f32, f32)> = None;
    if tag == "img" {
        if let Some(src) = dom::attr(node, "src") {
            let url = resolve_src(&src, &ctx.base_url);
            if let Some(img) = ctx.images.get(&url) {
                intrinsic = Some((img.width as f32, img.height as f32));
            }
        }
    }
    let (mut w, mut h) = (
        style.width.resolve(max_width).unwrap_or(0.0),
        style.height.resolve(0.0).unwrap_or(0.0),
    );
    if w <= 0.0 {
        w = attr_px("width").unwrap_or(0.0);
    }
    if h <= 0.0 {
        h = attr_px("height").unwrap_or(0.0);
    }
    // Preserve aspect ratio when only one dimension is given.
    if let Some((iw, ih)) = intrinsic {
        if w > 0.0 && h <= 0.0 {
            h = w * ih / iw;
        } else if h > 0.0 && w <= 0.0 {
            w = h * iw / ih;
        }
    }
    if w <= 0.0 {
        w = intrinsic.map(|(iw, _)| iw).unwrap_or(def_w);
    }
    if h <= 0.0 {
        h = intrinsic.map(|(_, ih)| ih).unwrap_or(def_h);
    }
    (w, h)
}

// ---------------------------------------------------------------------------
// Intrinsic (max-content) measurement.
// ---------------------------------------------------------------------------

/// Measure the max-content (unwrapped) border-box size of a node.
/// Used for `flex-basis: auto`, absolute shrink-to-fit, and grid `auto`
/// tracks. Approximate where the full spec would need a second layout
/// pass, but correct for the common cases (text, images, nested blocks).
fn measure_max_content(
    node: &Handle,
    parent_style: &ComputedStyle,
    ctx: &mut LayoutCtx,
    link: Option<String>,
) -> (f32, f32) {
    if dom::is_text(node) {
        let text = dom::text_content(node);
        let w: f32 = text
            .chars()
            .map(|c| ctx.measurer.char_width(c, parent_style.font_size))
            .sum();
        return (w, ctx.measurer.line_height(parent_style.font_size));
    }
    if !dom::is_element(node) {
        return (0.0, 0.0);
    }
    let style = compute_style(node, parent_style, &ctx.style);
    if style.display == Display::None {
        return (0.0, 0.0);
    }
    let tag = dom::tag_name(node).unwrap_or_default();
    let pad_h = resolve_len(style.padding[3], 0.0) + resolve_len(style.padding[1], 0.0);
    let pad_v = resolve_len(style.padding[0], 0.0) + resolve_len(style.padding[2], 0.0);
    let border_h = style.border_width[3] + style.border_width[1];
    let border_v = style.border_width[0] + style.border_width[2];

    // Replaced elements: intrinsic size (same for min- and
    // max-content — they cannot wrap).
    if let Some(size) = replaced_content_size(node, &style, ctx) {
        return size;
    }

    // Explicit px size wins over content measurement.
    let explicit_w = match style.width {
        Length::Px(px) => Some(px),
        _ => None,
    };
    let explicit_h = match style.height {
        Length::Px(px) => Some(px),
        _ => None,
    };

    let mut max_w: f32 = 0.0;
    let mut height: f32 = 0.0;
    let mut inline_w: f32 = 0.0;
    let mut line_h: f32 = 0.0;
    let mut has_inline = false;
    let link = if tag == "a" {
        dom::attr(node, "href").or(link)
    } else {
        link
    };
    for child in dom::render_children(node) {
        if dom::is_text(&child) {
            let (w, h) = measure_max_content(&child, &style, ctx, link.clone());
            inline_w += w;
            line_h = line_h.max(h);
            has_inline = true;
            continue;
        }
        if !dom::is_element(&child) {
            continue;
        }
        let child_style = compute_style(&child, &style, &ctx.style);
        if child_style.display == Display::None {
            continue;
        }
        match child_style.display {
            Display::Inline => {
                let (w, h) = measure_max_content(&child, &style, ctx, link.clone());
                inline_w += w;
                line_h = line_h.max(h);
                has_inline = true;
            }
            _ => {
                // Block child: flush the inline run, then the block.
                if has_inline {
                    max_w = max_w.max(inline_w);
                    height += line_h;
                    inline_w = 0.0;
                    line_h = 0.0;
                    has_inline = false;
                }
                let (w, h) = measure_max_content(&child, &style, ctx, link.clone());
                let m = resolve_len(child_style.margin[3], 0.0)
                    + resolve_len(child_style.margin[1], 0.0);
                max_w = max_w.max(w + m);
                height += h
                    + resolve_len(child_style.margin[0], 0.0)
                    + resolve_len(child_style.margin[2], 0.0);
            }
        }
    }
    if has_inline {
        max_w = max_w.max(inline_w);
        height += line_h;
    }
    let w = explicit_w.unwrap_or(max_w) + pad_h + border_h;
    let h = explicit_h.unwrap_or(height) + pad_v + border_v;
    (w, h)
}

/// Border-box max-content (= min-content, these cannot wrap) size of a
/// replaced element, or `None` when the tag is not a replaced element.
fn replaced_content_size(
    node: &Handle,
    style: &ComputedStyle,
    ctx: &mut LayoutCtx,
) -> Option<(f32, f32)> {
    let tag = dom::tag_name(node).unwrap_or_default();
    let pad_h = resolve_len(style.padding[3], 0.0) + resolve_len(style.padding[1], 0.0);
    let pad_v = resolve_len(style.padding[0], 0.0) + resolve_len(style.padding[2], 0.0);
    let border_h = style.border_width[3] + style.border_width[1];
    let border_v = style.border_width[0] + style.border_width[2];
    match tag.as_str() {
        "img" | "video" | "audio" => {
            let (w, h) = replaced_size(node, style, 0.0, ctx);
            Some((w + pad_h + border_h, h + pad_v + border_v))
        }
        "input" | "button" => {
            let label = if tag == "button" {
                dom::text_content(node)
            } else {
                dom::attr(node, "value")
                    .or_else(|| dom::attr(node, "placeholder"))
                    .unwrap_or_default()
            };
            let tw: f32 = label
                .chars()
                .map(|c| ctx.measurer.char_width(c, style.font_size))
                .sum();
            Some((
                tw + 16.0 + pad_h + border_h,
                ctx.measurer.line_height(style.font_size) + 8.0 + pad_v + border_v,
            ))
        }
        _ => None,
    }
}

/// Measure the min-content (narrowest non-overflowing) border-box size
/// of a node: the widest single word (or replaced element) for inline
/// content, the widest child's min-content for blocks. Used by auto
/// table layout to clamp column widths.
fn measure_min_content(
    node: &Handle,
    parent_style: &ComputedStyle,
    ctx: &mut LayoutCtx,
    link: Option<String>,
) -> (f32, f32) {
    if dom::is_text(node) {
        let text = dom::text_content(node);
        let w: f32 = text
            .split_whitespace()
            .map(|word| {
                word.chars()
                    .map(|c| ctx.measurer.char_width(c, parent_style.font_size))
                    .sum::<f32>()
            })
            .fold(0.0f32, f32::max);
        return (w, ctx.measurer.line_height(parent_style.font_size));
    }
    if !dom::is_element(node) {
        return (0.0, 0.0);
    }
    let style = compute_style(node, parent_style, &ctx.style);
    if style.display == Display::None {
        return (0.0, 0.0);
    }
    let tag = dom::tag_name(node).unwrap_or_default();
    let pad_h = resolve_len(style.padding[3], 0.0) + resolve_len(style.padding[1], 0.0);
    let pad_v = resolve_len(style.padding[0], 0.0) + resolve_len(style.padding[2], 0.0);
    let border_h = style.border_width[3] + style.border_width[1];
    let border_v = style.border_width[0] + style.border_width[2];

    if let Some(size) = replaced_content_size(node, &style, ctx) {
        return size;
    }

    // Explicit px size wins over content measurement.
    let explicit_w = match style.width {
        Length::Px(px) => Some(px),
        _ => None,
    };
    let explicit_h = match style.height {
        Length::Px(px) => Some(px),
        _ => None,
    };

    // Inline content contributes its widest word (it wraps); block
    // children contribute their own min-content width.
    let mut max_w: f32 = 0.0;
    let mut height: f32 = 0.0;
    let mut inline_min: f32 = 0.0;
    let mut line_h: f32 = 0.0;
    let mut has_inline = false;
    let link = if tag == "a" {
        dom::attr(node, "href").or(link)
    } else {
        link
    };
    for child in dom::render_children(node) {
        if dom::is_text(&child) {
            let (w, h) = measure_min_content(&child, &style, ctx, link.clone());
            inline_min = inline_min.max(w);
            line_h = line_h.max(h);
            has_inline = true;
            continue;
        }
        if !dom::is_element(&child) {
            continue;
        }
        let child_style = compute_style(&child, &style, &ctx.style);
        if child_style.display == Display::None {
            continue;
        }
        match child_style.display {
            Display::Inline => {
                let (w, h) = measure_min_content(&child, &style, ctx, link.clone());
                inline_min = inline_min.max(w);
                line_h = line_h.max(h);
                has_inline = true;
            }
            _ => {
                // Block child: flush the inline run, then the block.
                if has_inline {
                    max_w = max_w.max(inline_min);
                    height += line_h;
                    inline_min = 0.0;
                    line_h = 0.0;
                    has_inline = false;
                }
                let (w, h) = measure_min_content(&child, &style, ctx, link.clone());
                let m = resolve_len(child_style.margin[3], 0.0)
                    + resolve_len(child_style.margin[1], 0.0);
                max_w = max_w.max(w + m);
                height += h
                    + resolve_len(child_style.margin[0], 0.0)
                    + resolve_len(child_style.margin[2], 0.0);
            }
        }
    }
    if has_inline {
        max_w = max_w.max(inline_min);
        height += line_h;
    }
    let w = explicit_w.unwrap_or(max_w) + pad_h + border_h;
    let h = explicit_h.unwrap_or(height) + pad_v + border_v;
    (w, h)
}

// ---------------------------------------------------------------------------
// Flexbox layout.
// ---------------------------------------------------------------------------

/// One flex item: an element, or an anonymous text run.
struct FlexItem {
    node: Option<Handle>,
    text: Option<String>,
    style: ComputedStyle,
    order: i32,
    /// Flex base size: border-box main size (before grow/shrink).
    base: f32,
    /// Resolved main size: border-box main size (after grow/shrink).
    main: f32,
    /// Main-axis margins (left+right for row, top+bottom for column).
    margin_main: f32,
    /// Cross-axis margins.
    margin_cross: f32,
    /// Minimum main size (min-width / min-height, px).
    min_main: f32,
    /// Laid-out box (filled in after the resolve step).
    box_ref: Option<BoxRef>,
}

impl FlexItem {
    fn outer_main(&self) -> f32 {
        self.main + self.margin_main
    }
}

/// Lay out a flex container's children. Returns the content height.
#[allow(clippy::too_many_arguments)]
fn layout_flex_children(
    node: &Handle,
    style: &ComputedStyle,
    content_x: f32,
    content_y: f32,
    content_width: f32,
    containing_height: Option<f32>,
    ctx: &mut LayoutCtx,
    link: Option<String>,
    bx: &BoxRef,
    abs_children: &mut Vec<(Handle, ComputedStyle)>,
) -> f32 {
    let is_row = matches!(
        style.flex_direction,
        FlexDirection::Row | FlexDirection::RowReverse
    );
    let reverse = matches!(
        style.flex_direction,
        FlexDirection::RowReverse | FlexDirection::ColumnReverse
    );
    let gap_main = if is_row {
        resolve_len(style.gap_column, content_width)
    } else {
        resolve_len(style.gap_row, content_width)
    };
    let gap_cross = if is_row {
        resolve_len(style.gap_row, content_width)
    } else {
        resolve_len(style.gap_column, content_width)
    };
    let container_main: Option<f32> = if is_row {
        Some(content_width)
    } else {
        content_height_for(style, containing_height)
    };
    let container_cross = if is_row {
        content_height_for(style, containing_height)
    } else {
        Some(content_width)
    };

    // Flex items establish block formatting contexts: floats from
    // outside must not intrude into items, and floats inside items
    // must not leak out.
    let saved_floats = std::mem::take(&mut ctx.floats);

    // Collect items.
    let mut items: Vec<FlexItem> = Vec::new();
    for child in dom::render_children(node) {
        if dom::is_text(&child) {
            let text = dom::text_content(&child);
            if text.trim().is_empty() {
                continue;
            }
            items.push(FlexItem {
                node: None,
                text: Some(text),
                style: style.clone(),
                order: 0,
                base: 0.0,
                main: 0.0,
                margin_main: 0.0,
                margin_cross: 0.0,
                min_main: 0.0,
                box_ref: None,
            });
            continue;
        }
        if !dom::is_element(&child) {
            continue;
        }
        let child_style = compute_style(&child, style, &ctx.style);
        if child_style.display == Display::None {
            continue;
        }
        if child_style.position == Position::Absolute
            || child_style.position == Position::Fixed
        {
            abs_children.push((child, child_style));
            continue;
        }
        items.push(FlexItem {
            node: Some(child),
            text: None,
            style: child_style,
            order: 0,
            base: 0.0,
            main: 0.0,
            margin_main: 0.0,
            margin_cross: 0.0,
            min_main: 0.0,
            box_ref: None,
        });
    }
    for item in &mut items {
        item.order = item.style.order;
    }
    items.sort_by_key(|i| i.order);
    if reverse {
        items.reverse();
    }

    // Flex base sizes.
    for item in &mut items {
        let s = &item.style;
        let (margin_main, margin_cross) = if is_row {
            (
                resolve_len(s.margin[3], content_width) + resolve_len(s.margin[1], content_width),
                resolve_len(s.margin[0], content_width) + resolve_len(s.margin[2], content_width),
            )
        } else {
            (
                resolve_len(s.margin[0], content_width) + resolve_len(s.margin[2], content_width),
                resolve_len(s.margin[3], content_width) + resolve_len(s.margin[1], content_width),
            )
        };
        item.margin_main = margin_main;
        item.margin_cross = margin_cross;
        let main_size_prop = if is_row { s.width } else { s.height };
        let min_prop = if is_row { s.min_width } else { s.min_height };
        let max_prop = if is_row { s.max_width } else { s.max_height };
        let container_main_f = container_main.unwrap_or(0.0);
        let base = match s.flex_basis.resolve(container_main_f) {
            Some(b) => b,
            None => match main_size_prop.resolve(container_main_f) {
                Some(v) => v,
                None => {
                    // Content size: max-content in the main axis.
                    if let Some(n) = &item.node {
                        let (mw, mh) = measure_max_content(n, style, ctx, link.clone());
                        if is_row {
                            mw
                        } else {
                            mh
                        }
                    } else {
                        // Anonymous text: unwrapped width / line height.
                        let text = item.text.clone().unwrap_or_default();
                        if is_row {
                            text.chars()
                                .map(|c| ctx.measurer.char_width(c, s.font_size))
                                .sum()
                        } else {
                            ctx.measurer.line_height(s.font_size)
                        }
                    }
                }
            },
        };
        // flex-basis / width are content-box sizes in the spec; our
        // measure returns border-box. Convert the explicit sizes to
        // border-box by adding padding+border.
        let pad_main = if is_row {
            resolve_len(s.padding[3], content_width) + resolve_len(s.padding[1], content_width)
        } else {
            resolve_len(s.padding[0], content_width) + resolve_len(s.padding[2], content_width)
        };
        let border_main = if is_row {
            s.border_width[3] + s.border_width[1]
        } else {
            s.border_width[0] + s.border_width[2]
        };
        let explicit = s.flex_basis != Length::Auto
            || main_size_prop != Length::Auto;
        let mut base = if explicit {
            base + pad_main + border_main
        } else {
            base
        };
        // min/max clamps (content-box sizes converted the same way).
        let to_border = |l: Length| -> Option<f32> {
            l.resolve(container_main_f).map(|v| v + pad_main + border_main)
        };
        item.min_main = to_border(min_prop).unwrap_or(0.0);
        if let Some(max) = to_border(max_prop) {
            base = base.min(max);
        }
        base = base.max(item.min_main);
        item.base = base;
        item.main = base;
    }

    // Break into lines (only when wrapping).
    let wrap = style.flex_wrap != FlexWrap::NoWrap;
    let mut lines: Vec<Vec<usize>> = Vec::new();
    {
        let mut cur: Vec<usize> = Vec::new();
        let mut cur_main = 0.0f32;
        for (idx, item) in items.iter().enumerate() {
            let need = item.base + item.margin_main + if cur.is_empty() { 0.0 } else { gap_main };
            if wrap
                && !cur.is_empty()
                && container_main.map(|c| cur_main + need > c).unwrap_or(false)
            {
                lines.push(std::mem::take(&mut cur));
                cur_main = 0.0;
            }
            if !cur.is_empty() {
                cur_main += gap_main;
            }
            cur_main += item.base + item.margin_main;
            cur.push(idx);
        }
        if !cur.is_empty() || lines.is_empty() {
            lines.push(cur);
        }
    }

    // Resolve flexible lengths + lay out each line.
    let child_containing_height = content_height_for(style, containing_height);
    let mut line_cross_sizes: Vec<f32> = Vec::new();
    let mut line_main_offsets: Vec<Vec<f32>> = Vec::new();
    for line in &lines {
        // Grow / shrink.
        let sum_base: f32 = line
            .iter()
            .map(|&i| items[i].base + items[i].margin_main)
            .sum();
        let gaps = gap_main * line.len().saturating_sub(1) as f32;
        let free = container_main.map(|c| c - sum_base - gaps).unwrap_or(0.0);
        if free > 0.0 {
            let total_grow: f32 = line.iter().map(|&i| items[i].style.flex_grow).sum();
            if total_grow > 0.0 {
                for &i in line {
                    let g = items[i].style.flex_grow;
                    if g > 0.0 {
                        items[i].main = items[i].base + free * g / total_grow;
                    }
                }
            }
        } else if free < 0.0 {
            let total_scaled: f32 = line
                .iter()
                .map(|&i| items[i].style.flex_shrink * items[i].base)
                .sum();
            if total_scaled > 0.0 {
                for &i in line {
                    let scaled = items[i].style.flex_shrink * items[i].base;
                    let mut m = items[i].base + free * scaled / total_scaled;
                    m = m.max(items[i].min_main);
                    items[i].main = m;
                }
            }
        }
        // Lay out items at their final main size.
        for &i in line {
            let item = &mut items[i];
            let s = &item.style;
            let pad_main = if is_row {
                resolve_len(s.padding[3], content_width) + resolve_len(s.padding[1], content_width)
            } else {
                resolve_len(s.padding[0], content_width) + resolve_len(s.padding[2], content_width)
            };
            let border_main = if is_row {
                s.border_width[3] + s.border_width[1]
            } else {
                s.border_width[0] + s.border_width[2]
            };
            let content_main = (item.main - pad_main - border_main).max(0.0);
            let b = match &item.node {
                Some(n) => {
                    if is_row {
                        layout_block_with_style(
                            n,
                            s.clone(),
                            0.0,
                            0.0,
                            content_main,
                            child_containing_height,
                            Some(content_main),
                            ctx,
                            link.clone(),
                        )
                    } else {
                        let b = layout_block_with_style(
                            n,
                            s.clone(),
                            0.0,
                            0.0,
                            content_width,
                            Some(content_main),
                            None,
                            ctx,
                            link.clone(),
                        );
                        // The flex main size (height) wins over the
                        // laid-out height.
                        b.borrow_mut().content_height = content_main;
                        b
                    }
                }
                None => {
                    let text = item.text.clone().unwrap_or_default();
                    if is_row {
                        layout_anonymous_text(&text, s, content_main, ctx)
                    } else {
                        let b = layout_anonymous_text(&text, s, content_width, ctx);
                        b.borrow_mut().content_height = content_main.max(b.borrow().content_height);
                        b
                    }
                }
            };
            item.box_ref = Some(b);
        }
        // Line cross size = max item outer cross size.
        let mut line_cross: f32 = 0.0;
        for &i in line {
            let item = &items[i];
            let b = item.box_ref.as_ref().unwrap().borrow();
            let (_, bb_h) = b.border_box_size();
            let (bb_w, _) = b.border_box_size();
            let cross = if is_row {
                bb_h + item.margin_cross
            } else {
                bb_w + item.margin_cross
            };
            line_cross = line_cross.max(cross);
        }
        line_cross_sizes.push(line_cross);

        // Justify along the main axis.
        let sum_main: f32 = line.iter().map(|&i| items[i].outer_main()).sum();
        let used = sum_main + gaps;
        let free_main = container_main.map(|c| (c - used).max(0.0)).unwrap_or(0.0);
        let n = line.len() as f32;
        let (mut offset, between) = match style.justify_content {
            JustifyContent::FlexStart => (0.0, gap_main),
            JustifyContent::FlexEnd => (free_main, gap_main),
            JustifyContent::Center => (free_main / 2.0, gap_main),
            JustifyContent::SpaceBetween => {
                if line.len() > 1 {
                    (0.0, gap_main + free_main / (n - 1.0))
                } else {
                    (0.0, gap_main)
                }
            }
            JustifyContent::SpaceAround => {
                let g = if n > 0.0 { free_main / n } else { 0.0 };
                (gap_main + g / 2.0, gap_main + g)
            }
            JustifyContent::SpaceEvenly => {
                let g = if n > 0.0 { free_main / (n + 1.0) } else { 0.0 };
                (gap_main + g, gap_main + g)
            }
        };
        let _ = between;
        let mut offsets = Vec::new();
        for &i in line {
            offsets.push(offset);
            offset += items[i].outer_main() + between;
        }
        line_main_offsets.push(offsets);
    }

    // Align-content: distribute lines along the cross axis when the
    // container has a definite cross size.
    let total_cross: f32 = line_cross_sizes.iter().sum::<f32>()
        + gap_cross * lines.len().saturating_sub(1) as f32;
    let extra_cross = container_cross.map(|c| (c - total_cross).max(0.0)).unwrap_or(0.0);
    let (mut cross_cursor, line_gap) = match style.align_content {
        AlignContent::FlexStart | AlignContent::Stretch => (0.0, gap_cross),
        AlignContent::FlexEnd => (extra_cross, gap_cross),
        AlignContent::Center => (extra_cross / 2.0, gap_cross),
        AlignContent::SpaceBetween => {
            if lines.len() > 1 {
                (0.0, gap_cross + extra_cross / (lines.len() - 1) as f32)
            } else {
                (0.0, gap_cross)
            }
        }
        AlignContent::SpaceAround => {
            let g = if !lines.is_empty() {
                extra_cross / lines.len() as f32
            } else {
                0.0
            };
            (gap_cross + g / 2.0, gap_cross + g)
        }
    };
    // `align-content: stretch` grows the lines to fill the container.
    let mut stretched_cross = line_cross_sizes.clone();
    if style.align_content == AlignContent::Stretch && extra_cross > 0.0 && !lines.is_empty() {
        let add = extra_cross / lines.len() as f32;
        for c in &mut stretched_cross {
            *c += add;
        }
    }

    // Position items.
    for (li, line) in lines.iter().enumerate() {
        let line_cross = stretched_cross[li];
        for (pos_in_line, &i) in line.iter().enumerate() {
            let item = &items[i];
            let b = item.box_ref.as_ref().unwrap();
            let (bb_w, bb_h) = b.borrow().border_box_size();
            let align = item
                .style
                .align_self
                .unwrap_or(style.align_items);
            let item_cross = if is_row { bb_h } else { bb_w };
            let cross_size = line_cross - item.margin_cross;
            // Stretch: extend the box to the line cross size.
            if align == AlignItems::Stretch {
                let mut bb = b.borrow_mut();
                if is_row {
                    let pad_v = resolve_len(bb.style.padding[0], content_width)
                        + resolve_len(bb.style.padding[2], content_width);
                    let border_v = bb.style.border_width[0] + bb.style.border_width[2];
                    bb.content_height = (cross_size - pad_v - border_v).max(bb.content_height);
                } else {
                    let pad_h = resolve_len(bb.style.padding[3], content_width)
                        + resolve_len(bb.style.padding[1], content_width);
                    let border_h = bb.style.border_width[3] + bb.style.border_width[1];
                    bb.content_width = (cross_size - pad_h - border_h).max(bb.content_width);
                }
            }
            let cross_offset = match align {
                AlignItems::FlexStart | AlignItems::Stretch | AlignItems::Baseline => 0.0,
                AlignItems::FlexEnd => (line_cross - item_cross - item.margin_cross).max(0.0),
                AlignItems::Center => {
                    ((line_cross - item_cross - item.margin_cross) / 2.0).max(0.0)
                }
            };
            let main_offset = line_main_offsets[li][pos_in_line];
            // main_offset is the margin-box origin; the box itself was
            // laid out at (0,0), so its border-box origin already sits
            // at (margin_left, margin_top) — translate to the margin-box
            // origin, not the border-box origin.
            let (dx, dy) = if is_row {
                (
                    content_x + main_offset,
                    content_y + cross_cursor + cross_offset,
                )
            } else {
                (
                    content_x + cross_cursor + cross_offset,
                    content_y + main_offset,
                )
            };
            translate_box(b, dx, dy);
            if let Some(n) = &item.node {
                let (bw, bh) = b.borrow().border_box_size();
                dom::set_layout_size(n, bw, bh);
            }
            bx.borrow_mut().children.push(b.clone());
        }
        cross_cursor += line_cross + line_gap;
    }

    let height = if is_row {
        line_cross_sizes.iter().sum::<f32>() + gap_cross * lines.len().saturating_sub(1) as f32
    } else {
        // Column: content height = the longest line's main size
        // (lines stack along the cross axis, not the main axis).
        let mut h = 0.0f32;
        for line in &lines {
            let mut line_main = 0.0f32;
            for (k, &i) in line.iter().enumerate() {
                if k > 0 {
                    line_main += gap_main;
                }
                line_main += items[i].outer_main();
            }
            h = h.max(line_main);
        }
        h
    };
    ctx.floats = saved_floats;
    height
}

/// Lay out a bare text run as an anonymous flex/grid item: a box with
/// no node, holding the wrapped text lines.
fn layout_anonymous_text(
    text: &str,
    style: &ComputedStyle,
    width: f32,
    ctx: &mut LayoutCtx,
) -> BoxRef {
    let bx = BoxRef::new(RefCell::new(LayoutBox {
        node: None,
        style: style.clone(),
        x: 0.0,
        y: 0.0,
        content_width: width,
        content_height: 0.0,
        margin: [0.0; 4],
        children: Vec::new(),
        inline_items: Vec::new(),
        link: None,
        fixed: false,
    }));
    let mut inliner = InlineLayout::new(0.0, 0.0, width, style, ctx);
    inliner.add_text(text, style, None, &[], ctx.measurer);
    inliner.finish_line(&[], ctx.measurer);
    let mut b = bx.borrow_mut();
    b.inline_items = inliner.items;
    b.content_height = inliner.cursor_y;
    drop(b);
    bx
}

// ---------------------------------------------------------------------------
// Grid layout.
// ---------------------------------------------------------------------------

/// Resolve grid track sizes against the container size.
/// `auto` tracks are sized from `auto_sizes` (measured content);
/// `fr` tracks share the remaining space.
fn resolve_tracks(
    tracks: &[TrackSize],
    container: f32,
    gaps: f32,
    auto_sizes: &[f32],
) -> Vec<f32> {
    let mut sizes = vec![0.0f32; tracks.len()];
    let mut used = gaps;
    let mut total_fr = 0.0f32;
    let mut auto_tracks: Vec<usize> = Vec::new();
    for (i, t) in tracks.iter().enumerate() {
        match t {
            TrackSize::Px(px) => {
                sizes[i] = *px;
                used += px;
            }
            TrackSize::Percent(p) => {
                sizes[i] = container * p / 100.0;
                used += sizes[i];
            }
            TrackSize::Fr(fr) => total_fr += fr,
            TrackSize::Auto | TrackSize::MinContent | TrackSize::MaxContent => {
                sizes[i] = auto_sizes.get(i).copied().unwrap_or(0.0).max(0.0);
                used += sizes[i];
                auto_tracks.push(i);
            }
        }
    }
    // Content-sized tracks must fit in the space that the fixed tracks
    // and gaps leave. A long paragraph has a huge max-content width, but
    // the grid may not use it to push the other tracks out of view.
    let auto_total: f32 = auto_tracks.iter().map(|&i| sizes[i]).sum();
    let space_for_auto = (container - (used - auto_total)).max(0.0);
    if auto_total > space_for_auto && auto_total > 0.0 {
        let scale = space_for_auto / auto_total;
        for &i in &auto_tracks {
            sizes[i] *= scale;
        }
        used = used - auto_total + auto_total * scale;
    }
    let remaining = (container - used).max(0.0);
    if total_fr > 0.0 {
        for (i, t) in tracks.iter().enumerate() {
            if let TrackSize::Fr(fr) = t {
                sizes[i] = remaining * fr / total_fr;
            }
        }
    } else if !auto_tracks.is_empty() {
        // `auto` tracks stretch to fill the container.
        let share = remaining / auto_tracks.len() as f32;
        for &i in &auto_tracks {
            sizes[i] += share;
        }
    }
    sizes
}

/// True when a `row_span` × `col_span` area at (row, col) is inside the
/// grid and does not touch an occupied cell.
fn grid_span_free(
    occupied: &[Vec<bool>],
    row: usize,
    col: usize,
    row_span: usize,
    col_span: usize,
    ncols: usize,
) -> bool {
    if col + col_span > ncols.max(1) {
        return false;
    }
    for dr in 0..row_span {
        for dc in 0..col_span {
            if occupied
                .get(row + dr)
                .and_then(|r| r.get(col + dc))
                .copied()
                .unwrap_or(false)
            {
                return false;
            }
        }
    }
    true
}

/// Mark a `row_span` × `col_span` area as occupied, growing the grid.
fn grid_mark(
    occupied: &mut Vec<Vec<bool>>,
    row: usize,
    col: usize,
    row_span: usize,
    col_span: usize,
    ncols: usize,
) {
    while occupied.len() < row + row_span {
        occupied.push(vec![false; ncols.max(1)]);
    }
    for dr in 0..row_span {
        let line = &mut occupied[row + dr];
        while line.len() < col + col_span {
            line.push(false);
        }
        for dc in 0..col_span {
            line[col + dc] = true;
        }
    }
}

/// Lay out a grid container's children. Returns the content height.
#[allow(clippy::too_many_arguments)]
fn layout_grid_children(
    node: &Handle,
    style: &ComputedStyle,
    content_x: f32,
    content_y: f32,
    content_width: f32,
    containing_height: Option<f32>,
    ctx: &mut LayoutCtx,
    link: Option<String>,
    bx: &BoxRef,
    abs_children: &mut Vec<(Handle, ComputedStyle)>,
) -> f32 {
    let gap_col = resolve_len(style.gap_column, content_width);
    let gap_row = resolve_len(style.gap_row, content_width);
    let definite_height = content_height_for(style, containing_height);

    // Grid items establish block formatting contexts, like flex items.
    let saved_floats = std::mem::take(&mut ctx.floats);

    // Collect items.
    struct GridItem {
        node: Option<Handle>,
        text: Option<String>,
        style: ComputedStyle,
        col_start: Option<i32>,
        col_end: Option<i32>,
        col_span: i32,
        row_start: Option<i32>,
        row_end: Option<i32>,
        row_span: i32,
        row: usize,
        col: usize,
        box_ref: Option<BoxRef>,
    }
    let mut items: Vec<GridItem> = Vec::new();
    for child in dom::render_children(node) {
        if dom::is_text(&child) {
            let text = dom::text_content(&child);
            if text.trim().is_empty() {
                continue;
            }
            items.push(GridItem {
                node: None,
                text: Some(text),
                style: style.clone(),
                col_start: None,
                col_end: None,
                col_span: 1,
                row_start: None,
                row_end: None,
                row_span: 1,
                row: 0,
                col: 0,
                box_ref: None,
            });
            continue;
        }
        if !dom::is_element(&child) {
            continue;
        }
        let child_style = compute_style(&child, style, &ctx.style);
        if child_style.display == Display::None {
            continue;
        }
        if child_style.position == Position::Absolute
            || child_style.position == Position::Fixed
        {
            abs_children.push((child, child_style));
            continue;
        }
        items.push(GridItem {
            node: Some(child),
            text: None,
            style: child_style,
            col_start: None,
            col_end: None,
            col_span: 1,
            row_start: None,
            row_end: None,
            row_span: 1,
            row: 0,
            col: 0,
            box_ref: None,
        });
    }
    for item in &mut items {
        let s = &item.style;
        item.col_start = s.grid_column_start;
        item.col_end = s.grid_column_end;
        item.col_span = s.grid_column_span.max(1);
        item.row_start = s.grid_row_start;
        item.row_end = s.grid_row_end;
        item.row_span = s.grid_row_span.max(1);
        if let (Some(s), Some(e)) = (item.col_start, item.col_end) {
            item.col_span = (e - s).max(1);
        }
        if let (Some(s), Some(e)) = (item.row_start, item.row_end) {
            item.row_span = (e - s).max(1);
        }
    }

    // Columns.
    let col_tracks = if style.grid_template_columns.is_empty() {
        vec![TrackSize::Auto]
    } else {
        style.grid_template_columns.clone()
    };
    let ncols = col_tracks.len();
    let nrows_template = style.grid_template_rows.len();

    // Grid lines count from 1. A negative line counts back from the end
    // of the explicit grid, so `-1` is its last line and `1 / -1` covers
    // every column.
    for item in &mut items {
        let resolve_line = |n: i32| -> i32 {
            if n < 0 {
                ncols as i32 + 2 + n
            } else {
                n
            }
        };
        item.col_start = item.col_start.map(resolve_line);
        item.col_end = item.col_end.map(resolve_line);
        if let (Some(s), Some(e)) = (item.col_start, item.col_end) {
            item.col_span = (e - s).max(1);
        }
    }

    // Placement (CSS Grid §8.5 row-major auto-placement).
    let mut occupied: Vec<Vec<bool>> = Vec::new();

    // Items with a definite row go first. They fill the grid but do not
    // move the cursor that the remaining items use.
    for item in items.iter_mut().filter(|i| i.row_start.is_some()) {
        let rs = item.row_span.max(1) as usize;
        let cs = item.col_span.clamp(1, ncols.max(1) as i32) as usize;
        let r = (item.row_start.unwrap() - 1).max(0) as usize;
        let start = match item.col_start {
            Some(v) => (v - 1).max(0) as usize,
            None => 0,
        };
        let mut c = start;
        let mut placed = false;
        for _ in 0..ncols.max(1) {
            if grid_span_free(&occupied, r, c, rs, cs, ncols) {
                placed = true;
                break;
            }
            c = (c + 1) % ncols.max(1);
        }
        if !placed {
            c = start;
        }
        grid_mark(&mut occupied, r, c, rs, cs, ncols);
        item.row = r;
        item.col = c;
    }

    // The rest: a cursor walks the grid. An item with a definite column
    // starts at that column (moving down a row if the cursor has already
    // passed it); everything else goes into the next free cell.
    let mut cursor = (0usize, 0usize);
    for item in items.iter_mut().filter(|i| i.row_start.is_none()) {
        let rs = item.row_span.max(1) as usize;
        let cs = item.col_span.clamp(1, ncols.max(1) as i32) as usize;
        if let Some(line) = item.col_start {
            let c = (line - 1).max(0) as usize;
            if c < cursor.1 {
                cursor.0 += 1;
            }
            cursor.1 = c;
            let mut r = cursor.0;
            while !grid_span_free(&occupied, r, c, rs, cs, ncols) {
                r += 1;
            }
            grid_mark(&mut occupied, r, c, rs, cs, ncols);
            item.row = r;
            item.col = c;
            cursor = (r, c + cs);
            if cursor.1 >= ncols.max(1) {
                cursor = (r + 1, 0);
            }
        } else {
            let (mut r, mut c) = cursor;
            loop {
                if c + cs > ncols.max(1) {
                    c = 0;
                    r += 1;
                    continue;
                }
                if grid_span_free(&occupied, r, c, rs, cs, ncols) {
                    break;
                }
                c += 1;
            }
            grid_mark(&mut occupied, r, c, rs, cs, ncols);
            item.row = r;
            item.col = c;
            cursor = (r, c + cs);
            if cursor.1 >= ncols.max(1) {
                cursor = (r + 1, 0);
            }
        }
    }
    let nrows = occupied.len().max(nrows_template).max(1);

    // Column widths: auto tracks measured from content.
    let mut auto_col = vec![0.0f32; ncols];
    for (i, t) in col_tracks.iter().enumerate() {
        if matches!(
            t,
            TrackSize::Auto | TrackSize::MinContent | TrackSize::MaxContent
        ) {
            let mut m = 0.0f32;
            for item in &items {
                if item.col == i {
                    let (mw, _) = if let Some(n) = &item.node {
                        measure_max_content(n, style, ctx, link.clone())
                    } else {
                        let text = item.text.clone().unwrap_or_default();
                        let w: f32 = text
                            .chars()
                            .map(|c| ctx.measurer.char_width(c, item.style.font_size))
                            .sum();
                        (w, 0.0)
                    };
                    m = m.max(mw / item.col_span as f32);
                }
            }
            auto_col[i] = m;
        }
    }
    let col_gaps = gap_col * ncols.saturating_sub(1) as f32;
    let col_widths = resolve_tracks(&col_tracks, content_width, col_gaps, &auto_col);


    // Lay out items at their cell widths (0,0) to learn their heights.
    let mut cell_x = vec![0.0f32; ncols];
    {
        let mut acc = 0.0f32;
        for (i, w) in col_widths.iter().enumerate() {
            cell_x[i] = acc;
            acc += w + gap_col;
        }
    }
    for item in &mut items {
        let span_w: f32 = (item.col..item.col + item.col_span as usize)
            .map(|c| col_widths.get(c).copied().unwrap_or(0.0))
            .sum::<f32>()
            + gap_col * (item.col_span as usize).saturating_sub(1) as f32;
        let s = &item.style;
        let pad_h = resolve_len(s.padding[3], span_w) + resolve_len(s.padding[1], span_w);
        let border_h = s.border_width[3] + s.border_width[1];
        let content_w = (span_w - pad_h - border_h).max(0.0);
        let b = match &item.node {
            Some(n) => layout_block_with_style(
                n,
                s.clone(),
                0.0,
                0.0,
                content_w,
                definite_height,
                Some(content_w),
                ctx,
                link.clone(),
            ),
            None => {
                let text = item.text.clone().unwrap_or_default();
                layout_anonymous_text(&text, s, content_w, ctx)
            }
        };
        item.box_ref = Some(b);
    }

    // Row heights.
    let mut row_heights = vec![0.0f32; nrows];
    for r in 0..nrows {
        if r < style.grid_template_rows.len() {
            match style.grid_template_rows[r] {
                TrackSize::Px(px) => row_heights[r] = px,
                TrackSize::Percent(p) => {
                    row_heights[r] = definite_height.map(|h| h * p / 100.0).unwrap_or(0.0)
                }
                TrackSize::Fr(_) => {
                    // fr rows need a definite container height; with an
                    // auto height they fall back to content sizing.
                    row_heights[r] = 0.0;
                }
                TrackSize::Auto | TrackSize::MinContent | TrackSize::MaxContent => {
                    row_heights[r] = 0.0; // measured below
                }
            }
        }
        // Measure content height for auto rows (and fr rows with no
        // definite container height).
        let needs_measure = r >= style.grid_template_rows.len()
            || matches!(
                style.grid_template_rows.get(r),
                Some(TrackSize::Auto)
                    | Some(TrackSize::MinContent)
                    | Some(TrackSize::MaxContent)
                    | Some(TrackSize::Fr(_))
            );
        if needs_measure {
            let mut m = 0.0f32;
            for item in &items {
                if item.row == r {
                    let b = item.box_ref.as_ref().unwrap().borrow();
                    let (_, bb_h) = b.border_box_size();
                    let span_h = bb_h / item.row_span as f32;
                    m = m.max(span_h);
                }
            }
            row_heights[r] = m;
        }
    }
    // fr rows share the remaining definite height.
    if let Some(def_h) = definite_height {
        let total_fr: f32 = style
            .grid_template_rows
            .iter()
            .filter_map(|t| match t {
                TrackSize::Fr(f) => Some(*f),
                _ => None,
            })
            .sum();
        if total_fr > 0.0 {
            let used: f32 = row_heights.iter().sum::<f32>()
                + gap_row * nrows.saturating_sub(1) as f32;
            let remaining = (def_h - used).max(0.0);
            for (r, t) in style.grid_template_rows.iter().enumerate() {
                if let TrackSize::Fr(f) = t {
                    row_heights[r] = remaining * f / total_fr;
                }
            }
        }
    }

    // Position items.
    let mut cell_y = vec![0.0f32; nrows];
    {
        let mut acc = 0.0f32;
        for (r, h) in row_heights.iter().enumerate() {
            cell_y[r] = acc;
            acc += h + gap_row;
        }
    }
    for item in &items {
        let b = item.box_ref.as_ref().unwrap();
        // cell_x / cell_y are the margin-box origins; the box was laid
        // out at (0,0) so its border-box origin already includes its
        // own margins.
        let dx = content_x + cell_x[item.col];
        let dy = content_y + cell_y[item.row];
        translate_box(b, dx, dy);
        if let Some(n) = &item.node {
            let (bw, bh) = b.borrow().border_box_size();
            dom::set_layout_size(n, bw, bh);
        }
        bx.borrow_mut().children.push(b.clone());
    }

    let total_h: f32 = row_heights.iter().sum::<f32>() + gap_row * nrows.saturating_sub(1) as f32;
    ctx.floats = saved_floats;
    total_h
}

// ---------------------------------------------------------------------------
// Table layout (CSS auto table layout).
// ---------------------------------------------------------------------------

/// The `colspan` of a cell (default 1).
fn cell_colspan(cell: &Handle) -> usize {
    dom::attr(cell, "colspan")
        .and_then(|v| v.trim().parse::<usize>().ok())
        .unwrap_or(1)
        .max(1)
}

/// The cells of one `<tr>`: direct children with `display: table-cell`.
fn cells_of_row(row: &Handle, table_style: &ComputedStyle, ctx: &LayoutCtx) -> Vec<Handle> {
    dom::render_children(row)
        .into_iter()
        .filter(|kid| {
            dom::is_element(kid)
                && compute_style(kid, table_style, &ctx.style).display == Display::TableCell
        })
        .collect()
}

/// The rows of a row group (`thead` / `tbody` / `tfoot`): each
/// `<tr>`'s cells, with a bare `<td>` counting as a one-cell row.
fn rows_of_group(
    group: &Handle,
    table_style: &ComputedStyle,
    ctx: &LayoutCtx,
) -> Vec<Vec<Handle>> {
    let mut out = Vec::new();
    for kid in dom::render_children(group) {
        if !dom::is_element(&kid) {
            continue;
        }
        let kid_style = compute_style(&kid, table_style, &ctx.style);
        match kid_style.display {
            Display::TableRow => out.push(cells_of_row(&kid, table_style, ctx)),
            Display::TableCell => out.push(vec![kid]),
            _ => {}
        }
    }
    out
}

/// Collect a table's caption and rows in visual order: header groups,
/// then direct rows, then body row groups, then footer groups.
/// (`<colgroup>` / `<col>` and stray content are ignored — column
/// widths come from the cells.)
fn collect_table_rows(
    node: &Handle,
    table_style: &ComputedStyle,
    ctx: &LayoutCtx,
) -> (Option<Handle>, Vec<Vec<Handle>>) {
    let mut caption = None;
    let mut header_rows: Vec<Vec<Handle>> = Vec::new();
    let mut direct_rows: Vec<Vec<Handle>> = Vec::new();
    let mut body_rows: Vec<Vec<Handle>> = Vec::new();
    let mut footer_rows: Vec<Vec<Handle>> = Vec::new();
    for kid in dom::render_children(node) {
        if !dom::is_element(&kid) {
            continue;
        }
        let kid_style = compute_style(&kid, table_style, &ctx.style);
        match kid_style.display {
            Display::TableCaption => {
                if caption.is_none() {
                    caption = Some(kid);
                }
            }
            Display::TableRow => direct_rows.push(cells_of_row(&kid, table_style, ctx)),
            Display::TableCell => direct_rows.push(vec![kid]),
            Display::TableHeaderGroup => {
                header_rows.extend(rows_of_group(&kid, table_style, ctx));
            }
            Display::TableRowGroup => {
                body_rows.extend(rows_of_group(&kid, table_style, ctx));
            }
            Display::TableFooterGroup => {
                footer_rows.extend(rows_of_group(&kid, table_style, ctx));
            }
            _ => {}
        }
    }
    let mut rows = Vec::new();
    rows.extend(header_rows);
    rows.extend(direct_rows);
    rows.extend(body_rows);
    rows.extend(footer_rows);
    (caption, rows)
}

/// Lay out a `<table>` (or `display: inline-table`) with the CSS auto
/// table layout algorithm. Returns the content height.
///
/// * The table's width is its style `width` when set, else it fills the
///   containing width (`width: auto` tables fill the available width in
///   this engine's block context).
/// * Column widths come from min/max-content measurement: columns with
///   an explicit width are honoured, the rest share the remaining space
///   proportional to max-content, clamped by min-content.
/// * Each cell lays out as a block container at its column x with the
///   column width; a row's height is its tallest cell. Cells are
///   top-aligned (`vertical-align` is not honoured).
/// * `colspan` is supported (the cell takes the sum of the spanned
///   column widths, grown if its min-content does not fit); `rowspan`
///   is not — the cell occupies one row.
/// * `border-spacing` / `border-collapse` are ignored.
///
/// `abs_children` is unused: absolutely-positioned descendants are
/// handled inside the cells' own layout.
#[allow(clippy::too_many_arguments)]
fn layout_table(
    node: &Handle,
    style: &ComputedStyle,
    content_x: f32,
    content_y: f32,
    content_width: f32,
    containing_height: Option<f32>,
    ctx: &mut LayoutCtx,
    link: Option<String>,
    bx: &BoxRef,
    _abs_children: &mut Vec<(Handle, ComputedStyle)>,
) -> f32 {
    let child_containing_height = content_height_for(style, containing_height);
    let (caption, rows) = collect_table_rows(node, style, ctx);

    // Column count: the widest row, counting colspans.
    let ncols = rows
        .iter()
        .map(|row| row.iter().map(cell_colspan).sum::<usize>())
        .max()
        .unwrap_or(0);
    if ncols == 0 {
        // No cells: only a caption (if any) contributes height.
        if let Some(cap) = &caption {
            let cap_box = layout_block(
                cap,
                style,
                content_x,
                content_y,
                content_width,
                child_containing_height,
                ctx,
                link,
            );
            let h = cap_box.borrow().total_height();
            bx.borrow_mut().children.push(cap_box);
            return h;
        }
        return 0.0;
    }

    // Per-column min/max-content widths (border-box) from single-column
    // cells, plus explicit widths, which fix the column.
    let mut col_min = vec![0.0f32; ncols];
    let mut col_max = vec![0.0f32; ncols];
    let mut col_fixed: Vec<Option<f32>> = vec![None; ncols];
    for row in &rows {
        let mut col = 0;
        for cell in row {
            if col >= ncols {
                break;
            }
            let span = cell_colspan(cell).min(ncols - col);
            if span == 1 {
                let (max_w, _) = measure_max_content(cell, style, ctx, link.clone());
                let (min_w, _) = measure_min_content(cell, style, ctx, link.clone());
                col_max[col] = col_max[col].max(max_w);
                col_min[col] = col_min[col].max(min_w);
                let cell_style = compute_style(cell, style, &ctx.style);
                if let Some(w) = cell_style.width.resolve(content_width) {
                    let pad_h = resolve_len(cell_style.padding[3], content_width)
                        + resolve_len(cell_style.padding[1], content_width);
                    let border_h = cell_style.border_width[3] + cell_style.border_width[1];
                    let bw = match cell_style.box_sizing {
                        crate::css::BoxSizing::BorderBox => w,
                        crate::css::BoxSizing::ContentBox => w + pad_h + border_h,
                    };
                    col_fixed[col] = Some(col_fixed[col].map_or(bw, |f: f32| f.max(bw)));
                }
            }
            col += span;
        }
    }

    // Distribute the table width across the columns.
    let mut col_widths = vec![0.0f32; ncols];
    let fixed_sum: f32 = col_fixed.iter().flatten().sum();
    let remaining = (content_width - fixed_sum).max(0.0);
    let flex_cols: Vec<usize> = (0..ncols).filter(|&i| col_fixed[i].is_none()).collect();
    if !flex_cols.is_empty() {
        let sum_min: f32 = flex_cols.iter().map(|&i| col_min[i]).sum();
        let sum_max: f32 = flex_cols.iter().map(|&i| col_max[i]).sum();
        let n = flex_cols.len() as f32;
        if sum_max <= remaining {
            // Everything fits at max-content; share the extra space
            // proportional to max-content (equally when all are zero).
            for &i in &flex_cols {
                let share = if sum_max > 0.0 {
                    col_max[i] / sum_max
                } else {
                    1.0 / n
                };
                col_widths[i] = col_max[i] + (remaining - sum_max) * share;
            }
        } else if sum_min <= remaining {
            // Between min and max: grow from min towards max.
            let extra = remaining - sum_min;
            let flex_room = (sum_max - sum_min).max(0.0);
            for &i in &flex_cols {
                let share = if flex_room > 0.0 {
                    (col_max[i] - col_min[i]) / flex_room
                } else {
                    1.0 / n
                };
                col_widths[i] = col_min[i] + extra * share;
            }
        } else {
            // Not even the min-content fits: columns overflow at min
            // width rather than shrinking below what content needs.
            for &i in &flex_cols {
                col_widths[i] = col_min[i];
            }
        }
    }
    for (i, fixed) in col_fixed.iter().enumerate() {
        if let Some(w) = fixed {
            col_widths[i] = *w;
        }
    }
    // Colspan cells must fit: grow their columns when the span is
    // narrower than the cell's min-content.
    for row in &rows {
        let mut col = 0;
        for cell in row {
            if col >= ncols {
                break;
            }
            let span = cell_colspan(cell).min(ncols - col);
            if span > 1 {
                let (min_w, _) = measure_min_content(cell, style, ctx, link.clone());
                let have: f32 = (col..col + span).map(|c| col_widths[c]).sum();
                if have < min_w {
                    let deficit = (min_w - have) / span as f32;
                    for c in col..col + span {
                        col_widths[c] += deficit;
                    }
                }
            }
            col += span;
        }
    }

    // Caption first, above the rows.
    let mut cursor_y = content_y;
    if let Some(cap) = &caption {
        let cap_box = layout_block(
            cap,
            style,
            content_x,
            cursor_y,
            content_width,
            child_containing_height,
            ctx,
            link.clone(),
        );
        let h = cap_box.borrow().total_height();
        cursor_y += h;
        bx.borrow_mut().children.push(cap_box);
    }

    let mut col_x = vec![0.0f32; ncols];
    {
        let mut acc = content_x;
        for (i, w) in col_widths.iter().enumerate() {
            col_x[i] = acc;
            acc += w;
        }
    }
    for row in &rows {
        let mut row_h = 0.0f32;
        let mut col = 0;
        let mut row_boxes: Vec<BoxRef> = Vec::new();
        for cell in row {
            if col >= ncols {
                break;
            }
            let span = cell_colspan(cell).min(ncols - col);
            let cell_w: f32 = (col..col + span).map(|c| col_widths[c]).sum();
            let cell_box = layout_block(
                cell,
                style,
                col_x[col],
                cursor_y,
                cell_w,
                child_containing_height,
                ctx,
                link.clone(),
            );
            let (_, bb_h) = cell_box.borrow().border_box_size();
            row_h = row_h.max(bb_h);
            row_boxes.push(cell_box);
            col += span;
        }
        for b in row_boxes {
            bx.borrow_mut().children.push(b);
        }
        cursor_y += row_h;
    }
    cursor_y - content_y
}

// ---------------------------------------------------------------------------
// Hit-testing.
// ---------------------------------------------------------------------------

/// Hit-test a point (document space) against the layout tree.
/// Returns the `href` of the link at that point, if any.
pub fn hit_test(root: &BoxRef, x: f32, y: f32) -> Option<String> {
    hit_test_node(root, x, y)
        .and_then(|node| dom::attr(&node, "href"))
        .or_else(|| {
            // Fall back to the link of the enclosing box.
            hit_test_link(root, x, y)
        })
}

fn hit_test_link(root: &BoxRef, x: f32, y: f32) -> Option<String> {
    let b = root.borrow();
    for child in b.children.iter().rev() {
        if let Some(href) = hit_test_link(child, x, y) {
            return Some(href);
        }
    }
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
            InlineContent::Media {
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
    if let Some(link) = &b.link {
        let (bw, bh) = b.border_box_size();
        if x >= b.x && x < b.x + bw && y >= b.y && y < b.y + bh {
            return Some(link.clone());
        }
    }
    None
}

/// Hit-test a point (document space) against the layout tree, returning
/// the deepest element node at that point (for click dispatch).
pub fn hit_test_node(root: &BoxRef, x: f32, y: f32) -> Option<Handle> {
    let b = root.borrow();
    // Children first (they paint above their parent).
    for child in b.children.iter().rev() {
        let cb = child.borrow();
        let (bw, bh) = cb.border_box_size();
        if x >= cb.x && x < cb.x + bw && y >= cb.y && y < cb.y + bh {
            if let Some(n) = hit_test_node(child, x, y) {
                return Some(n);
            }
            if let Some(n) = &cb.node {
                return Some(n.clone());
            }
        }
    }
    // Inline items: the enclosing box is the target.
    for item in &b.inline_items {
        let (ix, iy, iw, ih) = match item {
            InlineContent::Text {
                x,
                y,
                width,
                font_size,
                ..
            } => (*x, *y, *width, font_size * 1.2),
            InlineContent::Image {
                x,
                y,
                width,
                height,
                ..
            } => (*x, *y, *width, *height),
            InlineContent::Control {
                x,
                y,
                width,
                height,
                ..
            } => (*x, *y, *width, *height),
            InlineContent::Media {
                x,
                y,
                width,
                height,
                ..
            } => (*x, *y, *width, *height),
        };
        if x >= ix && x < ix + iw && y >= iy && y < iy + ih {
            return b.node.clone();
        }
    }
    // The box itself.
    let (bw, bh) = b.border_box_size();
    if x >= b.x && x < b.x + bw && y >= b.y && y < b.y + bh {
        return b.node.clone();
    }
    None
}
