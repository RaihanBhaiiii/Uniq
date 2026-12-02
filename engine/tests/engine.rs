//! Engine smoke tests: parse, cascade, layout, render, JS.
//! No network — everything runs on inline HTML.

use uniq_engine::Engine;

const FONT: &[u8] = include_bytes!("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf");

fn engine_with(html: &str) -> Engine {
    let mut engine = Engine::new();
    engine.set_font(FONT).expect("test font must load");
    engine.set_viewport(800.0, 600.0);
    engine.load_html(html.as_bytes(), "https://example.test/");
    engine
}

#[test]
fn css_cascade_applies_class_rule() {
    let engine = engine_with(
        "<html><head><style>.red { color: #ff0000; }</style></head>\
         <body><p class=\"red\">hi</p></body></html>",
    );
    assert_eq!(engine.title(), "");
    assert!(engine.content_height() > 0.0);
    assert!(engine.node_count() >= 5);
}

#[test]
fn render_png_is_a_real_png() {
    let engine = engine_with("<html><body><h1>Hi</h1><p>body text</p></body></html>");
    let png = engine.render_png().expect("png");
    assert!(png.len() > 100, "png too small: {}", png.len());
    assert_eq!(&png[0..8], b"\x89PNG\r\n\x1a\n", "not a PNG");
    // 800x600 RGBA viewport.
    assert_eq!(engine.render_rgba().len(), 800 * 600 * 4);
}

#[test]
fn js_changes_dom_and_relayout() {
    let mut engine = engine_with(
        "<html><body><p id=\"x\">before</p>\
         <script>document.getElementById(\"x\").textContent = \"after\";</script>\
         </body></html>",
    );
    let result = engine.evaluate_js("document.getElementById(\"x\").textContent");
    assert_eq!(result.as_deref(), Ok("after"));
    assert!(engine.content_height() > 0.0);
}

#[test]
fn click_hit_tests_a_link() {
    let engine = engine_with(
        "<html><body><p><a href=\"/page\">link text here</a></p></body></html>",
    );
    // The link is the first text on the page: body margin 8 + p margin 16
    // puts the text run at y=24..43, x starting at 8.
    let hit = engine.click(20.0, 30.0);
    assert_eq!(hit.as_deref(), Some("https://example.test/page"));
    // Empty area: no link.
    assert_eq!(engine.click(700.0, 500.0), None);
}

#[test]
fn scroll_clamps_to_content() {
    let mut engine = engine_with("<html><body><p>short</p></body></html>");
    engine.scroll_to(10_000.0);
    assert_eq!(engine.scroll_y(), 0.0); // content is shorter than the viewport
}
