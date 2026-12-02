//! v0.3 regression tests: selector matching with combinators.
//!
//! The matcher used to collect `selector.iter()`, but `SelectorIter`
//! stops at the first combinator, so every descendant/child/sibling
//! selector matched as if it were just its rightmost compound
//! (`#col div` matched `#col` itself). These tests pin the correct
//! behaviour.

use uniq_engine::css::{matches_selector, parse_selector_list};
use uniq_engine::dom;

fn doc() -> dom::Handle {
    dom::parse_html(
        b"<html><body><div id=\"outer\"><div id=\"col\"><div id=\"inner\">x</div><span id=\"sib\">y</span></div></div></body></html>",
    )
}

fn matches(sel: &str, id: &str) -> bool {
    let doc = doc();
    let list = parse_selector_list(sel).unwrap();
    assert_eq!(list.len(), 1);
    let node = dom::find_by_id(&doc, id).unwrap_or_else(|| panic!("{id} not found"));
    matches_selector(&list[0], &node)
}

#[test]
fn descendant_does_not_match_self() {
    assert!(!matches("#col div", "col"));
    assert!(matches("#col div", "inner"));
    assert!(!matches("#col div", "outer"));
    assert!(matches("#outer div", "col"));
    assert!(matches("#outer div", "inner"));
    assert!(matches("body div", "inner"));
    assert!(!matches("div span", "col"));
    assert!(matches("div span", "sib"));
}

#[test]
fn child_combinator_is_strict() {
    assert!(matches("#col > div", "inner"));
    assert!(!matches("#col > div", "col"));
    assert!(!matches("#outer > div", "inner")); // grandchild, not child
    assert!(matches("#outer > div", "col"));
    assert!(!matches("body > div", "inner"));
}

#[test]
fn sibling_combinators() {
    assert!(matches("div + span", "sib"));
    assert!(!matches("span + div", "sib"));
    assert!(matches("div ~ span", "sib"));
    assert!(!matches("#inner + span", "col"));
    assert!(matches("#inner + span", "sib"));
}

#[test]
fn compound_and_id_selectors_still_work() {
    assert!(matches("div#col", "col"));
    assert!(!matches("div#col", "inner"));
    assert!(matches("#inner", "inner"));
    assert!(!matches("span", "inner"));
    assert!(matches("div", "inner"));
}

#[test]
fn center_is_a_block_box() {
    // <center> was missing from the UA block list and computed to
    // inline, which flattened Hacker News' tables into body text.
    use uniq_engine::css::{compute_style, ComputedStyle, Display, StyleCtx};
    let doc = dom::parse_html(b"<html><body><center id=\"c\">x</center></body></html>");
    let node = dom::find_by_id(&doc, "c").unwrap();
    let ctx = StyleCtx { sheets: &[], viewport_width: 800.0, viewport_height: 600.0 };
    let style = compute_style(&node, &ComputedStyle::root(), &ctx);
    assert_eq!(style.display, Display::Block);
}
