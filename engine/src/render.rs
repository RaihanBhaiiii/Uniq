//! Rendering: paint the layout tree into an RGBA bitmap with tiny-skia.
//!
//! Software only — no GPU. Text is rasterized with `fontdue` (glyph
//! coverage bitmaps blitted by hand); backgrounds, borders, image
//! placeholders and form controls are filled rectangles via tiny-skia.
//!
//! `Pixmap` pixels are premultiplied RGBA; `encode_png()` un-premultiplies
//! on output, so PNG bytes are correct.

use tiny_skia::{Color, Paint, Pixmap, Rect, Transform};

use crate::css::Rgba;
use crate::layout::{BoxRef, InlineContent};

/// Paint the layout tree into a new pixmap of the viewport size.
/// `scroll_y` is the document-space offset of the viewport top.
pub fn render_to_pixmap(
    root: &BoxRef,
    viewport_width: u32,
    viewport_height: u32,
    scroll_y: f32,
    font: Option<&fontdue::Font>,
) -> Pixmap {
    let mut pixmap = Pixmap::new(viewport_width.max(1), viewport_height.max(1))
        .unwrap_or_else(|| Pixmap::new(1, 1).expect("1x1 pixmap"));
    pixmap.fill(Color::from_rgba8(255, 255, 255, 255));
    paint_box(root, &mut pixmap, scroll_y, font);
    pixmap
}

fn paint_box(b: &BoxRef, pixmap: &mut Pixmap, scroll_y: f32, font: Option<&fontdue::Font>) {
    let b = b.borrow();
    let style = &b.style;

    let bx = b.x;
    let by = b.y - scroll_y;
    let bw = b.content_width
        + style.padding[1]
        + style.padding[3]
        + style.border_width[1]
        + style.border_width[3];
    let bh = b.content_height
        + style.padding[0]
        + style.padding[2]
        + style.border_width[0]
        + style.border_width[2];

    // Background.
    if let Some(bg) = style.background {
        if bg.3 > 0 {
            fill_rect(pixmap, bx, by, bw, bh, bg);
        }
    }

    // Borders (four filled rects).
    let bw_t = style.border_width[0];
    let bw_r = style.border_width[1];
    let bw_b = style.border_width[2];
    let bw_l = style.border_width[3];
    if bw_t > 0.0 || bw_r > 0.0 || bw_b > 0.0 || bw_l > 0.0 {
        let c = style.border_color;
        if bw_t > 0.0 {
            fill_rect(pixmap, bx, by, bw, bw_t, c);
        }
        if bw_b > 0.0 {
            fill_rect(pixmap, bx, by + bh - bw_b, bw, bw_b, c);
        }
        if bw_l > 0.0 {
            fill_rect(pixmap, bx, by, bw_l, bh, c);
        }
        if bw_r > 0.0 {
            fill_rect(pixmap, bx + bw - bw_r, by, bw_r, bh, c);
        }
    }

    // Inline content.
    for item in &b.inline_items {
        match item {
            InlineContent::Text {
                text,
                x,
                y,
                color,
                font_size,
                ..
            } => {
                if let Some(f) = font {
                    draw_text(pixmap, f, text, *x, *y - scroll_y, *font_size, *color);
                }
            }
            InlineContent::Image {
                x,
                y,
                width,
                height,
                alt,
                ..
            } => {
                let ix = *x;
                let iy = *y - scroll_y;
                fill_rect(pixmap, ix, iy, *width, *height, Rgba(238, 238, 238, 255));
                fill_rect(pixmap, ix, iy, *width, 1.0, Rgba(180, 180, 180, 255));
                fill_rect(pixmap, ix, iy + height - 1.0, *width, 1.0, Rgba(180, 180, 180, 255));
                fill_rect(pixmap, ix, iy, 1.0, *height, Rgba(180, 180, 180, 255));
                fill_rect(pixmap, ix + width - 1.0, iy, 1.0, *height, Rgba(180, 180, 180, 255));
                if let Some(f) = font {
                    let label = if alt.is_empty() { "IMG" } else { alt.as_str() };
                    draw_text(pixmap, f, label, ix + 4.0, iy + 4.0, 10.0, Rgba(120, 120, 120, 255));
                }
            }
            InlineContent::Control {
                x,
                y,
                width,
                height,
                label,
                ..
            } => {
                let cx = *x;
                let cy = *y - scroll_y;
                fill_rect(pixmap, cx, cy, *width, *height, Rgba(255, 255, 255, 255));
                fill_rect(pixmap, cx, cy, *width, 1.0, Rgba(150, 150, 150, 255));
                fill_rect(pixmap, cx, cy + height - 1.0, *width, 1.0, Rgba(150, 150, 150, 255));
                fill_rect(pixmap, cx, cy, 1.0, *height, Rgba(150, 150, 150, 255));
                fill_rect(pixmap, cx + width - 1.0, cy, 1.0, *height, Rgba(150, 150, 150, 255));
                if let Some(f) = font {
                    draw_text(
                        pixmap,
                        f,
                        label,
                        cx + 4.0,
                        cy + (height - 12.0) / 2.0,
                        12.0,
                        Rgba(0, 0, 0, 255),
                    );
                }
            }
        }
    }

    for child in &b.children {
        paint_box(child, pixmap, scroll_y, font);
    }
}

/// Fill a rectangle with a solid color.
fn fill_rect(pixmap: &mut Pixmap, x: f32, y: f32, w: f32, h: f32, color: Rgba) {
    if w <= 0.0 || h <= 0.0 {
        return;
    }
    let Some(rect) = Rect::from_xywh(x, y, w, h) else {
        return;
    };
    let mut paint = Paint::default();
    paint.set_color_rgba8(color.0, color.1, color.2, color.3);
    pixmap.fill_rect(rect, &paint, Transform::identity(), None);
}

/// Draw a text run at (`x`, `y`) — `y` is the top of the line box.
/// The font's ascent puts the baseline at `y + ascent`.
fn draw_text(
    pixmap: &mut Pixmap,
    font: &fontdue::Font,
    text: &str,
    x: f32,
    y: f32,
    px: f32,
    color: Rgba,
) {
    let ascent = font
        .horizontal_line_metrics(px)
        .map(|m| m.ascent)
        .unwrap_or(px * 0.8);
    let baseline = y + ascent;
    let mut cursor_x = x;
    for ch in text.chars() {
        let (metrics, bitmap) = font.rasterize(ch, px);
        blit_glyph(pixmap, &bitmap, metrics.width, metrics.height, cursor_x + metrics.xmin as f32, baseline + metrics.ymin as f32, color);
        cursor_x += metrics.advance_width;
    }
}

/// Blit one glyph coverage bitmap (alpha 0–255 per pixel) onto the pixmap
/// with source-over compositing. Pixmap data is premultiplied RGBA.
fn blit_glyph(
    pixmap: &mut Pixmap,
    coverage: &[u8],
    gw: usize,
    gh: usize,
    gx: f32,
    gy: f32,
    color: Rgba,
) {
    if gw == 0 || gh == 0 {
        return;
    }
    let pw = pixmap.width() as i32;
    let ph = pixmap.height() as i32;
    let x0 = gx.round() as i32;
    let y0 = gy.round() as i32;
    let data = pixmap.data_mut();
    for row in 0..gh as i32 {
        let py = y0 + row;
        if py < 0 || py >= ph {
            continue;
        }
        for col in 0..gw as i32 {
            let px = x0 + col;
            if px < 0 || px >= pw {
                continue;
            }
            let cov = coverage[(row as usize) * gw + col as usize] as f32 / 255.0;
            if cov <= 0.0 {
                continue;
            }
            let sa = cov * (color.3 as f32 / 255.0);
            let inv = 1.0 - sa;
            let idx = ((py * pw + px) * 4) as usize;
            // Premultiplied source-over.
            data[idx] = (color.0 as f32 * sa + data[idx] as f32 * inv) as u8;
            data[idx + 1] = (color.1 as f32 * sa + data[idx + 1] as f32 * inv) as u8;
            data[idx + 2] = (color.2 as f32 * sa + data[idx + 2] as f32 * inv) as u8;
            data[idx + 3] = (255.0 * sa + data[idx + 3] as f32 * inv) as u8;
        }
    }
}
