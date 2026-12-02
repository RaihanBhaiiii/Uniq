//! Parse smoke test: the engine must build a DOM and find elements in it.

use uniq_engine::{dom, Document};

#[test]
fn parses_and_finds_elements() {
    let html = br#"<!doctype html><html><head><title>t</title>
        <style>p { color: red; }</style></head>
        <body><p id="hi">Hello</p><p>World</p></body></html>"#;
    let doc = Document::parse(html);
    assert!(doc.element_count() >= 6, "elements: {}", doc.element_count());
    assert_eq!(doc.sheets.len(), 1);
    let found = dom::find_by_id(&doc.root, "hi").expect("p#hi must exist");
    assert_eq!(dom::text_content(&found), "Hello");
    assert_eq!(dom::tag_name(&found).as_deref(), Some("p"));
}
