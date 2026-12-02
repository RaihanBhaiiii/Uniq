//! v0.3.0 tests: CSS floats, real auto table layout, and Shadow DOM
//! rendering in layout — plus the resolved `<video>` `src` in
//! `InlineContent::Media`.

use uniq_engine::dom;
use uniq_engine::images::ImageCache;
use uniq_engine::layout::{layout_document, BoxRef, Estimator, InlineContent, LayoutTree};
use uniq_engine::Document;

const FONT: &[u8] = include_bytes!("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf");

fn layout(html: &str, width: f32) -> LayoutTree {
    let doc = Document::parse(html.as_bytes());
    let images = ImageCache::new();
    layout_document(
        &doc.root,
        &doc.sheets,
        width,
        600.0,
        &Estimator,
        &images,
        Some(url::Url::parse("https://example.test/").unwrap()),
    )
}

/// Find the laid-out box for the element with the given `id`, if any.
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

/// (x, y, width) of every text run in a box's own inline items.
fn text_runs(b: &BoxRef) -> Vec<(f32, f32, f32)> {
    b.borrow()
        .inline_items
        .iter()
        .filter_map(|it| match it {
            InlineContent::Text { x, y, width, .. } => Some((*x, *y, *width)),
            _ => None,
        })
        .collect()
}

fn approx(a: f32, b: f32) -> bool {
    (a - b).abs() < 1.0
}

/// (line y, leftmost x) for each distinct line in a run list.
fn line_starts(runs: &[(f32, f32, f32)]) -> Vec<(f32, f32)> {
    let mut lines: Vec<(f32, f32)> = Vec::new();
    for &(x, y, _) in runs {
        match lines.iter_mut().find(|(ly, _)| (*ly - y).abs() < 0.5) {
            Some((_, mx)) => *mx = mx.min(x),
            None => lines.push((y, x)),
        }
    }
    lines
}

// ---------------------------------------------------------------------------
// Floats.
// ---------------------------------------------------------------------------

#[test]
fn float_left_text_wraps_beside_it() {
    let words = "lorem ".repeat(30);
    let html = format!(
        "<html><head><style>#f{{float:left;width:100px;height:50px}} p{{margin:0}}</style></head>\
         <body><div id=\"f\"></div><p id=\"t\">{words}</p></body></html>"
    );
    let tree = layout(&html, 400.0);
    let float_box = find_box(&tree.root, "f").expect("float box");
    let fb = float_box.borrow();
    // Body has an 8px margin: the float sits at the content origin.
    assert!(approx(fb.x, 8.0), "float x = {}", fb.x);
    assert!(approx(fb.content_width, 100.0));
    assert!(approx(fb.content_height, 50.0));
    let float_bottom = fb.y + fb.content_height;
    let float_right = fb.x + fb.content_width;
    drop(fb);

    let p = find_box(&tree.root, "t").expect("paragraph box");
    let runs = text_runs(&p);
    assert!(!runs.is_empty(), "paragraph has text runs");
    // Lines overlapping the float vertically start right of it…
    let starts = line_starts(&runs);
    let beside: Vec<_> = starts.iter().filter(|(y, _)| *y < float_bottom).collect();
    // …and lines below the float start at the full-width origin.
    let below: Vec<_> = starts.iter().filter(|(y, _)| *y >= float_bottom).collect();
    assert!(!beside.is_empty(), "some lines sit beside the float");
    assert!(!below.is_empty(), "some lines sit below the float");
    for (_, x) in beside {
        assert!(
            *x >= float_right - 1.0,
            "line beside float starts at {x}, float ends at {float_right}"
        );
    }
    for (_, x) in below {
        assert!(approx(*x, 8.0), "line below float starts at {x}");
    }
}

#[test]
fn float_right_and_clear() {
    let html = "<html><head><style>\
         #r{float:right;width:80px;height:60px} \
         #c{clear:both;height:10px}</style></head>\
         <body><div id=\"r\"></div><div id=\"c\"></div></body></html>";
    let tree = layout(html, 400.0);
    let float_box = find_box(&tree.root, "r").expect("float box");
    let fb = float_box.borrow();
    // Right edge of the body content box is 8 + 384 = 392.
    assert!(approx(fb.x, 392.0 - 80.0), "float-right x = {}", fb.x);
    let float_bottom = fb.y + fb.content_height;
    drop(fb);
    let clear_box = find_box(&tree.root, "c").expect("clear box");
    let cb = clear_box.borrow();
    assert!(
        cb.y >= float_bottom - 0.5,
        "clear box y = {}, float bottom = {float_bottom}",
        cb.y
    );
}

#[test]
fn float_container_height_includes_float() {
    let html = "<html><body><div id=\"wrap\">\
         <div style=\"float:left;width:50px;height:80px\"></div>\
         </div></body></html>";
    let tree = layout(html, 400.0);
    let wrap = find_box(&tree.root, "wrap").expect("wrapper box");
    assert!(
        wrap.borrow().content_height >= 80.0,
        "wrapper height = {}",
        wrap.borrow().content_height
    );
}

#[test]
fn float_image_in_article() {
    // The common article case: a floated <img> inside a paragraph,
    // with the paragraph text wrapping around it.
    let words = "word ".repeat(30);
    let html = format!(
        "<html><head><style>p{{margin:0}}</style></head><body>\
         <p id=\"t\"><img src=\"x.png\" width=\"100\" height=\"40\" style=\"float:left\">\
         {words}</p></body></html>"
    );
    let tree = layout(&html, 400.0);
    let p = find_box(&tree.root, "t").expect("paragraph box");
    let runs = text_runs(&p);
    assert!(!runs.is_empty());
    // First lines sit right of the 100px-wide image (body margin 8).
    let beside: Vec<_> = runs.iter().filter(|(_, y, _)| *y < 48.0).collect();
    assert!(!beside.is_empty(), "text wraps beside the floated image");
    for (x, _, _) in beside {
        assert!(*x >= 107.0, "text beside image starts at {x}");
    }
}

// ---------------------------------------------------------------------------
// Tables.
// ---------------------------------------------------------------------------

#[test]
fn table_columns_line_up() {
    let html = "<html><head><style>td{padding:0}</style></head><body><table>\
         <tr><td id=\"a1\">aa</td><td id=\"b1\">bbbb</td><td id=\"c1\">cccccc</td></tr>\
         <tr><td id=\"a2\">aa</td><td id=\"b2\">bbbb</td><td id=\"c2\">cccccc</td></tr>\
         <tr><td id=\"a3\">aa</td><td id=\"b3\">bbbb</td><td id=\"c3\">cccccc</td></tr>\
         </table></body></html>";
    let tree = layout(html, 600.0);
    let get = |id: &str| {
        let b = find_box(&tree.root, id).unwrap_or_else(|| panic!("cell {id}"));
        let b = b.borrow();
        (b.x, b.content_width)
    };
    // Same column: same x and same width in every row.
    for (a, b) in [("a1", "a2"), ("a2", "a3"), ("b1", "b2"), ("c1", "c3")] {
        let (x1, w1) = get(a);
        let (x2, w2) = get(b);
        assert!(approx(x1, x2), "{a} x={x1} vs {b} x={x2}");
        assert!(approx(w1, w2), "{a} w={w1} vs {b} w={w2}");
    }
    // Columns are ordered left to right and sized by content.
    let (_, wa) = get("a1");
    let (xb, _) = get("b1");
    let (xc, wc) = get("c1");
    assert!(xb > get("a1").0, "second column is right of the first");
    assert!(xc > xb, "third column is right of the second");
    assert!(wc > wa, "long-content column is wider than the short one");
}

#[test]
fn table_column_sized_by_content() {
    let html = "<html><head><style>td{padding:0}</style></head><body><table>\
         <tr><td id=\"s1\">x</td><td id=\"l1\">word word word word word word word word</td></tr>\
         <tr><td id=\"s2\">x</td><td id=\"l2\">y</td></tr>\
         </table></body></html>";
    let tree = layout(html, 600.0);
    let width = |id: &str| find_box(&tree.root, id).unwrap().borrow().content_width;
    assert!(
        width("l1") > width("s1") * 5.0,
        "long column {} vs short column {}",
        width("l1"),
        width("s1")
    );
    // The long column lines up across rows too.
    let x = |id: &str| find_box(&tree.root, id).unwrap().borrow().x;
    assert!(approx(x("l1"), x("l2")));
    assert!(approx(width("l1"), width("l2")));
}

#[test]
fn table_colspan_spans_columns() {
    let html = "<html><head><style>td{padding:0}</style></head><body><table>\
         <tr><td id=\"p1\">aa</td><td id=\"p2\">bb</td></tr>\
         <tr><td id=\"span\" colspan=\"2\">cc</td></tr>\
         </table></body></html>";
    let tree = layout(html, 600.0);
    let get = |id: &str| {
        let b = find_box(&tree.root, id).unwrap_or_else(|| panic!("cell {id}"));
        let b = b.borrow();
        (b.x, b.content_width)
    };
    let (sx, sw) = get("span");
    let (x1, w1) = get("p1");
    let (_, w2) = get("p2");
    assert!(approx(sx, x1), "spanning cell starts at the first column");
    assert!(
        approx(sw, w1 + w2),
        "spanning cell width {sw} vs columns {w1} + {w2}"
    );
}

#[test]
fn table_with_thead_tbody_and_caption() {
    let html = "<html><head><style>td,th{padding:0}</style></head><body><table>\
         <caption id=\"cap\">Title</caption>\
         <thead><tr><th id=\"h1\">H1</th><th id=\"h2\">H2</th></tr></thead>\
         <tbody><tr><td id=\"d1\">aa</td><td id=\"d2\">bb</td></tr></tbody>\
         <tfoot><tr><td id=\"f1\">F1</td><td id=\"f2\">F2</td></tr></tfoot>\
         </table></body></html>";
    let tree = layout(html, 600.0);
    let y = |id: &str| find_box(&tree.root, id).unwrap().borrow().y;
    let x = |id: &str| find_box(&tree.root, id).unwrap().borrow().x;
    // Visual order: caption, header, body, footer.
    assert!(y("cap") < y("h1"), "caption is above the header");
    assert!(y("h1") < y("d1"), "header is above the body");
    assert!(y("d1") < y("f1"), "body is above the footer");
    // Columns line up between header, body and footer.
    assert!(approx(x("h1"), x("d1")));
    assert!(approx(x("d1"), x("f1")));
    assert!(approx(x("h2"), x("d2")));
}

// ---------------------------------------------------------------------------
// Shadow DOM.
// ---------------------------------------------------------------------------

#[test]
fn shadow_dom_renders_shadow_content() {
    let html = "<html><body><div id=\"host\">\
         <div id=\"light-child\" style=\"height:20px\">light</div>\
         </div></body></html>";
    let doc = Document::parse(html.as_bytes());
    let host = dom::all_elements(&doc.root)
        .into_iter()
        .find(|el| dom::attr(el, "id").as_deref() == Some("host"))
        .expect("host element");
    let shadow = dom::attach_shadow(&host, "open").expect("attach shadow root");
    let frag = dom::parse_fragment(
        "<div id=\"shadow-child\" style=\"height:20px\">shadow</div>",
    );
    for kid in frag {
        dom::insert_before_node(&shadow, kid, None);
    }
    let images = ImageCache::new();
    let tree = layout_document(
        &doc.root,
        &doc.sheets,
        400.0,
        600.0,
        &Estimator,
        &images,
        None,
    );
    assert!(
        find_box(&tree.root, "shadow-child").is_some(),
        "shadow content is laid out"
    );
    assert!(
        find_box(&tree.root, "light-child").is_none(),
        "light children are not laid out when a shadow root is attached"
    );
    let shadow_box = find_box(&tree.root, "shadow-child").unwrap();
    assert!(approx(shadow_box.borrow().content_height, 20.0));
}

// ---------------------------------------------------------------------------
// Media `src` resolution + Engine smoke test.
// ---------------------------------------------------------------------------

#[test]
fn media_src_is_resolved_to_absolute_url() {
    let html = "<html><body>\
         <video id=\"v\" src=\"clip.mp4\" width=\"320\" height=\"240\"></video>\
         </body></html>";
    let tree = layout(html, 400.0);
    let mut srcs = Vec::new();
    fn collect(b: &BoxRef, out: &mut Vec<String>) {
        let borrowed = b.borrow();
        for item in &borrowed.inline_items {
            if let InlineContent::Media { src, .. } = item {
                out.push(src.clone());
            }
        }
        for child in &borrowed.children {
            collect(child, out);
        }
    }
    collect(&tree.root, &mut srcs);
    assert_eq!(srcs, vec!["https://example.test/clip.mp4".to_string()]);
}

// ---------------------------------------------------------------------------
// Whitespace between inline elements.
// ---------------------------------------------------------------------------

#[test]
fn spaces_between_inline_elements_survive() {
    // Hacker News header: the space is a whitespace-only text node
    // between two links. It used to vanish, painting "Newsnew".
    let tree = layout(
        "<p id=\"p\"><a href=\"#\">News</a> <a href=\"#\">new</a> | <a href=\"#\">Past</a></p>",
        800.0,
    );
    let p = find_box(&tree.root, "p").unwrap();
    let runs = text_runs(&p);
    assert_eq!(runs.len(), 4, "runs: {runs:?}");
    for w in runs.windows(2) {
        let (x0, _, w0) = w[0];
        let (x1, _, _) = w[1];
        let gap = x1 - (x0 + w0);
        // Estimator space width is 0.6em = 9.6px at 16px.
        assert!(gap > 5.0, "runs must be separated by a space, gap={gap}");
    }
}

#[test]
fn trailing_space_inside_a_run_separates_the_next_element() {
    let tree = layout("<p id=\"p\">foo <b>bar</b> baz</p>", 800.0);
    let p = find_box(&tree.root, "p").unwrap();
    let runs = text_runs(&p);
    assert_eq!(runs.len(), 3, "runs: {runs:?}");
    for w in runs.windows(2) {
        let (x0, _, w0) = w[0];
        let (x1, _, _) = w[1];
        assert!(x1 - (x0 + w0) > 5.0, "runs: {runs:?}");
    }
}

#[test]
fn leading_space_at_line_start_collapses() {
    let tree = layout("<p id=\"p\"> <a href=\"#\">x</a></p>", 800.0);
    let p = find_box(&tree.root, "p").unwrap();
    let runs = text_runs(&p);
    assert_eq!(runs.len(), 1, "runs: {runs:?}");
    let px = p.borrow().x;
    assert!(approx(runs[0].0, px), "run x {} vs p x {px}", runs[0].0);
}

#[test]
fn inline_horizontal_margins_apply() {
    // Hacker News' `.hnname { margin-right: 5px }` is the only gap
    // between "Hacker News" and the "new" link.
    let tree = layout(
        "<p id=\"p\"><b style=\"margin-right: 5px\">News</b><a href=\"#\">new</a></p>",
        800.0,
    );
    let p = find_box(&tree.root, "p").unwrap();
    let runs = text_runs(&p);
    assert_eq!(runs.len(), 2, "runs: {runs:?}");
    let gap = runs[1].0 - (runs[0].0 + runs[0].2);
    assert!(gap > 4.0, "inline margin-right must separate the runs, gap={gap}");
}

#[test]
fn center_is_block_and_table_inside_it_lays_out_as_a_table() {
    // Hacker News wraps its tables in <center>. <center> was missing
    // from the UA block list, so it computed to inline and the whole
    // table flattened into the body's text flow.
    let tree = layout(
        "<center><table id=\"t\"><tr><td>one</td><td>two</td></tr></table></center>",
        800.0,
    );
    let table = find_box(&tree.root, "t").expect("table box must exist");
    assert_eq!(table.borrow().children.len(), 2, "two cells");
    let mut texts = Vec::new();
    all_run_texts(&tree.root, &mut texts);
    assert!(
        !texts.iter().any(|t| t.contains("onetwo")),
        "table text must not flatten into one run: {texts:?}"
    );
    assert!(texts.iter().any(|t| t == "one"));
    assert!(texts.iter().any(|t| t == "two"));
}

/// Every text run in the subtree, in layout order.
fn all_run_texts(b: &BoxRef, out: &mut Vec<String>) {
    for it in &b.borrow().inline_items {
        if let InlineContent::Text { text, .. } = it {
            out.push(text.clone());
        }
    }
    for c in &b.borrow().children {
        all_run_texts(c, out);
    }
}

#[test]
fn block_inside_inline_keeps_word_boundaries() {
    // A block nested in an inline element used to dump its whole
    // text_content as one run: "hello" + "world" became "helloworld".
    // (Outer <div>, not <p>: the HTML parser auto-closes <p> on <div>.)
    let tree = layout("<div id=\"d\"><span><div>hello</div> <div>world</div></span></div>", 800.0);
    let d = find_box(&tree.root, "d").unwrap();
    let mut texts = Vec::new();
    all_run_texts(&d, &mut texts);
    assert_eq!(texts, vec!["hello".to_string(), "world".to_string()]);
}

#[test]
fn engine_float_page_renders() {
    let words = "lorem ipsum dolor sit amet ".repeat(20);
    let html = format!(
        "<html><head><style>#f{{float:left;width:120px;height:90px}}</style></head>\
         <body><div id=\"f\"></div><p>{words}</p></body></html>"
    );
    let mut engine = uniq_engine::Engine::new();
    engine.set_font(FONT).expect("test font must load");
    engine.set_viewport(400.0, 600.0);
    engine.load_html(html.as_bytes(), "https://example.test/");
    assert!(engine.content_height() > 90.0);
    assert!(engine.render_png().is_some());
}
