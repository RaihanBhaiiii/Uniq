//! CSS for the Uniq engine.
//!
//! The CSS parser itself is Servo's `cssparser` + `selectors` crates — we
//! do NOT write a CSS parser. What we write here is the glue: turning
//! parsed rules into cascaded computed styles for our DOM nodes, plus the
//! small value types (colors, lengths) the layout pass needs.
//!
//! Supported selectors: type, `#id`, `.class`, `[attr]`, `[attr=value]`
//! (and `~=`, `|=`, `^=`, `$=`, `*=`), descendant / child / sibling
//! combinators, comma groups, `:root`, `:empty`, `:not()`, `:is()`/`:where()`.
//! Pseudo-classes like `:hover` and pseudo-elements like `::before` are
//! rejected at parse time (the rule is skipped), because this engine has no
//! hover state and no generated content yet.

use std::borrow::Borrow;
use std::collections::hash_map::DefaultHasher;
use std::fmt;
use std::hash::{Hash, Hasher};

use cssparser::{
    AtRuleParser, BasicParseErrorKind, CowRcStr, DeclarationParser, ParseError, Parser, ParserState,
    QualifiedRuleParser, RuleBodyItemParser, RuleBodyParser, StyleSheetParser, ToCss, Token,
};
use precomputed_hash::PrecomputedHash;
use selectors::attr::{AttrSelectorOperator, ParsedCaseSensitivity};
use selectors::parser::{
    Combinator, Component, ParseRelative, Parser as SelectorParserTrait, Selector, SelectorImpl,
    SelectorList, SelectorParseErrorKind,
};
use selectors::parser::{NonTSPseudoClass, PseudoElement};

use crate::dom::{self, Handle};

// ---------------------------------------------------------------------------
// Selector machinery: the `selectors` crate needs a concrete `SelectorImpl`.
// We keep it minimal: plain strings for names, no pseudo-classes/elements.
// ---------------------------------------------------------------------------

/// A string atom used for selector names/values. Mirrors the `DummyAtom`
/// pattern the `selectors` crate itself documents for embedders.
#[derive(Clone, Debug, Default, Eq, Hash, PartialEq)]
pub struct Atom(pub String);

impl Atom {
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl From<&str> for Atom {
    fn from(s: &str) -> Self {
        Atom(s.to_string())
    }
}

impl From<String> for Atom {
    fn from(s: String) -> Self {
        Atom(s)
    }
}

impl Borrow<str> for Atom {
    fn borrow(&self) -> &str {
        &self.0
    }
}

impl std::ops::Deref for Atom {
    type Target = str;
    fn deref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for Atom {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl ToCss for Atom {
    fn to_css<W: fmt::Write>(&self, dest: &mut W) -> fmt::Result {
        dest.write_str(&self.0)
    }
}

impl PrecomputedHash for Atom {
    fn precomputed_hash(&self) -> u32 {
        let mut hasher = DefaultHasher::new();
        self.0.hash(&mut hasher);
        hasher.finish() as u32
    }
}

/// Our `SelectorImpl`: string atoms everywhere, no pseudo support.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UniqSelectorImpl;

/// A pseudo-class type we never produce (the parser rejects them).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoPseudoClass;

impl NonTSPseudoClass for NoPseudoClass {
    fn is_active_or_hover(&self) -> bool {
        false
    }
    fn is_user_action_state(&self) -> bool {
        false
    }
}

impl ToCss for NoPseudoClass {
    fn to_css<W: fmt::Write>(&self, dest: &mut W) -> fmt::Result {
        dest.write_str(":unsupported")
    }
}

/// A pseudo-element type we never produce.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NoPseudoElement;

impl PseudoElement for NoPseudoElement {}

impl ToCss for NoPseudoElement {
    fn to_css<W: fmt::Write>(&self, dest: &mut W) -> fmt::Result {
        dest.write_str("::unsupported")
    }
}

impl SelectorImpl for UniqSelectorImpl {
    type ExtraMatchingData<'a> = ();
    type AttrValue = Atom;
    type Identifier = Atom;
    type LocalName = Atom;
    type NamespaceUrl = Atom;
    type NamespacePrefix = Atom;
    type BorrowedNamespaceUrl = str;
    type BorrowedLocalName = str;
    type NonTSPseudoClass = NoPseudoClass;
    type PseudoElement = NoPseudoElement;
}

/// The selector parser. We keep every default: pseudo-classes and
/// pseudo-elements fail to parse, so rules using them are skipped.
pub struct UniqSelectorParser;

impl<'i> SelectorParserTrait<'i> for UniqSelectorParser {
    type Impl = UniqSelectorImpl;
    type Error = SelectorParseErrorKind;
}

/// Parse a selector list (`"div .foo, a#bar"`) with the real `selectors`
/// parser. Returns `None` if any selector in the list is invalid.
pub fn parse_selector_list(text: &str) -> Option<Vec<Selector<UniqSelectorImpl>>> {
    let mut parser = Parser::new(text);
    let list = SelectorList::parse(&UniqSelectorParser, &mut parser, ParseRelative::No).ok()?;
    Some(list.slice().to_vec())
}

// ---------------------------------------------------------------------------
// Selector matching: walk the parsed `Component`s right-to-left.
// ---------------------------------------------------------------------------

/// Does this (already parsed) selector match this element?
pub fn matches_selector(selector: &Selector<UniqSelectorImpl>, node: &Handle) -> bool {
    let comps: Vec<&Component<UniqSelectorImpl>> = selector.iter().collect();
    match_from(&comps, 0, node)
}

/// Match components starting at `idx` (match order: right-to-left).
fn match_from(comps: &[&Component<UniqSelectorImpl>], idx: usize, node: &Handle) -> bool {
    let (ok, next) = match_compound(comps, idx, node);
    if !ok {
        return false;
    }
    match comps.get(next) {
        None => true,
        Some(Component::Combinator(Combinator::Descendant)) => {
            let mut ancestor = dom::parent(node);
            while let Some(a) = ancestor {
                if match_from(comps, next + 1, &a) {
                    return true;
                }
                ancestor = dom::parent(&a);
            }
            false
        }
        Some(Component::Combinator(Combinator::Child)) => match dom::parent(node) {
            Some(p) => match_from(comps, next + 1, &p),
            None => false,
        },
        Some(Component::Combinator(Combinator::NextSibling)) => {
            match dom::prev_element_sibling(node) {
                Some(p) => match_from(comps, next + 1, &p),
                None => false,
            }
        }
        Some(Component::Combinator(Combinator::LaterSibling)) => {
            let mut sib = dom::prev_element_sibling(node);
            while let Some(s) = sib {
                if match_from(comps, next + 1, &s) {
                    return true;
                }
                sib = dom::prev_element_sibling(&s);
            }
            false
        }
        // Pseudo-element / slot / part combinators: no match (we never
        // produce those components anyway).
        Some(_) => false,
    }
}

/// Match one compound selector (the components up to the next combinator).
/// Returns (matched, index of the next component).
fn match_compound(
    comps: &[&Component<UniqSelectorImpl>],
    start: usize,
    node: &Handle,
) -> (bool, usize) {
    let mut i = start;
    while i < comps.len() {
        match comps[i] {
            Component::Combinator(_) => break,
            c => {
                if !match_simple(c, node) {
                    return (false, i);
                }
            }
        }
        i += 1;
    }
    (true, i)
}

fn match_simple(c: &Component<UniqSelectorImpl>, node: &Handle) -> bool {
    if !dom::is_element(node) {
        return false;
    }
    match c {
        Component::LocalName(name) => dom::tag_name(node)
            .map(|t| t.eq_ignore_ascii_case(name.lower_name.as_str()))
            .unwrap_or(false),
        Component::ExplicitUniversalType
        | Component::ExplicitAnyNamespace
        | Component::ExplicitNoNamespace
        | Component::DefaultNamespace(_)
        | Component::Namespace(_, _) => true,
        Component::ID(id) => dom::attr(node, "id").as_deref() == Some(id.as_str()),
        Component::Class(class) => dom::attr(node, "class")
            .map(|v| v.split_whitespace().any(|c| c == class.as_str()))
            .unwrap_or(false),
        Component::AttributeInNoNamespaceExists { local_name, .. } => {
            dom::attr(node, local_name.as_str()).is_some()
        }
        Component::AttributeInNoNamespace {
            local_name,
            operator,
            value,
            case_sensitivity,
        } => {
            let actual = match dom::attr(node, local_name.as_str()) {
                Some(v) => v,
                None => return false,
            };
            let insensitive = matches!(
                case_sensitivity,
                ParsedCaseSensitivity::AsciiCaseInsensitive
                    | ParsedCaseSensitivity::AsciiCaseInsensitiveIfInHtmlElementInHtmlDocument
            );
            let (actual, expected) = if insensitive {
                (actual.to_ascii_lowercase(), value.as_str().to_ascii_lowercase())
            } else {
                (actual, value.as_str().to_string())
            };
            let expected = expected.as_str();
            match operator {
                AttrSelectorOperator::Equal => actual == expected,
                AttrSelectorOperator::Includes => {
                    actual.split_whitespace().any(|w| w == expected)
                }
                AttrSelectorOperator::DashMatch => {
                    actual == expected || actual.starts_with(&format!("{}-", expected))
                }
                AttrSelectorOperator::Prefix => actual.starts_with(expected),
                AttrSelectorOperator::Substring => actual.contains(expected),
                AttrSelectorOperator::Suffix => actual.ends_with(expected),
            }
        }
        Component::AttributeOther(_) => false, // namespaced attributes: unsupported
        Component::Root => {
            dom::tag_name(node).as_deref() == Some("html")
                && dom::parent(node).map(|p| !dom::is_element(&p)).unwrap_or(true)
        }
        Component::Empty => {
            dom::element_children(node).is_empty()
                && dom::children(node).iter().all(|c| {
                    !dom::is_text(c) || dom::text_content(c).trim().is_empty()
                })
        }
        Component::Negation(list) => !list
            .slice()
            .iter()
            .any(|s| matches_selector(s, node)),
        Component::Is(list) | Component::Where(list) => {
            list.slice().iter().any(|s| matches_selector(s, node))
        }
        // Structural / state / generated-content selectors we do not
        // evaluate: treat as "does not match" rather than guessing.
        _ => false,
    }
}

// ---------------------------------------------------------------------------
// Stylesheet parsing (cssparser).
// ---------------------------------------------------------------------------

/// One parsed declaration: `name: value` (+ `!important`).
#[derive(Clone, Debug)]
pub struct Declaration {
    pub name: String,
    pub value: String,
    pub important: bool,
}

/// One style rule: parsed selectors + declarations, in document order.
#[derive(Clone, Debug)]
pub struct StyleRule {
    pub selectors: Vec<Selector<UniqSelectorImpl>>,
    pub declarations: Vec<Declaration>,
    pub order: usize,
}

/// A parsed stylesheet: rules in document order.
#[derive(Clone, Debug, Default)]
pub struct StyleSheet {
    pub rules: Vec<StyleRule>,
}

impl StyleSheet {
    /// Parse a stylesheet. Invalid rules are skipped (as in browsers).
    pub fn parse(css: &str) -> StyleSheet {
        let mut parser = Parser::new(css);
        let mut rule_parser = RuleParser { order: 0 };
        let mut rules = Vec::new();
        let mut iter = StyleSheetParser::new(&mut parser, &mut rule_parser);
        while let Some(item) = iter.next() {
            if let Ok(rule) = item {
                rules.push(rule);
            }
        }
        StyleSheet { rules }
    }
}

/// Parse a `style="..."` attribute into declarations.
pub fn parse_inline_style(text: &str) -> Vec<Declaration> {
    let mut parser = Parser::new(text);
    parse_declaration_list(&mut parser)
}

/// Parse the declarations inside a rule block / style attribute.
fn parse_declaration_list(input: &mut Parser) -> Vec<Declaration> {
    let mut decl_parser = DeclParser;
    let mut out = Vec::new();
    let mut body = RuleBodyParser::new(input, &mut decl_parser);
    while let Some(item) = body.next() {
        if let Ok(decl) = item {
            out.push(decl);
        }
    }
    out
}

/// Split a raw declaration value into (value, is_important).
fn strip_important(raw: &str) -> (String, bool) {
    let trimmed = raw.trim();
    let lower = trimmed.to_ascii_lowercase();
    if let Some(idx) = lower.rfind("important") {
        if idx + "important".len() == lower.len() {
            let before = trimmed[..idx].trim_end();
            if let Some(stripped) = before.strip_suffix('!') {
                return (stripped.trim_end().to_string(), true);
            }
        }
    }
    (trimmed.to_string(), false)
}

/// Serialise the tokens of a delimited input back to their raw text.
/// Used for selector preludes (where whitespace is significant).
fn tokens_to_string(input: &mut Parser) -> String {
    let mut out = String::new();
    loop {
        match input.next_including_whitespace_and_comments() {
            Ok(Token::WhiteSpace(_)) | Ok(Token::Comment(_)) => {
                if !out.is_empty() && !out.ends_with(' ') {
                    out.push(' ');
                }
            }
            Ok(token) => {
                let mut s = String::new();
                if token.to_css(&mut s).is_ok() {
                    out.push_str(&s);
                }
            }
            Err(_) => break,
        }
    }
    out.trim().to_string()
}

/// Parses qualified rules (`selector { ... }`); at-rules are skipped
/// (no `@media` support yet — see README).
struct RuleParser {
    order: usize,
}

impl<'i> QualifiedRuleParser<'i> for RuleParser {
    type Prelude = String;
    type QualifiedRule = StyleRule;
    type Error = ();

    fn parse_prelude(
        &mut self,
        input: &mut Parser<'i>,
    ) -> Result<String, ParseError<()>> {
        Ok(tokens_to_string(input))
    }

    fn parse_block(
        &mut self,
        prelude: String,
        _start: &ParserState,
        input: &mut Parser<'i>,
    ) -> Result<StyleRule, ParseError<()>> {
        let declarations = parse_declaration_list(input);
        let selectors = parse_selector_list(&prelude).unwrap_or_default();
        if selectors.is_empty() {
            return Err(ParseError::from_basic_kind(
                BasicParseErrorKind::QualifiedRuleInvalid,
            ));
        }
        let rule = StyleRule {
            selectors,
            declarations,
            order: self.order,
        };
        self.order += 1;
        Ok(rule)
    }
}

impl<'i> AtRuleParser<'i> for RuleParser {
    type Prelude = ();
    type AtRule = StyleRule;
    type Error = ();
    // Default impls reject every at-rule, so `@media` etc. are skipped.
}

/// Parses declaration lists (rule blocks and `style=""` attributes).
struct DeclParser;

impl<'i> DeclarationParser<'i> for DeclParser {
    type Declaration = Declaration;
    type Error = ();

    fn parse_value(
        &mut self,
        name: CowRcStr<'i>,
        input: &mut Parser<'i>,
        _start: &ParserState,
    ) -> Result<Declaration, ParseError<()>> {
        let value_start = input.state();
        // Consume the value so the parser position reaches its end, then
        // take the raw source text (keeps `rgb(1, 2, 3)` etc. intact).
        while input.next_including_whitespace_and_comments().is_ok() {}
        let raw = input.slice_from(value_start.position()).to_string();
        let (value, important) = strip_important(&raw);
        Ok(Declaration {
            name: name.to_string(),
            value,
            important,
        })
    }
}

impl<'i> QualifiedRuleParser<'i> for DeclParser {
    type Prelude = ();
    type QualifiedRule = Declaration;
    type Error = ();
}

impl<'i> AtRuleParser<'i> for DeclParser {
    type Prelude = ();
    type AtRule = Declaration;
    type Error = ();
}

impl<'i> RuleBodyItemParser<'i, Declaration, ()> for DeclParser {
    fn parse_declarations(&self) -> bool {
        true
    }
    fn parse_qualified(&self) -> bool {
        false
    }
}

// ---------------------------------------------------------------------------
// Values: colors, lengths.
// ---------------------------------------------------------------------------

/// An sRGB color.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Rgba(pub u8, pub u8, pub u8, pub u8);

impl Rgba {
    pub const BLACK: Rgba = Rgba(0, 0, 0, 255);
    pub const WHITE: Rgba = Rgba(255, 255, 255, 255);
    pub const TRANSPARENT: Rgba = Rgba(0, 0, 0, 0);
}

/// A length: pixels, percent of the containing block, or `auto`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Length {
    Auto,
    Px(f32),
    Percent(f32),
}

impl Length {
    /// Resolve against a containing-block size (percent only).
    pub fn resolve(&self, containing: f32) -> Option<f32> {
        match self {
            Length::Auto => None,
            Length::Px(px) => Some(*px),
            Length::Percent(p) => Some(containing * p / 100.0),
        }
    }
}

/// Parse a CSS color: `#rgb`, `#rrggbb`, `rgb()/rgba()`, or a named color.
pub fn parse_color(value: &str) -> Option<Rgba> {
    let v = value.trim();
    if let Some(hex) = v.strip_prefix('#') {
        let hex = hex.trim();
        let (r, g, b, a) = match hex.len() {
            3 => {
                let h = |i: usize| -> Option<u8> {
                    u8::from_str_radix(&hex[i..i + 1].repeat(2), 16).ok()
                };
                (h(0)?, h(1)?, h(2)?, 255)
            }
            4 => {
                let h = |i: usize| -> Option<u8> {
                    u8::from_str_radix(&hex[i..i + 1].repeat(2), 16).ok()
                };
                (h(0)?, h(1)?, h(2)?, h(3)?)
            }
            6 => (
                u8::from_str_radix(&hex[0..2], 16).ok()?,
                u8::from_str_radix(&hex[2..4], 16).ok()?,
                u8::from_str_radix(&hex[4..6], 16).ok()?,
                255,
            ),
            8 => (
                u8::from_str_radix(&hex[0..2], 16).ok()?,
                u8::from_str_radix(&hex[2..4], 16).ok()?,
                u8::from_str_radix(&hex[4..6], 16).ok()?,
                u8::from_str_radix(&hex[6..8], 16).ok()?,
            ),
            _ => return None,
        };
        return Some(Rgba(r, g, b, a));
    }
    let lower = v.to_ascii_lowercase();
    if let Some(inner) = lower
        .strip_prefix("rgba(")
        .and_then(|s| s.strip_suffix(')'))
        .or_else(|| lower.strip_prefix("rgb(").and_then(|s| s.strip_suffix(')')))
    {
        let parts: Vec<&str> = inner.split(',').map(|p| p.trim()).collect();
        if parts.len() == 3 || parts.len() == 4 {
            let num = |s: &str| -> Option<f32> {
                if let Some(p) = s.strip_suffix('%') {
                    p.parse::<f32>().ok().map(|n| n * 255.0 / 100.0)
                } else {
                    s.parse::<f32>().ok()
                }
            };
            let r = num(parts[0])? as u8;
            let g = num(parts[1])? as u8;
            let b = num(parts[2])? as u8;
            let a = if parts.len() == 4 {
                (parts[3].parse::<f32>().unwrap_or(1.0).clamp(0.0, 1.0) * 255.0) as u8
            } else {
                255
            };
            return Some(Rgba(r, g, b, a));
        }
        return None;
    }
    Some(match lower.as_str() {
        "transparent" => return Some(Rgba::TRANSPARENT),
        "black" => Rgba(0, 0, 0, 255),
        "white" => Rgba(255, 255, 255, 255),
        "red" => Rgba(255, 0, 0, 255),
        "green" => Rgba(0, 128, 0, 255),
        "lime" => Rgba(0, 255, 0, 255),
        "blue" => Rgba(0, 0, 255, 255),
        "yellow" => Rgba(255, 255, 0, 255),
        "gray" | "grey" => Rgba(128, 128, 128, 255),
        "silver" => Rgba(192, 192, 192, 255),
        "maroon" => Rgba(128, 0, 0, 255),
        "navy" => Rgba(0, 0, 128, 255),
        "olive" => Rgba(128, 128, 0, 255),
        "aqua" | "cyan" => Rgba(0, 255, 255, 255),
        "teal" => Rgba(0, 128, 128, 255),
        "purple" => Rgba(128, 0, 128, 255),
        "fuchsia" | "magenta" => Rgba(255, 0, 255, 255),
        "orange" => Rgba(255, 165, 0, 255),
        _ => return None,
    })
}

/// Parse a length: `12px`, `50%`, `1.5em`, `0`, or `auto`.
/// `em` is relative to `font_size`.
pub fn parse_length(value: &str, font_size: f32) -> Option<Length> {
    let v = value.trim().to_ascii_lowercase();
    if v == "auto" {
        return Some(Length::Auto);
    }
    if let Some(px) = v.strip_suffix("px") {
        return px.trim().parse::<f32>().ok().map(Length::Px);
    }
    if let Some(pct) = v.strip_suffix('%') {
        return pct.trim().parse::<f32>().ok().map(Length::Percent);
    }
    if let Some(em) = v.strip_suffix("em") {
        return em.trim().parse::<f32>().ok().map(|n| Length::Px(n * font_size));
    }
    if let Some(pt) = v.strip_suffix("pt") {
        return pt.trim().parse::<f32>().ok().map(|n| Length::Px(n * 96.0 / 72.0));
    }
    // Bare zero is valid; other bare numbers are not lengths.
    if v == "0" {
        return Some(Length::Px(0.0));
    }
    None
}

/// Parse a font size: lengths, keywords, or `%`/`em` of the parent size.
pub fn parse_font_size(value: &str, parent_size: f32) -> Option<f32> {
    let v = value.trim().to_ascii_lowercase();
    match v.as_str() {
        "xx-small" => return Some(9.0),
        "x-small" => return Some(10.0),
        "small" => return Some(13.0),
        "medium" => return Some(16.0),
        "large" => return Some(18.0),
        "x-large" => return Some(24.0),
        "xx-large" => return Some(32.0),
        "larger" => return Some(parent_size * 1.2),
        "smaller" => return Some(parent_size / 1.2),
        _ => {}
    }
    if let Some(pct) = v.strip_suffix('%') {
        return pct.trim().parse::<f32>().ok().map(|n| parent_size * n / 100.0);
    }
    parse_length(&v, parent_size).and_then(|l| l.resolve(f32::MAX).filter(|px| *px > 0.0))
}

/// Parse a 1–4 value box shorthand (`margin`/`padding`) into
/// [top, right, bottom, left] in pixels.
fn parse_box_shorthand(value: &str, font_size: f32, containing: f32) -> [f32; 4] {
    let parts: Vec<f32> = value
        .split_whitespace()
        .map(|p| {
            parse_length(p, font_size)
                .and_then(|l| l.resolve(containing))
                .unwrap_or(0.0)
        })
        .collect();
    match parts.len() {
        0 => [0.0; 4],
        1 => [parts[0]; 4],
        2 => [parts[0], parts[1], parts[0], parts[1]],
        3 => [parts[0], parts[1], parts[2], parts[1]],
        _ => [parts[0], parts[1], parts[2], parts[3]],
    }
}

// ---------------------------------------------------------------------------
// Computed styles + cascade.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Display {
    Block,
    Inline,
    None,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextAlign {
    Left,
    Center,
    Right,
}

/// The resolved style of one element, as the layout pass consumes it.
#[derive(Clone, Debug)]
pub struct ComputedStyle {
    pub display: Display,
    pub color: Rgba,
    pub background: Option<Rgba>,
    pub font_size: f32,
    pub font_weight: u16,
    pub line_height: f32,
    pub width: Length,
    pub height: Length,
    /// [top, right, bottom, left]
    pub margin: [f32; 4],
    /// [top, right, bottom, left]
    pub padding: [f32; 4],
    /// [top, right, bottom, left]
    pub border_width: [f32; 4],
    pub border_color: Rgba,
    pub text_align: TextAlign,
}

impl ComputedStyle {
    /// The root style: what `<html>` inherits from.
    pub fn root() -> Self {
        ComputedStyle {
            display: Display::Block,
            color: Rgba::BLACK,
            background: None,
            font_size: 16.0,
            font_weight: 400,
            line_height: 16.0 * 1.2,
            width: Length::Auto,
            height: Length::Auto,
            margin: [0.0; 4],
            padding: [0.0; 4],
            border_width: [0.0; 4],
            border_color: Rgba::BLACK,
            text_align: TextAlign::Left,
        }
    }

    /// A fresh style inheriting the inheritable properties from `parent`.
    fn inherit_from(parent: &ComputedStyle) -> Self {
        ComputedStyle {
            display: Display::Inline, // overridden by UA defaults / rules
            color: parent.color,
            background: None,
            font_size: parent.font_size,
            font_weight: parent.font_weight,
            line_height: parent.line_height,
            width: Length::Auto,
            height: Length::Auto,
            margin: [0.0; 4],
            padding: [0.0; 4],
            border_width: [0.0; 4],
            border_color: parent.color,
            text_align: parent.text_align,
        }
    }
}

/// Small user-agent defaults, so unstyled pages look like pages
/// (block elements stack, headings are big, links are blue).
fn apply_ua_defaults(style: &mut ComputedStyle, tag: &str) {
    // Non-rendered elements: their contents must never paint (otherwise
    // raw CSS/JS source shows up as page text).
    match tag {
        "head" | "title" | "style" | "script" | "meta" | "link" | "base" => {
            style.display = Display::None;
            return;
        }
        _ => {}
    }
    let block_tags = [
        "html", "body", "div", "p", "h1", "h2", "h3", "h4", "h5", "h6", "ul", "ol", "li",
        "section", "article", "header", "footer", "nav", "main", "aside", "form", "table",
        "thead", "tbody", "tr", "blockquote", "pre", "figure", "figcaption", "hr",
    ];
    if block_tags.contains(&tag) {
        style.display = Display::Block;
    }
    match tag {
        "h1" => {
            style.font_size = 32.0;
            style.font_weight = 700;
            style.margin = [21.0, 0.0, 21.0, 0.0];
        }
        "h2" => {
            style.font_size = 24.0;
            style.font_weight = 700;
            style.margin = [19.0, 0.0, 19.0, 0.0];
        }
        "h3" => {
            style.font_size = 18.72;
            style.font_weight = 700;
            style.margin = [18.0, 0.0, 18.0, 0.0];
        }
        "h4" => {
            style.font_size = 16.0;
            style.font_weight = 700;
            style.margin = [16.0, 0.0, 16.0, 0.0];
        }
        "h5" => {
            style.font_size = 13.28;
            style.font_weight = 700;
            style.margin = [13.0, 0.0, 13.0, 0.0];
        }
        "h6" => {
            style.font_size = 10.72;
            style.font_weight = 700;
            style.margin = [10.0, 0.0, 10.0, 0.0];
        }
        "p" => style.margin = [16.0, 0.0, 16.0, 0.0],
        "body" => style.margin = [8.0; 4],
        "a" => style.color = Rgba(0, 0, 238, 255),
        "ul" | "ol" => {
            style.padding = [0.0, 0.0, 0.0, 40.0];
            style.margin = [16.0, 0.0, 16.0, 0.0];
        }
        "li" => style.display = Display::Block,
        "b" | "strong" => style.font_weight = 700,
        "i" | "em" => {}
        "pre" | "code" => {}
        "img" => style.display = Display::Inline,
        _ => {}
    }
}

/// Apply one declaration to a computed style. Unknown properties are
/// ignored (as in browsers).
fn apply_declaration(style: &mut ComputedStyle, name: &str, value: &str) {
    let font_size = style.font_size;
    match name {
        "display" => {
            style.display = match value.trim().to_ascii_lowercase().as_str() {
                "block" | "inline-block" | "list-item" | "table" => Display::Block,
                "none" => Display::None,
                _ => Display::Inline,
            }
        }
        "color" => {
            if let Some(c) = parse_color(value) {
                style.color = c;
            }
        }
        "background-color" => style.background = parse_color(value),
        "background" => {
            // `background: <color> ...` — take the first color token.
            for token in value.split_whitespace() {
                if let Some(c) = parse_color(token) {
                    style.background = Some(c);
                    break;
                }
            }
        }
        "font-size" => {
            if let Some(px) = parse_font_size(value, font_size) {
                style.font_size = px;
            }
        }
        "font-weight" => {
            let v = value.trim().to_ascii_lowercase();
            style.font_weight = match v.as_str() {
                "bold" => 700,
                "normal" => 400,
                _ => v.parse::<u16>().unwrap_or(style.font_weight),
            };
        }
        "line-height" => {
            let v = value.trim().to_ascii_lowercase();
            if v == "normal" {
                style.line_height = style.font_size * 1.2;
            } else if let Ok(n) = v.parse::<f32>() {
                style.line_height = n * style.font_size;
            } else if let Some(Length::Px(px)) = parse_length(&v, style.font_size) {
                style.line_height = px;
            }
        }
        "width" => {
            if let Some(l) = parse_length(value, font_size) {
                style.width = l;
            }
        }
        "height" => {
            if let Some(l) = parse_length(value, font_size) {
                style.height = l;
            }
        }
        "margin" => style.margin = parse_box_shorthand(value, font_size, f32::MAX),
        "margin-top" => {
            style.margin[0] = parse_length(value, font_size)
                .and_then(|l| l.resolve(f32::MAX))
                .unwrap_or(style.margin[0])
        }
        "margin-right" => {
            style.margin[1] = parse_length(value, font_size)
                .and_then(|l| l.resolve(f32::MAX))
                .unwrap_or(style.margin[1])
        }
        "margin-bottom" => {
            style.margin[2] = parse_length(value, font_size)
                .and_then(|l| l.resolve(f32::MAX))
                .unwrap_or(style.margin[2])
        }
        "margin-left" => {
            style.margin[3] = parse_length(value, font_size)
                .and_then(|l| l.resolve(f32::MAX))
                .unwrap_or(style.margin[3])
        }
        "padding" => style.padding = parse_box_shorthand(value, font_size, f32::MAX),
        "padding-top" => {
            style.padding[0] = parse_length(value, font_size)
                .and_then(|l| l.resolve(f32::MAX))
                .unwrap_or(style.padding[0])
        }
        "padding-right" => {
            style.padding[1] = parse_length(value, font_size)
                .and_then(|l| l.resolve(f32::MAX))
                .unwrap_or(style.padding[1])
        }
        "padding-bottom" => {
            style.padding[2] = parse_length(value, font_size)
                .and_then(|l| l.resolve(f32::MAX))
                .unwrap_or(style.padding[2])
        }
        "padding-left" => {
            style.padding[3] = parse_length(value, font_size)
                .and_then(|l| l.resolve(f32::MAX))
                .unwrap_or(style.padding[3])
        }
        "border" => {
            // `border: <width> <style> <color>` — take width + color.
            for token in value.split_whitespace() {
                if let Some(Length::Px(px)) = parse_length(token, font_size) {
                    style.border_width = [px; 4];
                } else if let Some(c) = parse_color(token) {
                    style.border_color = c;
                }
            }
        }
        "border-width" => {
            style.border_width = parse_box_shorthand(value, font_size, f32::MAX)
        }
        "border-color" => {
            if let Some(c) = parse_color(value) {
                style.border_color = c;
            }
        }
        "text-align" => {
            style.text_align = match value.trim().to_ascii_lowercase().as_str() {
                "center" => TextAlign::Center,
                "right" => TextAlign::Right,
                _ => TextAlign::Left,
            }
        }
        _ => {}
    }
}

/// Compute the style of one element: UA defaults, then author rules
/// (cascade: specificity, then document order, `!important` last), then the
/// inline `style=""` attribute.
pub fn compute_style(
    node: &Handle,
    parent: &ComputedStyle,
    sheets: &[StyleSheet],
) -> ComputedStyle {
    let tag = dom::tag_name(node).unwrap_or_default();
    let mut style = ComputedStyle::inherit_from(parent);
    apply_ua_defaults(&mut style, &tag);

    // Gather matching declarations across all sheets.
    let mut matched: Vec<(u32, usize, bool, &Declaration)> = Vec::new();
    let mut order = 0usize;
    for sheet in sheets {
        for rule in &sheet.rules {
            for selector in &rule.selectors {
                if matches_selector(selector, node) {
                    for decl in &rule.declarations {
                        matched.push((selector.specificity(), order, decl.important, decl));
                    }
                    break; // one matching selector per rule is enough
                }
            }
            order += 1;
        }
    }
    // Cascade: lower specificity first, then document order; normal
    // declarations before `!important` ones.
    matched.sort_by_key(|(spec, ord, imp, _)| (*imp, *spec, *ord));
    for (_, _, _, decl) in matched {
        apply_declaration(&mut style, &decl.name.to_ascii_lowercase(), &decl.value);
    }

    // Inline style wins over everything (except `!important` author rules,
    // which we apply after — a simplification; see README).
    if let Some(inline) = dom::attr(node, "style") {
        let decls = parse_inline_style(&inline);
        for decl in decls.iter().filter(|d| !d.important) {
            apply_declaration(&mut style, &decl.name.to_ascii_lowercase(), &decl.value);
        }
        for decl in decls.iter().filter(|d| d.important) {
            apply_declaration(&mut style, &decl.name.to_ascii_lowercase(), &decl.value);
        }
    }

    style
}
