//! v0.4.0 tests: auto horizontal margins, HTML presentational
//! attributes (`bgcolor`, `width`, `align`) and image `object-fit`.

use uniq_engine::css::{ObjectFit, Rgba};
use uniq_engine::dom;
use uniq_engine::images::ImageCache;
use uniq_engine::layout::{layout_document, BoxRef, Estimator, InlineContent, LayoutTree};
use uniq_engine::render::render_to_pixmap;
use uniq_engine::Document;

/// A 2×2 PNG: red, green / blue, white.
const PNG: &[u8] = &[
    137, 80, 78, 71, 13, 10, 26, 10, 0, 0, 0, 13, 73, 72, 68, 82, 0, 0, 0, 2, 0, 0, 0, 2, 8, 2, 0,
    0, 0, 253, 212, 154, 115, 0, 0, 0, 18, 73, 68, 65, 84, 120, 156, 99, 248, 207, 192, 192, 0,
    194, 12, 255, 129, 0, 0, 31, 238, 5, 251, 11, 217, 104, 139, 0, 0, 0, 0, 73, 69, 78, 68, 174,
    66, 96, 130,
];

fn layout(html: &str, width: f32) -> LayoutTree {
    layout_with(html, width, &ImageCache::new())
}

fn layout_with(html: &str, width: f32, images: &ImageCache) -> LayoutTree {
    let doc = Document::parse(html.as_bytes());
    layout_document(
        &doc.root,
        &doc.sheets,
        width,
        600.0,
        &Estimator,
        images,
        Some(url::Url::parse("https://example.test/").unwrap()),
    )
}

fn find_box(root: &BoxRef, id: &str) -> Option<BoxRef> {
    let b = root.borrow();
    if let Some(n) = &b.node {
        if dom::attr(n, "id").as_deref() == Some(id) {
            return Some(root.clone());
        }
    }
    for child in &b.children {
        if let Some(found) = find_box(child, id) {
            return Some(found);
        }
    }
    None
}

fn approx(a: f32, b: f32) -> bool {
    (a - b).abs() < 1.0
}

// ---------------------------------------------------------------------------
// Auto horizontal margins.
// ---------------------------------------------------------------------------

#[test]
fn auto_margins_center_a_fixed_width_block() {
    let tree = layout(
        "<div id=\"d\" style=\"width:200px;margin:0 auto;height:10px\"></div>",
        400.0,
    );
    // Body has an 8px margin: the containing width is 384px.
    let d = find_box(&tree.root, "d").expect("block");
    assert!(
        approx(d.borrow().x, 8.0 + (384.0 - 200.0) / 2.0),
        "x = {}",
        d.borrow().x
    );
}

#[test]
fn margin_left_auto_pushes_the_box_right() {
    let tree = layout(
        "<div id=\"d\" style=\"width:100px;margin-left:auto;height:10px\"></div>",
        400.0,
    );
    let d = find_box(&tree.root, "d").expect("block");
    assert!(approx(d.borrow().x, 8.0 + 384.0 - 100.0), "x = {}", d.borrow().x);
}

// ---------------------------------------------------------------------------
// Presentational attributes.
// ---------------------------------------------------------------------------

#[test]
fn table_width_and_align_attributes_apply() {
    let tree = layout(
        "<table id=\"t\" width=\"200\" align=\"center\"><tr><td style=\"padding:0\">cell</td></tr></table>",
        400.0,
    );
    let t = find_box(&tree.root, "t").expect("table");
    let tb = t.borrow();
    assert!(approx(tb.content_width, 200.0), "table width = {}", tb.content_width);
    assert!(approx(tb.x, 8.0 + (384.0 - 200.0) / 2.0), "table x = {}", tb.x);
}

#[test]
fn center_element_centers_a_width_percent_table() {
    let tree = layout(
        "<center><table id=\"t\" width=\"50%\"><tr><td style=\"padding:0\">cell</td></tr></table></center>",
        400.0,
    );
    let t = find_box(&tree.root, "t").expect("table");
    let tb = t.borrow();
    assert!(approx(tb.content_width, 192.0), "table width = {}", tb.content_width);
    assert!(approx(tb.x, 8.0 + (384.0 - 192.0) / 2.0), "table x = {}", tb.x);
}

#[test]
fn bgcolor_attribute_sets_the_background() {
    let tree = layout(
        "<table><tr><td id=\"c\" bgcolor=\"#ff6600\">x</td></tr></table>",
        400.0,
    );
    let c = find_box(&tree.root, "c").expect("cell");
    assert_eq!(
        c.borrow().style.background,
        Some(Rgba(255, 102, 0, 255))
    );
}

#[test]
fn author_css_wins_over_presentational_attributes() {
    let tree = layout(
        "<style>td{background:#ffffff}</style><table><tr><td id=\"c\" bgcolor=\"#ff6600\">x</td></tr></table>",
        400.0,
    );
    let c = find_box(&tree.root, "c").expect("cell");
    assert_eq!(c.borrow().style.background, Some(Rgba::WHITE));
}

#[test]
fn cell_align_attribute_sets_text_alignment() {
    let tree = layout(
        "<table><tr><td id=\"c\" align=\"center\">x</td></tr></table>",
        400.0,
    );
    let c = find_box(&tree.root, "c").expect("cell");
    assert_eq!(
        c.borrow().style.text_align,
        uniq_engine::css::TextAlign::Center
    );
}

// ---------------------------------------------------------------------------
// Grid track sizing: `auto` tracks must fit inside the container, and
// they must not take the space that `fr` tracks need.
// ---------------------------------------------------------------------------

#[test]
fn grid_auto_track_stretches_to_fill_the_container() {
    let tree = layout(
        "<div style=\"display:grid;grid-template-columns:auto\"><div id=\"a\" style=\"height:10px\"></div></div>",
        400.0,
    );
    let a = find_box(&tree.root, "a").expect("item");
    let w = a.borrow().content_width;
    assert!(approx(w, 384.0), "auto track width = {}", w);
}

#[test]
fn grid_auto_track_does_not_grow_past_the_container() {
    let text = "word ".repeat(300);
    let tree = layout(
        &format!(
            "<div style=\"display:grid;grid-template-columns:auto\"><div id=\"a\">{}</div></div>",
            text
        ),
        400.0,
    );
    let a = find_box(&tree.root, "a").expect("item");
    let w = a.borrow().content_width;
    assert!(w <= 385.0, "auto track overflows the container: {}", w);
}

#[test]
fn grid_fr_tracks_keep_their_space_inside_an_auto_column() {
    let tree = layout(
        "<div style=\"display:grid;grid-template-columns:auto\">\
           <div id=\"inner\" style=\"display:grid;grid-template-columns:repeat(12,1fr);gap:8px\">\
             <div id=\"a\" style=\"grid-column:1/span 6;height:10px\"></div>\
             <div id=\"b\" style=\"grid-column:7/span 6;height:10px\"></div>\
           </div>\
         </div>",
        400.0,
    );
    let inner = find_box(&tree.root, "inner").expect("inner grid");
    let inner_w = inner.borrow().content_width;
    assert!(approx(inner_w, 384.0), "inner grid width = {}", inner_w);
    // 384 - 11 gaps of 8px = 296, so each of the 12 tracks is 24.67px;
    // a span of 6 tracks plus 5 gaps is 188px.
    let a = find_box(&tree.root, "a").expect("left item");
    let b = find_box(&tree.root, "b").expect("right item");
    let a_w = a.borrow().content_width;
    assert!(approx(a_w, 188.0), "left item width = {}", a_w);
    assert!(b.borrow().x - a.borrow().x > 180.0, "right item x = {}", b.borrow().x);
}

// ---------------------------------------------------------------------------
// Grid placement.
// ---------------------------------------------------------------------------

#[test]
fn grid_item_with_a_definite_row_does_not_push_others_to_the_next_row() {
    let tree = layout(
        "<div style=\"display:grid;grid-template-columns:repeat(4,1fr);width:400px\">\
           <div id=\"img\" style=\"grid-column:3/span 2;grid-row:1;height:100px\"></div>\
           <div id=\"text\" style=\"grid-column:1/span 2;height:20px\"></div>\
         </div>",
        400.0,
    );
    let text = find_box(&tree.root, "text").expect("text");
    let img = find_box(&tree.root, "img").expect("image");
    let (ty, iy) = (text.borrow().y, img.borrow().y);
    assert!(approx(ty, iy), "text y = {}, image y = {}", ty, iy);
}

#[test]
fn negative_grid_lines_count_back_from_the_end() {
    let tree = layout(
        "<div style=\"display:grid;grid-template-columns:repeat(4,1fr);width:400px\">\
           <div id=\"a\" style=\"grid-column:1/-1;height:10px\"></div>\
         </div>",
        400.0,
    );
    let a = find_box(&tree.root, "a").expect("item");
    let w = a.borrow().content_width;
    assert!(approx(w, 400.0), "item width = {}", w);
}

// ---------------------------------------------------------------------------
// object-fit.
// ---------------------------------------------------------------------------

fn image_item(tree: &LayoutTree) -> (ObjectFit, Option<BoxRef>) {
    fn walk(
        b: &BoxRef,
        out: &mut Option<(ObjectFit, Option<BoxRef>)>,
    ) {
        for item in &b.borrow().inline_items {
            if let InlineContent::Image { fit, .. } = item {
                *out = Some((*fit, Some(b.clone())));
            }
        }
        for child in &b.borrow().children {
            walk(child, out);
        }
    }
    let mut out = None;
    walk(&tree.root, &mut out);
    out.expect("an image item")
}

#[test]
fn object_fit_is_carried_from_style_to_the_image_item() {
    let tree = layout(
        "<img src=\"x.png\" width=\"40\" height=\"20\" style=\"object-fit:contain\">",
        400.0,
    );
    let (fit, _) = image_item(&tree);
    assert_eq!(fit, ObjectFit::Contain);
}

fn rgba_at(tree: &LayoutTree, x: u32, y: u32) -> (u8, u8, u8) {
    let pixmap = render_to_pixmap(&tree.root, 100, 100, 0.0, None, None);
    let idx = ((y * pixmap.width() + x) * 4) as usize;
    let data = pixmap.data();
    (data[idx], data[idx + 1], data[idx + 2])
}

#[test]
fn object_fit_contain_letterboxes_without_scaling_the_image_up() {
    let images = ImageCache::new();
    images.insert("https://example.test/x.png", PNG).unwrap();
    let tree = layout_with(
        "<img src=\"x.png\" width=\"40\" height=\"20\" style=\"object-fit:contain\">",
        400.0,
        &images,
    );
    // 2×2 source in a 40×20 box: 20×20 image centred at x = 8 + 10.
    assert_eq!(rgba_at(&tree, 12, 12), (255, 255, 255), "box left is uncovered");
    assert_eq!(rgba_at(&tree, 22, 12), (255, 0, 0), "top-left is red");
    // Sample inside the bottom quadrant (bilinear filtering blends at
    // the boundary between the two source rows, so avoid y = 18).
    assert_eq!(rgba_at(&tree, 22, 26), (0, 0, 255), "bottom-left is blue");
}

#[test]
fn object_fit_cover_crops_to_fill_the_box() {
    let images = ImageCache::new();
    images.insert("https://example.test/x.png", PNG).unwrap();
    let tree = layout_with(
        "<img src=\"x.png\" width=\"40\" height=\"20\" style=\"object-fit:cover\">",
        400.0,
        &images,
    );
    // Cover crops the 2×2 source to its top half (red | green). The
    // upper edge of the box samples the source row cleanly.
    let (r, g, b) = rgba_at(&tree, 12, 9);
    assert!(r > 200 && g < 40 && b < 40, "left is red, got {:?}", (r, g, b));
    let (r, g, b) = rgba_at(&tree, 44, 9);
    assert!(g > 200 && r < 40 && b < 40, "right is green, got {:?}", (r, g, b));
}
