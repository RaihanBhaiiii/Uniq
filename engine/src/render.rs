//! Rendering: paint the layout tree into an RGBA bitmap with tiny-skia.
//!
//! Software only — no GPU. Text is rasterized with `fontdue` (glyph
//! coverage bitmaps blitted by hand); backgrounds, borders, real decoded
//! images (scaled), image placeholders, form controls, and `<video>` /
//! `<audio>` player overlays are painted with tiny-skia.
//!
//! `Pixmap` pixels are premultiplied RGBA; `encode_png()` un-premultiplies
//! on output, so PNG bytes are correct.

use tiny_skia::{Color, FillRule, Paint, PathBuilder, Pixmap, PixmapPaint, Rect, Transform};

use crate::css::Rgba;
use crate::css::{ObjectFit, Overflow, Visibility};
use crate::layout::{BoxRef, InlineContent, MediaKind};
use crate::media::VideoFrame;

/// Paint the layout tree into a new pixmap of the viewport size.
/// `scroll_y` is the document-space offset of the viewport top.
/// `media_frame`, when given, is called with a `<video>` element's
/// resolved `src` and returns its current decoded frame, if any —
/// that is how real video frames get painted instead of the
/// placeholder.
pub fn render_to_pixmap(
    root: &BoxRef,
    viewport_width: u32,
    viewport_height: u32,
    scroll_y: f32,
    font: Option<&fontdue::Font>,
    media_frame: Option<&dyn Fn(&str) -> Option<VideoFrame>>,
) -> Pixmap {
    let mut pixmap = Pixmap::new(viewport_width.max(1), viewport_height.max(1))
        .unwrap_or_else(|| Pixmap::new(1, 1).expect("1x1 pixmap"));
    pixmap.fill(Color::from_rgba8(255, 255, 255, 255));
    paint_box(root, &mut pixmap, scroll_y, font, false, media_frame);
    pixmap
}

fn paint_box(
    b: &BoxRef,
    pixmap: &mut Pixmap,
    scroll_y: f32,
    font: Option<&fontdue::Font>,
    parent_fixed: bool,
    media_frame: Option<&dyn Fn(&str) -> Option<VideoFrame>>,
) {
    let b = b.borrow();
    let style = &b.style;

    // Hidden subtrees paint nothing.
    if style.visibility == Visibility::Hidden || style.opacity <= 0.0 {
        return;
    }
    let fixed = b.fixed || parent_fixed;
    let scroll = if fixed { 0.0 } else { scroll_y };

    let bx = b.x;
    let by = b.y - scroll;
    let (bw, bh) = b.border_box_size();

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
                width,
                color,
                font_size,
                underline,
                ..
            } => {
                if let Some(f) = font {
                    draw_text(pixmap, f, text, *x, *y - scroll, *font_size, *color);
                    if *underline {
                        // Underline just below the baseline.
                        fill_rect(
                            pixmap,
                            *x,
                            *y - scroll + font_size * 1.05,
                            *width,
                            1.0,
                            *color,
                        );
                    }
                }
            }
            InlineContent::Image {
                x,
                y,
                width,
                height,
                alt,
                image,
                fit,
                ..
            } => {
                let ix = *x;
                let iy = *y - scroll;
                match image {
                    Some(img) => {
                        draw_image(pixmap, img, ix, iy, *width, *height, *fit);
                    }
                    None => {
                        fill_rect(pixmap, ix, iy, *width, *height, Rgba(238, 238, 238, 255));
                        fill_rect(pixmap, ix, iy, *width, 1.0, Rgba(180, 180, 180, 255));
                        fill_rect(
                            pixmap,
                            ix,
                            iy + height - 1.0,
                            *width,
                            1.0,
                            Rgba(180, 180, 180, 255),
                        );
                        fill_rect(pixmap, ix, iy, 1.0, *height, Rgba(180, 180, 180, 255));
                        fill_rect(
                            pixmap,
                            ix + width - 1.0,
                            iy,
                            1.0,
                            *height,
                            Rgba(180, 180, 180, 255),
                        );
                        if let Some(f) = font {
                            let label = if alt.is_empty() { "IMG" } else { alt.as_str() };
                            draw_text(
                                pixmap,
                                f,
                                label,
                                ix + 4.0,
                                iy + 4.0,
                                10.0,
                                Rgba(120, 120, 120, 255),
                            );
                        }
                    }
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
                let cy = *y - scroll;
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
            InlineContent::Media {
                x,
                y,
                width,
                height,
                kind,
                src,
                ..
            } => {
                let frame = match (kind, media_frame) {
                    (MediaKind::Video, Some(lookup)) => lookup(src),
                    _ => None,
                };
                draw_media(pixmap, *x, *y - scroll, *width, *height, *kind, frame, font);
            }
        }
    }

    for child in &b.children {
        paint_box(child, pixmap, scroll_y, font, fixed, media_frame);
    }

    let _ = Overflow::Visible; // overflow clipping is not implemented yet
}

/// Draw a decoded image with bilinear filtering, honouring
/// `object-fit` (`fill`, `contain`, `cover`, `none`, `scale-down`).
/// `tiny-skia`'s `draw_pixmap` cannot scale, so the image is resampled
/// into a temporary pixmap at the target size first; uncovered parts of
/// the box keep what was painted under the image.
fn draw_image(
    pixmap: &mut Pixmap,
    image: &crate::images::DecodedImage,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    fit: ObjectFit,
) {
    let src = &image.pixmap;
    let sw = src.width() as f32;
    let sh = src.height() as f32;
    if sw <= 0.0 || sh <= 0.0 {
        return;
    }
    let tw = width.round().max(1.0) as u32;
    let th = height.round().max(1.0) as u32;
    // (source crop in px, destination size in px, destination offset)
    let (sx, sy, cw, ch, dw, dh, dx, dy) = match fit {
        ObjectFit::Fill => (0.0, 0.0, sw, sh, tw, th, 0.0, 0.0),
        ObjectFit::Contain | ObjectFit::ScaleDown => {
            let mut scale = (tw as f32 / sw).min(th as f32 / sh);
            if fit == ObjectFit::ScaleDown {
                scale = scale.min(1.0);
            }
            let dw = (sw * scale).round().max(1.0) as u32;
            let dh = (sh * scale).round().max(1.0) as u32;
            let dx = (tw as f32 - dw as f32) / 2.0;
            let dy = (th as f32 - dh as f32) / 2.0;
            (0.0, 0.0, sw, sh, dw, dh, dx, dy)
        }
        ObjectFit::Cover => {
            let scale = (tw as f32 / sw).max(th as f32 / sh);
            let cw = (tw as f32 / scale).min(sw);
            let ch = (th as f32 / scale).min(sh);
            (
                (sw - cw) / 2.0,
                (sh - ch) / 2.0,
                cw,
                ch,
                tw,
                th,
                0.0,
                0.0,
            )
        }
        ObjectFit::None => (
            0.0,
            0.0,
            sw,
            sh,
            sw as u32,
            sh as u32,
            (tw as f32 - sw) / 2.0,
            (th as f32 - sh) / 2.0,
        ),
    };
    let scaled = if sx == 0.0
        && sy == 0.0
        && cw as u32 == dw
        && ch as u32 == dh
        && src.width() == dw
        && src.height() == dh
    {
        src.clone()
    } else {
        resample_rect(src, sx, sy, cw, ch, dw, dh)
    };
    let paint = PixmapPaint::default();
    pixmap.draw_pixmap(
        (x + dx).round() as i32,
        (y + dy).round() as i32,
        scaled.as_ref(),
        &paint,
        Transform::identity(),
        None,
    );
}

/// Bilinear resample of a premultiplied-RGBA pixmap.
fn scale_pixmap(src: &Pixmap, tw: u32, th: u32) -> Pixmap {
    resample_rect(src, 0.0, 0.0, src.width() as f32, src.height() as f32, tw, th)
}

/// Bilinear resample of the source rectangle (`sx`, `sy`, `sw` × `sh`)
/// into an output pixmap of `tw` × `th`.
fn resample_rect(src: &Pixmap, sx: f32, sy: f32, sw: f32, sh: f32, tw: u32, th: u32) -> Pixmap {
    let iw = src.width();
    let ih = src.height();
    let mut out = Pixmap::new(tw, th).unwrap_or_else(|| Pixmap::new(1, 1).unwrap());
    let src_data = src.data();
    let out_data = out.data_mut();
    for oy in 0..th {
        let sy = sy + (oy as f32 + 0.5) * sh / th as f32 - 0.5;
        let y0 = (sy.floor().max(0.0) as u32).min(ih.saturating_sub(1));
        let y1 = (y0 + 1).min(ih - 1);
        let fy = (sy - y0 as f32).clamp(0.0, 1.0);
        for ox in 0..tw {
            let sx = sx + (ox as f32 + 0.5) * sw / tw as f32 - 0.5;
            let sx = sx.max(0.0);
            let x0 = (sx.floor() as u32).min(iw.saturating_sub(1));
            let x1 = (x0 + 1).min(iw - 1);
            let fx = (sx - x0 as f32).clamp(0.0, 1.0);
            let idx = |x: u32, y: u32| -> usize { ((y * iw + x) * 4) as usize };
            let oidx = ((oy * tw + ox) * 4) as usize;
            for ch in 0..4 {
                let p00 = src_data[idx(x0, y0) + ch] as f32;
                let p10 = src_data[idx(x1, y0) + ch] as f32;
                let p01 = src_data[idx(x0, y1) + ch] as f32;
                let p11 = src_data[idx(x1, y1) + ch] as f32;
                let v = p00 * (1.0 - fx) * (1.0 - fy)
                    + p10 * fx * (1.0 - fy)
                    + p01 * (1.0 - fx) * fy
                    + p11 * fx * fy;
                out_data[oidx + ch] = v.round() as u8;
            }
        }
    }
    out
}

/// Draw a `<video>` / `<audio>` element. When a decoded video `frame`
/// is available it is painted, scaled to the element box (that is how
/// real playback shows up); otherwise the honest placeholder is drawn
/// (dark box + play triangle, no fake frame).
fn draw_media(
    pixmap: &mut Pixmap,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    kind: MediaKind,
    frame: Option<VideoFrame>,
    font: Option<&fontdue::Font>,
) {
    if let (MediaKind::Video, Some(frame)) = (kind, frame) {
        if frame.width > 0 && frame.height > 0 && !frame.rgba.is_empty() {
            let src_size =
                tiny_skia::IntSize::from_wh(frame.width, frame.height);
            if let Some(size) = src_size {
                if let Some(src) = Pixmap::from_vec(frame.rgba, size) {
                    let tw = width.round().max(1.0) as u32;
                    let th = height.round().max(1.0) as u32;
                    let scaled = if src.width() == tw && src.height() == th {
                        src
                    } else {
                        scale_pixmap(&src, tw, th)
                    };
                    let paint = PixmapPaint::default();
                    pixmap.draw_pixmap(
                        x.round() as i32,
                        y.round() as i32,
                        scaled.as_ref(),
                        &paint,
                        Transform::identity(),
                        None,
                    );
                    return;
                }
            }
        }
    }
    match kind {
        MediaKind::Video => {
            fill_rect(pixmap, x, y, width, height, Rgba(0, 0, 0, 255));
            // Play triangle in the middle.
            let cx = x + width / 2.0;
            let cy = y + height / 2.0;
            let s = (width.min(height) * 0.2).max(8.0);
            let mut pb = PathBuilder::new();
            pb.move_to(cx - s * 0.6, cy - s);
            pb.line_to(cx - s * 0.6, cy + s);
            pb.line_to(cx + s, cy);
            pb.close();
            if let Some(path) = pb.finish() {
                let mut paint = Paint::default();
                paint.set_color_rgba8(255, 255, 255, 255);
                paint.anti_alias = true;
                pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
            }
            if let Some(f) = font {
                draw_text(
                    pixmap,
                    f,
                    "VIDEO",
                    x + 6.0,
                    y + height - 18.0,
                    11.0,
                    Rgba(200, 200, 200, 255),
                );
            }
        }
        MediaKind::Audio => {
            fill_rect(pixmap, x, y, width, height, Rgba(240, 240, 240, 255));
            fill_rect(pixmap, x, y, width, 1.0, Rgba(180, 180, 180, 255));
            fill_rect(pixmap, x, y + height - 1.0, width, 1.0, Rgba(180, 180, 180, 255));
            // Play triangle at the left.
            let cx = x + 14.0;
            let cy = y + height / 2.0;
            let s = 6.0;
            let mut pb = PathBuilder::new();
            pb.move_to(cx - s * 0.6, cy - s);
            pb.line_to(cx - s * 0.6, cy + s);
            pb.line_to(cx + s, cy);
            pb.close();
            if let Some(path) = pb.finish() {
                let mut paint = Paint::default();
                paint.set_color_rgba8(60, 60, 60, 255);
                paint.anti_alias = true;
                pixmap.fill_path(&path, &paint, FillRule::Winding, Transform::identity(), None);
            }
            if let Some(f) = font {
                draw_text(
                    pixmap,
                    f,
                    "AUDIO — no decoder in this engine",
                    x + 28.0,
                    y + (height - 12.0) / 2.0,
                    11.0,
                    Rgba(90, 90, 90, 255),
                );
            }
        }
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
