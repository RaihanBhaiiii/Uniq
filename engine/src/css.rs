//! CSS for the Uniq engine (v0.2).
//!
//! The CSS parser itself is Servo's `cssparser` + `selectors` crates — we
//! do NOT write a CSS parser. What we write here is the glue: turning
//! parsed rules into cascaded computed styles for our DOM nodes, plus the
//! value types (colors, lengths, flex/grid tracks) the layout pass needs.
//!
//! What v0.2 adds over v0.1: flexbox + grid properties, `@media`
//! (min/max-width), CSS custom properties (`var()`), `calc()`,
//! `vw`/`vh`/`vmin`/`vmax`/`rem` units, `max/min-width/height`,
//! `box-sizing`, `position` (relative/absolute/fixed),
//! `flex`/`gap`/`order` shorthands, `font` shorthand, `hsl()` colors,
//! `white-space`, `text-decoration`, `visibility`, `overflow`.
//!
//! Supported selectors: type, `#id`, `.class`, `[attr]`, `[attr=value]`
//! (and `~=`, `|=`, `^=`, `$=`, `*=`), descendant / child / sibling
//! combinators, comma groups, `:root`, `:empty`, `:not()`, `:is()`/`:where()`.
//! Pseudo-classes like `:hover` and pseudo-elements like `::before` are
//! rejected at parse time (the rule is skipped), because this engine has no
//! hover state and no generated content yet.

use std::borrow::Borrow;
use std::collections::hash_map::DefaultHasher;
use std::collections::HashMap;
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
///
/// NOTE: do NOT use `selector.iter()` here — `SelectorIter` stops at
/// the first combinator (it is designed for `next_sequence()`), so
/// collecting it yields only the rightmost compound and every
/// descendant/child/sibling selector would match as if it were just
/// its rightmost part (`#col div` would match `#col` itself). The raw
/// match-order slice is the full component list, rightmost first.
pub fn matches_selector(selector: &Selector<UniqSelectorImpl>, node: &Handle) -> bool {
    let comps: Vec<&Component<UniqSelectorImpl>> =
        selector.iter_raw_match_order().collect();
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
// Stylesheet parsing (cssparser) + @media extraction.
// ---------------------------------------------------------------------------

/// One parsed declaration: `name: value` (+ `!important`).
#[derive(Clone, Debug)]
pub struct Declaration {
    pub name: String,
    pub value: String,
    pub important: bool,
}

/// A `@media` condition we can evaluate: `min-width` / `max-width`
/// (px), and whether the media type applies at all (`print` never does).
#[derive(Clone, Debug, Default)]
pub struct MediaQuery {
    pub min_width: Option<f32>,
    pub max_width: Option<f32>,
    pub applies: bool,
}

impl MediaQuery {
    /// Parse a `@media` prelude like `"screen and (max-width: 600px)"`.
    /// Only width conditions are honoured; anything else is treated as
    /// applying (better to show content than hide it).
    pub fn parse(prelude: &str) -> MediaQuery {
        let lower = prelude.to_ascii_lowercase();
        let mut mq = MediaQuery {
            min_width: None,
            max_width: None,
            applies: true,
        };
        if lower.contains("print") && !lower.contains("screen") {
            mq.applies = false;
        }
        mq.min_width = find_media_width(&lower, "min-width");
        mq.max_width = find_media_width(&lower, "max-width");
        mq
    }

    /// Does this query match a viewport of `width` CSS pixels?
    pub fn matches(&self, width: f32) -> bool {
        if !self.applies {
            return false;
        }
        if let Some(min) = self.min_width {
            if width < min {
                return false;
            }
        }
        if let Some(max) = self.max_width {
            if width > max {
                return false;
            }
        }
        true
    }
}

fn find_media_width(lower: &str, prop: &str) -> Option<f32> {
    let idx = lower.find(prop)?;
    let after = &lower[idx + prop.len()..];
    let after = after.trim_start_matches(|c: char| c == ':' || c.is_whitespace());
    let num: String = after
        .chars()
        .take_while(|c| c.is_ascii_digit() || *c == '.')
        .collect();
    let n: f32 = num.parse().ok()?;
    if after[num.len()..].trim_start().starts_with("em") {
        Some(n * 16.0)
    } else {
        Some(n)
    }
}

/// One style rule: parsed selectors + declarations, in document order.
/// `media` is `Some` when the rule came from inside a `@media` block.
#[derive(Clone, Debug)]
pub struct StyleRule {
    pub selectors: Vec<Selector<UniqSelectorImpl>>,
    pub declarations: Vec<Declaration>,
    pub order: usize,
    pub media: Option<MediaQuery>,
}

/// A parsed stylesheet: rules in document order.
#[derive(Clone, Debug, Default)]
pub struct StyleSheet {
    pub rules: Vec<StyleRule>,
}

impl StyleSheet {
    /// Parse a stylesheet. Invalid rules are skipped (as in browsers).
    /// `@media` blocks are extracted first (see `extract_media_blocks`)
    /// and their rules are tagged with the media condition; rules are
    /// ordered by document order as closely as the extraction allows
    /// (media rules come after the top-level rules they follow — a
    /// simplification; specificity still dominates the cascade).
    pub fn parse(css: &str) -> StyleSheet {
        let (base, media_blocks) = extract_media_blocks(css);
        let mut order = 0usize;
        let mut rules = parse_rules(&base, None, &mut order);
        for (mq, inner) in media_blocks {
            let mut inner_rules = parse_rules(&inner, Some(mq), &mut order);
            rules.append(&mut inner_rules);
        }
        StyleSheet { rules }
    }
}

/// Parse the top-level rules of `css`, tagging each with `media`.
fn parse_rules(css: &str, media: Option<MediaQuery>, order: &mut usize) -> Vec<StyleRule> {
    let mut parser = Parser::new(css);
    let mut rule_parser = RuleParser {
        order: *order,
        media,
    };
    let mut rules = Vec::new();
    let mut iter = StyleSheetParser::new(&mut parser, &mut rule_parser);
    while let Some(item) = iter.next() {
        if let Ok(rule) = item {
            rules.push(rule);
        }
    }
    *order = rule_parser.order;
    rules
}

/// Split CSS text into (top-level CSS, `@media` blocks).
/// The scanner is brace-aware (and quote-aware) so nested rules inside
/// a media block stay intact. Other at-rules (`@import`, `@font-face`,
/// `@keyframes`, …) are left in the top-level text and skipped by the
/// cssparser-based rule parser.
fn extract_media_blocks(css: &str) -> (String, Vec<(MediaQuery, String)>) {
    let bytes = css.as_bytes();
    let mut base = String::with_capacity(css.len());
    let mut blocks: Vec<(MediaQuery, String)> = Vec::new();
    let mut i = 0usize;
    while i < bytes.len() {
        if css[i..].to_ascii_lowercase().starts_with("@media")
            && (i == 0 || !bytes[i - 1].is_ascii_alphanumeric())
            && (i + 6 >= bytes.len()
                || matches!(bytes[i + 6], b' ' | b'\t' | b'\n' | b'\r' | b'('))
        {
            // Find the opening brace of the media block.
            let mut j = i + 6;
            while j < bytes.len() && bytes[j] != b'{' {
                j += 1;
            }
            if j >= bytes.len() {
                base.push_str(&css[i..]);
                break;
            }
            let prelude = css[i + 6..j].trim().to_string();
            // Find the matching close brace.
            let mut depth = 0i32;
            let mut k = j;
            let mut quote: Option<u8> = None;
            let mut escaped = false;
            while k < bytes.len() {
                let b = bytes[k];
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if let Some(q) = quote {
                    if b == q {
                        quote = None;
                    }
                } else if b == b'"' || b == b'\'' {
                    quote = Some(b);
                } else if b == b'{' {
                    depth += 1;
                } else if b == b'}' {
                    depth -= 1;
                    if depth == 0 {
                        break;
                    }
                }
                k += 1;
            }
            let inner = css[j + 1..k.min(bytes.len())].to_string();
            blocks.push((MediaQuery::parse(&prelude), inner));
            i = (k + 1).min(bytes.len());
        } else {
            // Copy one char (UTF-8 safe: copy the whole char).
            let ch_len = utf8_len(bytes[i]);
            let end = (i + ch_len).min(bytes.len());
            base.push_str(&css[i..end]);
            i = end;
        }
    }
    (base, blocks)
}

fn utf8_len(b: u8) -> usize {
    if b < 0x80 {
        1
    } else if b >> 5 == 0b110 {
        2
    } else if b >> 4 == 0b1110 {
        3
    } else {
        4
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
/// (any `@media` was already extracted by `extract_media_blocks`).
struct RuleParser {
    order: usize,
    media: Option<MediaQuery>,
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
            media: self.media.clone(),
        };
        self.order += 1;
        Ok(rule)
    }
}

impl<'i> AtRuleParser<'i> for RuleParser {
    type Prelude = ();
    type AtRule = StyleRule;
    type Error = ();
    // Default impls reject every at-rule, so `@import` etc. are skipped.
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
// Values: colors, lengths, flex/grid tracks.
// ---------------------------------------------------------------------------

/// Context needed to resolve lengths and evaluate rules: the author
/// sheets, and the viewport (for `@media`, `vw`/`vh`, `calc()`).
pub struct StyleCtx<'a> {
    pub sheets: &'a [StyleSheet],
    pub viewport_width: f32,
    pub viewport_height: f32,
}

/// The root font size used for `rem` (browsers use the `<html>` font
/// size; we keep 16px — setting it on `<html>` is not yet honoured).
pub const ROOT_FONT_SIZE: f32 = 16.0;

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
    /// `auto` resolves to 0 — callers that need "auto" to mean something
    /// else must check for it first.
    pub fn resolve(&self, containing: f32) -> Option<f32> {
        match self {
            Length::Auto => None,
            Length::Px(px) => Some(*px),
            Length::Percent(p) => Some(containing * p / 100.0),
        }
    }
}

/// Resolve a length to pixels, treating `auto` as 0.
pub fn resolve_len(length: Length, containing: f32) -> f32 {
    length.resolve(containing).unwrap_or(0.0)
}

/// One grid track size.
#[derive(Clone, Debug, PartialEq)]
pub enum TrackSize {
    Px(f32),
    Percent(f32),
    Fr(f32),
    Auto,
    MinContent,
    MaxContent,
}

/// Parse a CSS color: `#rgb`, `#rrggbb`, `rgb()/rgba()`, `hsl()/hsla()`,
/// or a named color.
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
    if let Some(inner) = lower
        .strip_prefix("hsla(")
        .and_then(|s| s.strip_suffix(')'))
        .or_else(|| lower.strip_prefix("hsl(").and_then(|s| s.strip_suffix(')')))
    {
        let parts: Vec<&str> = inner.split(',').map(|p| p.trim()).collect();
        if parts.len() == 3 || parts.len() == 4 {
            let h: f32 = parts[0].trim_end_matches("deg").parse().ok()?;
            let pct = |s: &str| -> Option<f32> {
                s.strip_suffix('%')?.parse::<f32>().ok().map(|n| n / 100.0)
            };
            let s = pct(parts[1])?;
            let l = pct(parts[2])?;
            let a = if parts.len() == 4 {
                (parts[3].parse::<f32>().unwrap_or(1.0).clamp(0.0, 1.0) * 255.0) as u8
            } else {
                255
            };
            let (r, g, b) = hsl_to_rgb(h, s, l);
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
        "pink" => Rgba(255, 192, 203, 255),
        "brown" => Rgba(165, 42, 42, 255),
        "gold" => Rgba(255, 215, 0, 255),
        "beige" => Rgba(245, 245, 220, 255),
        "ivory" => Rgba(255, 255, 240, 255),
        "coral" => Rgba(255, 127, 80, 255),
        "salmon" => Rgba(250, 128, 114, 255),
        "khaki" => Rgba(240, 230, 140, 255),
        "lavender" => Rgba(230, 230, 250, 255),
        "indigo" => Rgba(75, 0, 130, 255),
        "violet" => Rgba(238, 130, 238, 255),
        "crimson" => Rgba(220, 20, 60, 255),
        "tomato" => Rgba(255, 99, 71, 255),
        "skyblue" => Rgba(135, 206, 235, 255),
        "steelblue" => Rgba(70, 130, 180, 255),
        "royalblue" => Rgba(65, 105, 225, 255),
        "dodgerblue" => Rgba(30, 144, 255, 255),
        "deepskyblue" => Rgba(0, 191, 255, 255),
        "lightblue" => Rgba(173, 216, 230, 255),
        "lightgreen" => Rgba(144, 238, 144, 255),
        "darkgreen" => Rgba(0, 100, 0, 255),
        "forestgreen" => Rgba(34, 139, 34, 255),
        "seagreen" => Rgba(46, 139, 87, 255),
        "lightgray" | "lightgrey" => Rgba(211, 211, 211, 255),
        "darkgray" | "darkgrey" => Rgba(169, 169, 169, 255),
        "dimgray" | "dimgrey" => Rgba(105, 105, 105, 255),
        "slategray" | "slategrey" => Rgba(112, 128, 144, 255),
        "darkslategray" | "darkslategrey" => Rgba(47, 79, 79, 255),
        "lightslategray" | "lightslategrey" => Rgba(119, 136, 153, 255),
        "whitesmoke" => Rgba(245, 245, 245, 255),
        "gainsboro" => Rgba(220, 220, 220, 255),
        "snow" => Rgba(255, 250, 250, 255),
        "mistyrose" => Rgba(255, 228, 225, 255),
        "aliceblue" => Rgba(240, 248, 255, 255),
        "azure" => Rgba(240, 255, 255, 255),
        "honeydew" => Rgba(240, 255, 240, 255),
        "mintcream" => Rgba(245, 255, 250, 255),
        "oldlace" => Rgba(253, 245, 230, 255),
        "linen" => Rgba(250, 240, 230, 255),
        "seashell" => Rgba(255, 245, 238, 255),
        "wheat" => Rgba(245, 222, 179, 255),
        "tan" => Rgba(210, 180, 140, 255),
        "peru" => Rgba(205, 133, 63, 255),
        "chocolate" => Rgba(210, 105, 30, 255),
        "sienna" => Rgba(160, 82, 45, 255),
        "saddlebrown" => Rgba(139, 69, 19, 255),
        "firebrick" => Rgba(178, 34, 34, 255),
        "darkred" => Rgba(139, 0, 0, 255),
        "orangered" => Rgba(255, 69, 0, 255),
        "darkorange" => Rgba(255, 140, 0, 255),
        "darkgoldenrod" => Rgba(184, 134, 11, 255),
        "yellowgreen" => Rgba(154, 205, 50, 255),
        "lawngreen" => Rgba(124, 252, 0, 255),
        "chartreuse" => Rgba(127, 255, 0, 255),
        "limegreen" => Rgba(50, 205, 50, 255),
        "springgreen" => Rgba(0, 255, 127, 255),
        "mediumseagreen" => Rgba(60, 179, 113, 255),
        "mediumaquamarine" => Rgba(102, 205, 170, 255),
        "aquamarine" => Rgba(127, 255, 212, 255),
        "turquoise" => Rgba(64, 224, 208, 255),
        "mediumturquoise" => Rgba(72, 209, 204, 255),
        "darkturquoise" => Rgba(0, 206, 209, 255),
        "lightseagreen" => Rgba(32, 178, 170, 255),
        "darkcyan" => Rgba(0, 139, 139, 255),
        "cadetblue" => Rgba(95, 158, 160, 255),
        "cornflowerblue" => Rgba(100, 149, 237, 255),
        "mediumslateblue" => Rgba(123, 104, 238, 255),
        "slateblue" => Rgba(106, 90, 205, 255),
        "darkslateblue" => Rgba(72, 61, 139, 255),
        "blueviolet" => Rgba(138, 43, 226, 255),
        "darkviolet" => Rgba(148, 0, 211, 255),
        "darkorchid" => Rgba(153, 50, 204, 255),
        "mediumorchid" => Rgba(186, 85, 211, 255),
        "orchid" => Rgba(218, 112, 214, 255),
        "plum" => Rgba(221, 160, 221, 255),
        "thistle" => Rgba(216, 191, 216, 255),
        "mediumvioletred" => Rgba(199, 21, 133, 255),
        "palevioletred" => Rgba(219, 112, 147, 255),
        "deeppink" => Rgba(255, 20, 147, 255),
        "hotpink" => Rgba(255, 105, 180, 255),
        "lightpink" => Rgba(255, 182, 193, 255),
        "lightsalmon" => Rgba(255, 160, 122, 255),
        "darksalmon" => Rgba(233, 150, 122, 255),
        "lightcoral" => Rgba(240, 128, 128, 255),
        "indianred" => Rgba(205, 92, 92, 255),
        "rosybrown" => Rgba(188, 143, 143, 255),
        "peachpuff" => Rgba(255, 218, 185, 255),
        "papayawhip" => Rgba(255, 239, 213, 255),
        "blanchedalmond" => Rgba(255, 235, 205, 255),
        "bisque" => Rgba(255, 228, 196, 255),
        "moccasin" => Rgba(255, 228, 181, 255),
        "navajowhite" => Rgba(255, 222, 173, 255),
        "lemonchiffon" => Rgba(255, 250, 205, 255),
        "lightyellow" => Rgba(255, 255, 224, 255),
        "lightgoldenrodyellow" => Rgba(250, 250, 210, 255),
        "palegoldenrod" => Rgba(238, 232, 170, 255),
        "darkkhaki" => Rgba(189, 183, 107, 255),
        "palegreen" => Rgba(152, 251, 152, 255),
        "darkseagreen" => Rgba(143, 188, 143, 255),
        "mediumspringgreen" => Rgba(0, 250, 154, 255),
        "greenyellow" => Rgba(173, 255, 47, 255),
        "olivedrab" => Rgba(107, 142, 35, 255),
        "darkolivegreen" => Rgba(85, 107, 47, 255),
        "powderblue" => Rgba(176, 224, 230, 255),
        "paleturquoise" => Rgba(175, 238, 238, 255),
        "lightcyan" => Rgba(224, 255, 255, 255),
        "mediumblue" => Rgba(0, 0, 205, 255),
        "darkblue" => Rgba(0, 0, 139, 255),
        "midnightblue" => Rgba(25, 25, 112, 255),
        _ => return None,
    })
}

fn hsl_to_rgb(h_deg: f32, s: f32, l: f32) -> (u8, u8, u8) {
    let h = (h_deg % 360.0 + 360.0) % 360.0 / 360.0;
    let c = (1.0 - (2.0 * l - 1.0).abs()) * s;
    let x = c * (1.0 - ((h * 6.0) % 2.0 - 1.0).abs());
    let m = l - c / 2.0;
    let (r, g, b) = if h < 1.0 / 6.0 {
        (c, x, 0.0)
    } else if h < 2.0 / 6.0 {
        (x, c, 0.0)
    } else if h < 3.0 / 6.0 {
        (0.0, c, x)
    } else if h < 4.0 / 6.0 {
        (0.0, x, c)
    } else if h < 5.0 / 6.0 {
        (x, 0.0, c)
    } else {
        (c, 0.0, x)
    };
    (
        ((r + m) * 255.0).round() as u8,
        ((g + m) * 255.0).round() as u8,
        ((b + m) * 255.0).round() as u8,
    )
}

/// Parse a length: `12px`, `50%`, `1.5em`, `2rem`, `10vw`, `calc(...)`,
/// `0`, or `auto`. `em` is relative to `font_size`; `%` stays a
/// percent (resolved against the containing block at layout time);
/// `vw`/`vh`/`vmin`/`vmax` resolve against the viewport now.
pub fn parse_length(
    value: &str,
    font_size: f32,
    containing: f32,
    ctx: &StyleCtx,
) -> Option<Length> {
    let v = value.trim().to_ascii_lowercase();
    if v == "auto" {
        return Some(Length::Auto);
    }
    if let Some(inner) = v
        .strip_prefix("calc(")
        .and_then(|s| s.strip_suffix(')'))
    {
        let px = eval_calc(inner, font_size, containing, ctx)?;
        return Some(Length::Px(px));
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
    if let Some(rem) = v.strip_suffix("rem") {
        return rem
            .trim()
            .parse::<f32>()
            .ok()
            .map(|n| Length::Px(n * ROOT_FONT_SIZE));
    }
    if let Some(pt) = v.strip_suffix("pt") {
        return pt
            .trim()
            .parse::<f32>()
            .ok()
            .map(|n| Length::Px(n * 96.0 / 72.0));
    }
    if let Some(vw) = v.strip_suffix("vw") {
        return vw
            .trim()
            .parse::<f32>()
            .ok()
            .map(|n| Length::Px(n * ctx.viewport_width / 100.0));
    }
    if let Some(vh) = v.strip_suffix("vh") {
        return vh
            .trim()
            .parse::<f32>()
            .ok()
            .map(|n| Length::Px(n * ctx.viewport_height / 100.0));
    }
    if let Some(vmin) = v.strip_suffix("vmin") {
        let m = ctx.viewport_width.min(ctx.viewport_height);
        return vmin
            .trim()
            .parse::<f32>()
            .ok()
            .map(|n| Length::Px(n * m / 100.0));
    }
    if let Some(vmax) = v.strip_suffix("vmax") {
        let m = ctx.viewport_width.max(ctx.viewport_height);
        return vmax
            .trim()
            .parse::<f32>()
            .ok()
            .map(|n| Length::Px(n * m / 100.0));
    }
    // Bare zero is valid; other bare numbers are not lengths.
    if v == "0" {
        return Some(Length::Px(0.0));
    }
    None
}

/// Evaluate a `calc()` expression to pixels. Supports `+ - * /`,
/// parentheses, and `px`/`%`/`em`/`rem`/`vw`/`vh`/`vmin`/`vmax`
/// operands. `%` resolves against `containing`; one side of `*`/`/`
/// must be unitless.
fn eval_calc(expr: &str, font_size: f32, containing: f32, ctx: &StyleCtx) -> Option<f32> {
    let tokens = tokenize_calc(expr)?;
    let mut pos = 0usize;
    let value = parse_calc_expr(&tokens, &mut pos, font_size, containing, ctx)?;
    if pos != tokens.len() {
        return None;
    }
    Some(value)
}

#[derive(Clone, Debug, PartialEq)]
enum CalcToken {
    Num(f32, String), // value + unit ("" = unitless)
    Op(char),
    LParen,
    RParen,
}

fn tokenize_calc(expr: &str) -> Option<Vec<CalcToken>> {
    let chars: Vec<char> = expr.chars().collect();
    let mut out = Vec::new();
    let mut i = 0usize;
    while i < chars.len() {
        let c = chars[i];
        if c.is_whitespace() {
            i += 1;
        } else if c == '(' {
            out.push(CalcToken::LParen);
            i += 1;
        } else if c == ')' {
            out.push(CalcToken::RParen);
            i += 1;
        } else if "+-*/".contains(c) {
            out.push(CalcToken::Op(c));
            i += 1;
        } else if c.is_ascii_digit() || c == '.' {
            let start = i;
            while i < chars.len() && (chars[i].is_ascii_digit() || chars[i] == '.') {
                i += 1;
            }
            let num: f32 = expr[start..i].parse().ok()?;
            let ustart = i;
            while i < chars.len() && chars[i].is_ascii_alphabetic() {
                i += 1;
            }
            let unit = if i == ustart {
                String::new()
            } else if &expr[ustart..i] == "%" {
                "%".to_string()
            } else {
                expr[ustart..i].to_string()
            };
            // `%` is not alphabetic, handle it here.
            if i < chars.len() && chars[i] == '%' {
                i += 1;
                out.push(CalcToken::Num(num, "%".to_string()));
            } else {
                out.push(CalcToken::Num(num, unit));
            }
        } else {
            return None;
        }
    }
    Some(out)
}

fn calc_operand(
    value: f32,
    unit: &str,
    font_size: f32,
    containing: f32,
    ctx: &StyleCtx,
) -> Option<f32> {
    match unit {
        "" => Some(value),
        "px" => Some(value),
        "%" => Some(containing * value / 100.0),
        "em" => Some(value * font_size),
        "rem" => Some(value * ROOT_FONT_SIZE),
        "pt" => Some(value * 96.0 / 72.0),
        "vw" => Some(value * ctx.viewport_width / 100.0),
        "vh" => Some(value * ctx.viewport_height / 100.0),
        "vmin" => Some(value * ctx.viewport_width.min(ctx.viewport_height) / 100.0),
        "vmax" => Some(value * ctx.viewport_width.max(ctx.viewport_height) / 100.0),
        _ => None,
    }
}

fn parse_calc_expr(
    tokens: &[CalcToken],
    pos: &mut usize,
    font_size: f32,
    containing: f32,
    ctx: &StyleCtx,
) -> Option<f32> {
    let mut value = parse_calc_term(tokens, pos, font_size, containing, ctx)?;
    while *pos < tokens.len() {
        match tokens[*pos] {
            CalcToken::Op('+') => {
                *pos += 1;
                value += parse_calc_term(tokens, pos, font_size, containing, ctx)?;
            }
            CalcToken::Op('-') => {
                *pos += 1;
                value -= parse_calc_term(tokens, pos, font_size, containing, ctx)?;
            }
            _ => break,
        }
    }
    Some(value)
}

fn parse_calc_term(
    tokens: &[CalcToken],
    pos: &mut usize,
    font_size: f32,
    containing: f32,
    ctx: &StyleCtx,
) -> Option<f32> {
    let mut value = parse_calc_factor(tokens, pos, font_size, containing, ctx)?;
    while *pos < tokens.len() {
        match tokens[*pos] {
            CalcToken::Op('*') => {
                *pos += 1;
                value *= parse_calc_factor(tokens, pos, font_size, containing, ctx)?;
            }
            CalcToken::Op('/') => {
                *pos += 1;
                let d = parse_calc_factor(tokens, pos, font_size, containing, ctx)?;
                if d == 0.0 {
                    return None;
                }
                value /= d;
            }
            _ => break,
        }
    }
    Some(value)
}

fn parse_calc_factor(
    tokens: &[CalcToken],
    pos: &mut usize,
    font_size: f32,
    containing: f32,
    ctx: &StyleCtx,
) -> Option<f32> {
    match tokens.get(*pos)? {
        CalcToken::Num(n, unit) => {
            *pos += 1;
            calc_operand(*n, unit, font_size, containing, ctx)
        }
        CalcToken::Op('-') => {
            *pos += 1;
            Some(-parse_calc_factor(tokens, pos, font_size, containing, ctx)?)
        }
        CalcToken::LParen => {
            *pos += 1;
            let v = parse_calc_expr(tokens, pos, font_size, containing, ctx)?;
            match tokens.get(*pos)? {
                CalcToken::RParen => {
                    *pos += 1;
                    Some(v)
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Parse a font size: lengths, keywords, or `%`/`em` of the parent size.
pub fn parse_font_size(value: &str, parent_size: f32, ctx: &StyleCtx) -> Option<f32> {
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
    parse_length(&v, parent_size, parent_size, ctx)
        .and_then(|l| l.resolve(parent_size).filter(|px| *px > 0.0))
}

/// Parse a 1–4 value box shorthand (`margin`/`padding`) into
/// [top, right, bottom, left] lengths. `%` stays a percent and is
/// resolved against the containing block at layout time.
fn parse_box_shorthand(value: &str, font_size: f32, ctx: &StyleCtx) -> [Length; 4] {
    let parts: Vec<Length> = value
        .split_whitespace()
        .map(|p| parse_length(p, font_size, 0.0, ctx).unwrap_or(Length::Px(0.0)))
        .collect();
    match parts.len() {
        0 => [Length::Px(0.0); 4],
        1 => [parts[0]; 4],
        2 => [parts[0], parts[1], parts[0], parts[1]],
        3 => [parts[0], parts[1], parts[2], parts[1]],
        _ => [parts[0], parts[1], parts[2], parts[3]],
    }
}

/// Split a value on top-level whitespace (ignoring whitespace inside
/// parentheses), e.g. for `grid-template-columns`.
fn split_top_level(value: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut depth = 0i32;
    for c in value.chars() {
        match c {
            '(' => {
                depth += 1;
                cur.push(c);
            }
            ')' => {
                depth -= 1;
                cur.push(c);
            }
            c if c.is_whitespace() && depth == 0 => {
                if !cur.is_empty() {
                    out.push(std::mem::take(&mut cur));
                }
            }
            c => cur.push(c),
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

/// Parse `grid-template-columns` / `grid-template-rows` into track sizes.
/// `repeat(n, ...)` is expanded; `repeat(auto-fill/auto-fit, ...)` is
/// treated as a single repetition (the count depends on layout);
/// `minmax(a, b)` uses `b` (the max); `fit-content(...)` becomes
/// `MaxContent`.
pub fn parse_track_list(value: &str, font_size: f32, ctx: &StyleCtx) -> Vec<TrackSize> {
    let mut out = Vec::new();
    for token in split_top_level(value) {
        let lower = token.to_ascii_lowercase();
        if let Some(inner) = lower
            .strip_prefix("repeat(")
            .and_then(|s| s.strip_suffix(')'))
        {
            let (count_s, tracks_s) = match inner.split_once(',') {
                Some((a, b)) => (a.trim(), b.trim()),
                None => continue,
            };
            let count: usize = match count_s {
                "auto-fill" | "auto-fit" => 1,
                other => other.parse().unwrap_or(1),
            };
            let inner_tracks = parse_track_list(tracks_s, font_size, ctx);
            for _ in 0..count {
                out.extend(inner_tracks.iter().cloned());
            }
        } else if let Some(inner) = lower
            .strip_prefix("minmax(")
            .and_then(|s| s.strip_suffix(')'))
        {
            // Use the max (second) argument.
            if let Some((_, max)) = inner.split_once(',') {
                out.extend(parse_track_list(max.trim(), font_size, ctx));
            }
        } else if lower.starts_with("fit-content(") {
            out.push(TrackSize::MaxContent);
        } else if lower == "auto" {
            out.push(TrackSize::Auto);
        } else if lower == "min-content" {
            out.push(TrackSize::MinContent);
        } else if lower == "max-content" {
            out.push(TrackSize::MaxContent);
        } else if let Some(fr) = lower.strip_suffix("fr") {
            if let Ok(n) = fr.parse::<f32>() {
                out.push(TrackSize::Fr(n));
            }
        } else if let Some(l) = parse_length(&token, font_size, 0.0, ctx) {
            match l {
                Length::Px(px) => out.push(TrackSize::Px(px)),
                Length::Percent(p) => out.push(TrackSize::Percent(p)),
                Length::Auto => out.push(TrackSize::Auto),
            }
        }
    }
    out
}

/// Parse a `grid-column` / `grid-row` value into
/// (start line, end line, span). `"1 / 3"` → (Some(1), Some(3), 1);
/// `"span 2"` → (None, None, 2); `"1"` → (Some(1), None, 1).
pub fn parse_grid_line(value: &str) -> (Option<i32>, Option<i32>, i32) {
    let parts: Vec<&str> = value.split('/').map(|p| p.trim()).collect();
    let parse_part = |p: &str| -> (Option<i32>, i32) {
        let lower = p.to_ascii_lowercase();
        if let Some(n) = lower.strip_prefix("span") {
            (None, n.trim().parse().unwrap_or(1))
        } else if let Ok(n) = lower.parse::<i32>() {
            (Some(n), 1)
        } else {
            (None, 1)
        }
    };
    match parts.len() {
        1 => {
            let (start, span) = parse_part(parts[0]);
            (start, None, span)
        }
        _ => {
            let (start, span1) = parse_part(parts[0]);
            let (end, span2) = parse_part(parts[1]);
            let span = if span1 > 1 {
                span1
            } else {
                span2
            };
            (start, end, span)
        }
    }
}

/// Resolve `var(--name)` / `var(--name, fallback)` in a declaration
/// value using the element's custom properties (inherited + already
/// applied). Nested `var()` is resolved by repeated passes.
pub fn resolve_vars(value: &str, vars: &HashMap<String, String>) -> String {
    let mut current = value.to_string();
    for _ in 0..10 {
        let Some(idx) = current.find("var(") else {
            break;
        };
        // Find the matching close paren.
        let bytes = current.as_bytes();
        let mut depth = 0i32;
        let mut end = None;
        for (i, &b) in bytes.iter().enumerate().skip(idx + 3) {
            match b {
                b'(' => depth += 1,
                b')' => {
                    depth -= 1;
                    if depth == 0 {
                        end = Some(i);
                        break;
                    }
                }
                _ => {}
            }
        }
        let Some(end) = end else { break };
        let inner = &current[idx + 4..end];
        // Split on the first top-level comma.
        let mut comma = None;
        let mut d = 0i32;
        for (i, c) in inner.char_indices() {
            match c {
                '(' => d += 1,
                ')' => d -= 1,
                ',' if d == 0 => {
                    comma = Some(i);
                    break;
                }
                _ => {}
            }
        }
        let (name, fallback) = match comma {
            Some(c) => (inner[..c].trim(), Some(inner[c + 1..].trim())),
            None => (inner.trim(), None),
        };
        let replacement = if name.starts_with("--") {
            match vars.get(name) {
                Some(v) => v.clone(),
                None => fallback.unwrap_or("").to_string(),
            }
        } else {
            fallback.unwrap_or("").to_string()
        };
        current.replace_range(idx..=end, &replacement);
    }
    current
}

// ---------------------------------------------------------------------------
// Computed styles + cascade.
// ---------------------------------------------------------------------------

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Display {
    Block,
    Inline,
    None,
    Flex,
    Grid,
    Table,
    TableRowGroup,
    TableHeaderGroup,
    TableFooterGroup,
    TableRow,
    TableCell,
    TableColumnGroup,
    TableColumn,
    TableCaption,
    InlineTable,
}

/// `float: left | right | none`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Float {
    None,
    Left,
    Right,
}

/// `clear: none | left | right | both`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Clear {
    None,
    Left,
    Right,
    Both,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextAlign {
    Left,
    Center,
    Right,
    Justify,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlexDirection {
    Row,
    RowReverse,
    Column,
    ColumnReverse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum FlexWrap {
    NoWrap,
    Wrap,
    WrapReverse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum JustifyContent {
    FlexStart,
    FlexEnd,
    Center,
    SpaceBetween,
    SpaceAround,
    SpaceEvenly,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlignItems {
    Stretch,
    FlexStart,
    FlexEnd,
    Center,
    Baseline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AlignContent {
    Stretch,
    FlexStart,
    FlexEnd,
    Center,
    SpaceBetween,
    SpaceAround,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BoxSizing {
    ContentBox,
    BorderBox,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Position {
    Static,
    Relative,
    Absolute,
    Fixed,
    Sticky,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Overflow {
    Visible,
    Hidden,
    Scroll,
    Auto,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Visibility {
    Visible,
    Hidden,
    Collapse,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WhiteSpace {
    Normal,
    Pre,
    NoWrap,
    PreWrap,
    PreLine,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum TextDecoration {
    None,
    Underline,
    LineThrough,
    Overline,
}

/// `object-fit`: how a replaced element (`<img>`) fills its box.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ObjectFit {
    Fill,
    Contain,
    Cover,
    None,
    ScaleDown,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GridAutoFlow {
    Row,
    Column,
}

/// The resolved style of one element, as the layout pass consumes it.
#[derive(Clone, Debug)]
pub struct ComputedStyle {
    pub display: Display,
    pub color: Rgba,
    pub background: Option<Rgba>,
    pub font_size: f32,
    pub font_weight: u16,
    pub font_family: String,
    pub line_height: f32,
    pub width: Length,
    pub height: Length,
    pub min_width: Length,
    pub max_width: Length,
    pub min_height: Length,
    pub max_height: Length,
    /// [top, right, bottom, left] — `%` resolved at layout time.
    pub margin: [Length; 4],
    /// [top, right, bottom, left] — `%` resolved at layout time.
    pub padding: [Length; 4],
    /// [top, right, bottom, left] (px only — `%` is invalid here).
    pub border_width: [f32; 4],
    pub border_color: Rgba,
    pub text_align: TextAlign,
    pub box_sizing: BoxSizing,
    pub position: Position,
    pub left: Length,
    pub top: Length,
    pub right: Length,
    pub bottom: Length,
    pub z_index: i32,
    pub overflow: Overflow,
    pub visibility: Visibility,
    pub opacity: f32,
    pub white_space: WhiteSpace,
    pub text_decoration: TextDecoration,
    pub object_fit: ObjectFit,
    // Flexbox.
    pub flex_direction: FlexDirection,
    pub flex_wrap: FlexWrap,
    pub justify_content: JustifyContent,
    pub align_items: AlignItems,
    /// Per-item override of the container's `align-items` (`align-self`).
    pub align_self: Option<AlignItems>,
    pub align_content: AlignContent,
    pub flex_grow: f32,
    pub flex_shrink: f32,
    pub flex_basis: Length,
    pub order: i32,
    pub gap_row: Length,
    pub gap_column: Length,
    // Grid.
    pub grid_template_columns: Vec<TrackSize>,
    pub grid_template_rows: Vec<TrackSize>,
    pub grid_auto_columns: Vec<TrackSize>,
    pub grid_auto_rows: Vec<TrackSize>,
    pub grid_column_start: Option<i32>,
    pub grid_column_end: Option<i32>,
    pub grid_column_span: i32,
    pub grid_row_start: Option<i32>,
    pub grid_row_end: Option<i32>,
    pub grid_row_span: i32,
    pub grid_auto_flow: GridAutoFlow,
    /// `float` — not inherited; `None` unless a rule sets it.
    pub float: Float,
    /// `clear` — not inherited; `None` unless a rule sets it.
    pub clear: Clear,
    /// CSS custom properties (`--*`), inherited from the parent.
    pub vars: HashMap<String, String>,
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
            font_family: String::new(),
            line_height: 16.0 * 1.2,
            width: Length::Auto,
            height: Length::Auto,
            min_width: Length::Auto,
            max_width: Length::Auto,
            min_height: Length::Auto,
            max_height: Length::Auto,
            margin: [Length::Px(0.0); 4],
            padding: [Length::Px(0.0); 4],
            border_width: [0.0; 4],
            border_color: Rgba::BLACK,
            text_align: TextAlign::Left,
            box_sizing: BoxSizing::ContentBox,
            position: Position::Static,
            left: Length::Auto,
            top: Length::Auto,
            right: Length::Auto,
            bottom: Length::Auto,
            z_index: 0,
            overflow: Overflow::Visible,
            visibility: Visibility::Visible,
            opacity: 1.0,
            white_space: WhiteSpace::Normal,
            text_decoration: TextDecoration::None,
            object_fit: ObjectFit::Fill,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::NoWrap,
            justify_content: JustifyContent::FlexStart,
            align_items: AlignItems::Stretch,
            align_self: None,
            align_content: AlignContent::Stretch,
            flex_grow: 0.0,
            flex_shrink: 1.0,
            flex_basis: Length::Auto,
            order: 0,
            gap_row: Length::Px(0.0),
            gap_column: Length::Px(0.0),
            grid_template_columns: Vec::new(),
            grid_template_rows: Vec::new(),
            grid_auto_columns: Vec::new(),
            grid_auto_rows: Vec::new(),
            grid_column_start: None,
            grid_column_end: None,
            grid_column_span: 1,
            grid_row_start: None,
            grid_row_end: None,
            grid_row_span: 1,
            grid_auto_flow: GridAutoFlow::Row,
            float: Float::None,
            clear: Clear::None,
            vars: HashMap::new(),
        }
    }

    /// A fresh style inheriting the inheritable properties from `parent`.
    fn inherit_from(parent: &ComputedStyle) -> Self {
        let mut style = ComputedStyle {
            display: Display::Inline, // overridden by UA defaults / rules
            color: parent.color,
            background: None,
            font_size: parent.font_size,
            font_weight: parent.font_weight,
            font_family: parent.font_family.clone(),
            line_height: parent.line_height,
            width: Length::Auto,
            height: Length::Auto,
            min_width: Length::Auto,
            max_width: Length::Auto,
            min_height: Length::Auto,
            max_height: Length::Auto,
            margin: [Length::Px(0.0); 4],
            padding: [Length::Px(0.0); 4],
            border_width: [0.0; 4],
            border_color: parent.color,
            text_align: parent.text_align,
            box_sizing: parent.box_sizing,
            position: Position::Static,
            left: Length::Auto,
            top: Length::Auto,
            right: Length::Auto,
            bottom: Length::Auto,
            z_index: 0,
            overflow: Overflow::Visible,
            visibility: parent.visibility,
            opacity: 1.0,
            white_space: parent.white_space,
            text_decoration: parent.text_decoration,
            object_fit: ObjectFit::Fill,
            flex_direction: FlexDirection::Row,
            flex_wrap: FlexWrap::NoWrap,
            justify_content: JustifyContent::FlexStart,
            align_items: AlignItems::Stretch,
            align_self: None,
            align_content: AlignContent::Stretch,
            flex_grow: 0.0,
            flex_shrink: 1.0,
            flex_basis: Length::Auto,
            order: 0,
            gap_row: Length::Px(0.0),
            gap_column: Length::Px(0.0),
            grid_template_columns: Vec::new(),
            grid_template_rows: Vec::new(),
            grid_auto_columns: Vec::new(),
            grid_auto_rows: Vec::new(),
            grid_column_start: None,
            grid_column_end: None,
            grid_column_span: 1,
            grid_row_start: None,
            grid_row_end: None,
            grid_row_span: 1,
            grid_auto_flow: GridAutoFlow::Row,
            float: Float::None,
            clear: Clear::None,
            vars: parent.vars.clone(),
        };
        // `line-height` inherits as a factor in real CSS; we keep the
        // parent's absolute value and let `line-height` declarations
        // override it (close enough for this engine).
        style.line_height = parent.line_height;
        style
    }

    /// Resolve a length against a containing-block size, honouring
    /// `box-sizing` for width/height (callers pass the border-box
    /// size; content-box subtracts padding/border — done in layout).
    pub fn resolve_margin(&self, side: usize, containing: f32) -> f32 {
        resolve_len(self.margin[side], containing)
    }

    pub fn resolve_padding(&self, side: usize, containing: f32) -> f32 {
        resolve_len(self.padding[side], containing)
    }
}

/// Small user-agent defaults, so unstyled pages look like pages
/// (block elements stack, headings are big, links are blue).
fn apply_ua_defaults(style: &mut ComputedStyle, tag: &str) {
    // Non-rendered elements: their contents must never paint (otherwise
    // raw CSS/JS source shows up as page text).
    match tag {
        "head" | "title" | "style" | "script" | "meta" | "link" | "base" | "noscript"
        | "template" => {
            style.display = Display::None;
            return;
        }
        _ => {}
    }
    let block_tags = [
        "html", "body", "div", "p", "h1", "h2", "h3", "h4", "h5", "h6", "ul", "ol", "li",
        "dl", "dt", "dd", "section", "article", "header", "footer", "nav", "main", "aside",
        "form", "blockquote", "pre", "figure", "figcaption", "hr", "details", "summary",
        "address", "fieldset", "legend", "center", "menu", "search", "hgroup", "marquee",
    ];
    if block_tags.contains(&tag) {
        style.display = Display::Block;
    }
    // `<center>` centres its inline content (and any definite-width
    // table, via the legacy table-centring rule in layout).
    if tag == "center" {
        style.text_align = TextAlign::Center;
    }
    // Tables get their real table displays (laid out by layout_table).
    match tag {
        "table" => style.display = Display::Table,
        "thead" => style.display = Display::TableHeaderGroup,
        "tbody" => style.display = Display::TableRowGroup,
        "tfoot" => style.display = Display::TableFooterGroup,
        "tr" => style.display = Display::TableRow,
        "td" | "th" => style.display = Display::TableCell,
        "caption" => style.display = Display::TableCaption,
        "colgroup" => style.display = Display::TableColumnGroup,
        "col" => style.display = Display::TableColumn,
        _ => {}
    }
    match tag {
        "h1" => {
            style.font_size = 32.0;
            style.font_weight = 700;
            style.margin = [Length::Px(21.0), Length::Px(0.0), Length::Px(21.0), Length::Px(0.0)];
        }
        "h2" => {
            style.font_size = 24.0;
            style.font_weight = 700;
            style.margin = [Length::Px(19.0), Length::Px(0.0), Length::Px(19.0), Length::Px(0.0)];
        }
        "h3" => {
            style.font_size = 18.72;
            style.font_weight = 700;
            style.margin = [Length::Px(18.0), Length::Px(0.0), Length::Px(18.0), Length::Px(0.0)];
        }
        "h4" => {
            style.font_size = 16.0;
            style.font_weight = 700;
            style.margin = [Length::Px(16.0), Length::Px(0.0), Length::Px(16.0), Length::Px(0.0)];
        }
        "h5" => {
            style.font_size = 13.28;
            style.font_weight = 700;
            style.margin = [Length::Px(13.0), Length::Px(0.0), Length::Px(13.0), Length::Px(0.0)];
        }
        "h6" => {
            style.font_size = 10.72;
            style.font_weight = 700;
            style.margin = [Length::Px(10.0), Length::Px(0.0), Length::Px(10.0), Length::Px(0.0)];
        }
        "p" => {
            style.margin = [Length::Px(16.0), Length::Px(0.0), Length::Px(16.0), Length::Px(0.0)]
        }
        "body" => style.margin = [Length::Px(8.0); 4],
        "a" => style.color = Rgba(0, 0, 238, 255),
        "ul" | "ol" => {
            style.padding = [
                Length::Px(0.0),
                Length::Px(0.0),
                Length::Px(0.0),
                Length::Px(40.0),
            ];
            style.margin = [Length::Px(16.0), Length::Px(0.0), Length::Px(16.0), Length::Px(0.0)];
        }
        "li" => style.display = Display::Block,
        "b" | "strong" => style.font_weight = 700,
        "i" | "em" => {}
        "pre" | "code" => {}
        "img" | "video" | "canvas" | "svg" | "audio" | "input" | "select" | "textarea"
        | "button" => style.display = Display::Inline,
        // Table cells: a little padding like browsers; `th` is bold.
        "td" | "th" => {
            style.padding = [
                Length::Px(1.0),
                Length::Px(1.0),
                Length::Px(1.0),
                Length::Px(1.0),
            ];
            if tag == "th" {
                style.font_weight = 700;
            }
        }
        _ => {}
    }
}

/// Apply one declaration to a computed style. Unknown properties are
/// ignored (as in browsers). `ctx` is needed for length resolution
/// (`vw`, `calc`, …).
fn apply_declaration(style: &mut ComputedStyle, name: &str, value: &str, ctx: &StyleCtx) {
    // Custom properties (`--*`) are stored, not applied.
    if let Some(var_name) = name.strip_prefix("--") {
        if !var_name.is_empty() {
            style
                .vars
                .insert(format!("--{var_name}"), value.trim().to_string());
        }
        return;
    }
    let value = resolve_vars(value, &style.vars);
    let value = value.as_str();
    let font_size = style.font_size;
    let len = |v: &str| parse_length(v, font_size, 0.0, ctx);
    match name {
        "display" => {
            style.display = match value.trim().to_ascii_lowercase().as_str() {
                "block" | "inline-block" | "list-item" | "contents" => Display::Block,
                "flex" | "inline-flex" => Display::Flex,
                "grid" | "inline-grid" => Display::Grid,
                "table" => Display::Table,
                "inline-table" => Display::InlineTable,
                "table-row-group" => Display::TableRowGroup,
                "table-header-group" => Display::TableHeaderGroup,
                "table-footer-group" => Display::TableFooterGroup,
                "table-row" => Display::TableRow,
                "table-cell" => Display::TableCell,
                "table-column-group" => Display::TableColumnGroup,
                "table-column" => Display::TableColumn,
                "table-caption" => Display::TableCaption,
                "none" => Display::None,
                _ => Display::Inline,
            }
        }
        "float" => {
            style.float = match value.trim().to_ascii_lowercase().as_str() {
                "left" => Float::Left,
                "right" => Float::Right,
                _ => Float::None,
            }
        }
        "clear" => {
            style.clear = match value.trim().to_ascii_lowercase().as_str() {
                "left" => Clear::Left,
                "right" => Clear::Right,
                "both" => Clear::Both,
                _ => Clear::None,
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
            if let Some(px) = parse_font_size(value, font_size, ctx) {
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
        "font-family" => style.font_family = value.trim().to_string(),
        "font" => {
            // `font: <style> <weight> <size>[/<line-height>] <family>`
            // — find the size token, take weight before it, family after.
            let tokens: Vec<&str> = value.split_whitespace().collect();
            for (i, tok) in tokens.iter().enumerate() {
                let (size_tok, line_tok) = match tok.split_once('/') {
                    Some((s, l)) => (s, Some(l)),
                    None => (*tok, None),
                };
                if let Some(px) = parse_font_size(size_tok, font_size, ctx) {
                    style.font_size = px;
                    if let Some(l) = line_tok {
                        if let Ok(n) = l.parse::<f32>() {
                            style.line_height = n * px;
                        }
                    }
                    for prev in &tokens[..i] {
                        match prev.to_ascii_lowercase().as_str() {
                            "bold" => style.font_weight = 700,
                            "normal" => style.font_weight = 400,
                            _ => {
                                if let Ok(n) = prev.parse::<u16>() {
                                    style.font_weight = n;
                                }
                            }
                        }
                    }
                    if i + 1 < tokens.len() {
                        style.font_family = tokens[i + 1..].join(" ");
                    }
                    break;
                }
            }
        }
        "line-height" => {
            let v = value.trim().to_ascii_lowercase();
            if v == "normal" {
                style.line_height = style.font_size * 1.2;
            } else if let Ok(n) = v.parse::<f32>() {
                style.line_height = n * style.font_size;
            } else if let Some(pct) = v.strip_suffix('%') {
                if let Ok(n) = pct.trim().parse::<f32>() {
                    style.line_height = style.font_size * n / 100.0;
                }
            } else if let Some(Length::Px(px)) = parse_length(&v, style.font_size, 0.0, ctx) {
                style.line_height = px;
            }
        }
        "width" => {
            if let Some(l) = len(value) {
                style.width = l;
            }
        }
        "height" => {
            if let Some(l) = len(value) {
                style.height = l;
            }
        }
        "min-width" => {
            if let Some(l) = len(value) {
                style.min_width = l;
            }
        }
        "max-width" => {
            if let Some(l) = len(value) {
                style.max_width = l;
            }
        }
        "min-height" => {
            if let Some(l) = len(value) {
                style.min_height = l;
            }
        }
        "max-height" => {
            if let Some(l) = len(value) {
                style.max_height = l;
            }
        }
        "margin" => style.margin = parse_box_shorthand(value, font_size, ctx),
        "margin-top" => {
            if let Some(l) = len(value) {
                style.margin[0] = l;
            }
        }
        "margin-right" => {
            if let Some(l) = len(value) {
                style.margin[1] = l;
            }
        }
        "margin-bottom" => {
            if let Some(l) = len(value) {
                style.margin[2] = l;
            }
        }
        "margin-left" => {
            if let Some(l) = len(value) {
                style.margin[3] = l;
            }
        }
        "padding" => style.padding = parse_box_shorthand(value, font_size, ctx),
        "padding-top" => {
            if let Some(l) = len(value) {
                style.padding[0] = l;
            }
        }
        "padding-right" => {
            if let Some(l) = len(value) {
                style.padding[1] = l;
            }
        }
        "padding-bottom" => {
            if let Some(l) = len(value) {
                style.padding[2] = l;
            }
        }
        "padding-left" => {
            if let Some(l) = len(value) {
                style.padding[3] = l;
            }
        }
        "border" => {
            // `border: <width> <style> <color>` — take width + color.
            for token in value.split_whitespace() {
                if let Some(Length::Px(px)) = parse_length(token, font_size, 0.0, ctx) {
                    style.border_width = [px; 4];
                } else if let Some(c) = parse_color(token) {
                    style.border_color = c;
                }
            }
        }
        "border-width" => {
            style.border_width = parse_box_shorthand(value, font_size, ctx)
                .map(|l| resolve_len(l, f32::MAX));
        }
        "border-top-width" | "border-right-width" | "border-bottom-width"
        | "border-left-width" => {
            let idx = match name {
                "border-top-width" => 0,
                "border-right-width" => 1,
                "border-bottom-width" => 2,
                _ => 3,
            };
            if let Some(Length::Px(px)) = parse_length(value, font_size, 0.0, ctx) {
                style.border_width[idx] = px;
            }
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
                "justify" => TextAlign::Justify,
                _ => TextAlign::Left,
            }
        }
        "box-sizing" => {
            style.box_sizing = match value.trim().to_ascii_lowercase().as_str() {
                "border-box" => BoxSizing::BorderBox,
                _ => BoxSizing::ContentBox,
            }
        }
        "position" => {
            style.position = match value.trim().to_ascii_lowercase().as_str() {
                "relative" => Position::Relative,
                "absolute" => Position::Absolute,
                "fixed" => Position::Fixed,
                "sticky" => Position::Sticky,
                _ => Position::Static,
            }
        }
        "left" => {
            if let Some(l) = len(value) {
                style.left = l;
            }
        }
        "top" => {
            if let Some(l) = len(value) {
                style.top = l;
            }
        }
        "right" => {
            if let Some(l) = len(value) {
                style.right = l;
            }
        }
        "bottom" => {
            if let Some(l) = len(value) {
                style.bottom = l;
            }
        }
        "z-index" => {
            if let Ok(n) = value.trim().parse::<i32>() {
                style.z_index = n;
            }
        }
        "overflow" => {
            style.overflow = match value.trim().to_ascii_lowercase().as_str() {
                "hidden" => Overflow::Hidden,
                "scroll" => Overflow::Scroll,
                "auto" => Overflow::Auto,
                _ => Overflow::Visible,
            }
        }
        "overflow-x" | "overflow-y" => {
            style.overflow = match value.trim().to_ascii_lowercase().as_str() {
                "hidden" => Overflow::Hidden,
                "scroll" => Overflow::Scroll,
                "auto" => Overflow::Auto,
                _ => Overflow::Visible,
            }
        }
        "visibility" => {
            style.visibility = match value.trim().to_ascii_lowercase().as_str() {
                "hidden" => Visibility::Hidden,
                "collapse" => Visibility::Collapse,
                _ => Visibility::Visible,
            }
        }
        "opacity" => {
            if let Ok(n) = value.trim().parse::<f32>() {
                style.opacity = n.clamp(0.0, 1.0);
            }
        }
        "white-space" => {
            style.white_space = match value.trim().to_ascii_lowercase().as_str() {
                "pre" => WhiteSpace::Pre,
                "nowrap" => WhiteSpace::NoWrap,
                "pre-wrap" => WhiteSpace::PreWrap,
                "pre-line" => WhiteSpace::PreLine,
                _ => WhiteSpace::Normal,
            }
        }
        "object-fit" => {
            style.object_fit = match value.trim().to_ascii_lowercase().as_str() {
                "contain" => ObjectFit::Contain,
                "cover" => ObjectFit::Cover,
                "none" => ObjectFit::None,
                "scale-down" => ObjectFit::ScaleDown,
                _ => ObjectFit::Fill,
            }
        }
        "text-decoration" => {
            let v = value.trim().to_ascii_lowercase();
            if v.contains("underline") {
                style.text_decoration = TextDecoration::Underline;
            } else if v.contains("line-through") {
                style.text_decoration = TextDecoration::LineThrough;
            } else if v.contains("overline") {
                style.text_decoration = TextDecoration::Overline;
            } else if v == "none" {
                style.text_decoration = TextDecoration::None;
            }
        }
        // --- Flexbox ---
        "flex-direction" => {
            style.flex_direction = match value.trim().to_ascii_lowercase().as_str() {
                "row-reverse" => FlexDirection::RowReverse,
                "column" => FlexDirection::Column,
                "column-reverse" => FlexDirection::ColumnReverse,
                _ => FlexDirection::Row,
            }
        }
        "flex-wrap" => {
            style.flex_wrap = match value.trim().to_ascii_lowercase().as_str() {
                "wrap" => FlexWrap::Wrap,
                "wrap-reverse" => FlexWrap::WrapReverse,
                _ => FlexWrap::NoWrap,
            }
        }
        "justify-content" => {
            style.justify_content = match value.trim().to_ascii_lowercase().as_str() {
                "flex-end" | "end" => JustifyContent::FlexEnd,
                "center" => JustifyContent::Center,
                "space-between" => JustifyContent::SpaceBetween,
                "space-around" => JustifyContent::SpaceAround,
                "space-evenly" => JustifyContent::SpaceEvenly,
                _ => JustifyContent::FlexStart,
            }
        }
        "align-items" => {
            style.align_items = match value.trim().to_ascii_lowercase().as_str() {
                "flex-start" | "start" => AlignItems::FlexStart,
                "flex-end" | "end" => AlignItems::FlexEnd,
                "center" => AlignItems::Center,
                "baseline" => AlignItems::Baseline,
                _ => AlignItems::Stretch,
            }
        }
        "align-content" => {
            style.align_content = match value.trim().to_ascii_lowercase().as_str() {
                "flex-start" | "start" => AlignContent::FlexStart,
                "flex-end" | "end" => AlignContent::FlexEnd,
                "center" => AlignContent::Center,
                "space-between" => AlignContent::SpaceBetween,
                "space-around" => AlignContent::SpaceAround,
                _ => AlignContent::Stretch,
            }
        }
        "align-self" => {
            // Per-item override of the container's align-items.
            style.align_self = match value.trim().to_ascii_lowercase().as_str() {
                "flex-start" | "start" => Some(AlignItems::FlexStart),
                "flex-end" | "end" => Some(AlignItems::FlexEnd),
                "center" => Some(AlignItems::Center),
                "baseline" => Some(AlignItems::Baseline),
                "stretch" => Some(AlignItems::Stretch),
                _ => None,
            }
        }
        "flex-grow" => {
            if let Ok(n) = value.trim().parse::<f32>() {
                style.flex_grow = n.max(0.0);
            }
        }
        "flex-shrink" => {
            if let Ok(n) = value.trim().parse::<f32>() {
                style.flex_shrink = n.max(0.0);
            }
        }
        "flex-basis" => {
            if let Some(l) = len(value) {
                style.flex_basis = l;
            }
        }
        "flex" => {
            // `flex: <grow> <shrink> <basis>` / `flex: none` / `flex: auto`
            let v = value.trim().to_ascii_lowercase();
            if v == "none" {
                style.flex_grow = 0.0;
                style.flex_shrink = 0.0;
                style.flex_basis = Length::Auto;
            } else if v == "auto" {
                style.flex_grow = 1.0;
                style.flex_shrink = 1.0;
                style.flex_basis = Length::Auto;
            } else {
                let parts: Vec<&str> = v.split_whitespace().collect();
                if let Some(g) = parts.first().and_then(|p| p.parse::<f32>().ok()) {
                    style.flex_grow = g.max(0.0);
                }
                if let Some(s) = parts.get(1).and_then(|p| p.parse::<f32>().ok()) {
                    style.flex_shrink = s.max(0.0);
                }
                if let Some(b) = parts.get(2).and_then(|p| len(p)) {
                    style.flex_basis = b;
                } else if parts.len() == 1 {
                    // `flex: 1` means grow 1, shrink 1, basis 0%.
                    style.flex_shrink = 1.0;
                    style.flex_basis = Length::Percent(0.0);
                }
            }
        }
        "order" => {
            if let Ok(n) = value.trim().parse::<i32>() {
                style.order = n;
            }
        }
        "gap" | "grid-gap" => {
            let parts: Vec<&str> = value.split_whitespace().collect();
            if let Some(r) = parts.first().and_then(|p| len(p)) {
                style.gap_row = r;
                style.gap_column = r;
            }
            if let Some(c) = parts.get(1).and_then(|p| len(p)) {
                style.gap_column = c;
            }
        }
        "row-gap" => {
            if let Some(l) = len(value) {
                style.gap_row = l;
            }
        }
        "column-gap" => {
            if let Some(l) = len(value) {
                style.gap_column = l;
            }
        }
        // --- Grid ---
        "grid-template-columns" => {
            style.grid_template_columns = parse_track_list(value, font_size, ctx)
        }
        "grid-template-rows" => {
            style.grid_template_rows = parse_track_list(value, font_size, ctx)
        }
        "grid-auto-columns" => {
            style.grid_auto_columns = parse_track_list(value, font_size, ctx)
        }
        "grid-auto-rows" => {
            style.grid_auto_rows = parse_track_list(value, font_size, ctx)
        }
        "grid-template" => {
            // `grid-template: rows / columns` — split on `/`.
            if let Some((rows, cols)) = value.split_once('/') {
                style.grid_template_rows = parse_track_list(rows, font_size, ctx);
                style.grid_template_columns = parse_track_list(cols, font_size, ctx);
            }
        }
        "grid-column" => {
            let (s, e, span) = parse_grid_line(value);
            style.grid_column_start = s;
            style.grid_column_end = e;
            style.grid_column_span = span;
        }
        "grid-row" => {
            let (s, e, span) = parse_grid_line(value);
            style.grid_row_start = s;
            style.grid_row_end = e;
            style.grid_row_span = span;
        }
        "grid-column-start" => {
            if let Ok(n) = value.trim().parse::<i32>() {
                style.grid_column_start = Some(n);
            }
        }
        "grid-column-end" => {
            if let Ok(n) = value.trim().parse::<i32>() {
                style.grid_column_end = Some(n);
            }
        }
        "grid-row-start" => {
            if let Ok(n) = value.trim().parse::<i32>() {
                style.grid_row_start = Some(n);
            }
        }
        "grid-row-end" => {
            if let Ok(n) = value.trim().parse::<i32>() {
                style.grid_row_end = Some(n);
            }
        }
        "grid-auto-flow" => {
            style.grid_auto_flow = match value.trim().to_ascii_lowercase().as_str() {
                "column" | "column dense" => GridAutoFlow::Column,
                "dense" => GridAutoFlow::Row,
                _ => GridAutoFlow::Row,
            }
        }
        _ => {}
    }
}

/// Compute the style of one element: UA defaults, then author rules
/// (cascade: specificity, then document order, `!important` last), then
/// the inline `style=""` attribute. Rules inside a `@media` block only
/// apply when the query matches the viewport in `ctx`.
pub fn compute_style(node: &Handle, parent: &ComputedStyle, ctx: &StyleCtx) -> ComputedStyle {
    let tag = dom::tag_name(node).unwrap_or_default();
    let mut style = ComputedStyle::inherit_from(parent);
    apply_ua_defaults(&mut style, &tag);
    apply_presentational_hints(&mut style, node, &tag);

    // Gather matching declarations across all sheets.
    let mut matched: Vec<(u32, usize, bool, &Declaration)> = Vec::new();
    let mut order = 0usize;
    for sheet in ctx.sheets {
        for rule in &sheet.rules {
            if let Some(media) = &rule.media {
                if !media.matches(ctx.viewport_width) {
                    order += 1;
                    continue;
                }
            }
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
        apply_declaration(&mut style, &decl.name.to_ascii_lowercase(), &decl.value, ctx);
    }

    // Inline style wins over everything (except `!important` author rules,
    // which we apply after — a simplification; see README).
    if let Some(inline) = dom::attr(node, "style") {
        let decls = parse_inline_style(&inline);
        for decl in decls.iter().filter(|d| !d.important) {
            apply_declaration(&mut style, &decl.name.to_ascii_lowercase(), &decl.value, ctx);
        }
        for decl in decls.iter().filter(|d| d.important) {
            apply_declaration(&mut style, &decl.name.to_ascii_lowercase(), &decl.value, ctx);
        }
    }

    style
}

/// Parse a presentational width/height attribute: `200`, `200px` or
/// `85%`.
fn parse_attr_length(value: &str) -> Option<Length> {
    let v = value.trim();
    if let Some(p) = v.strip_suffix('%') {
        return p.trim().parse::<f32>().ok().map(Length::Percent);
    }
    let v = v.strip_suffix("px").unwrap_or(v).trim();
    v.parse::<f32>().ok().map(Length::Px)
}

/// Old-style HTML presentational attributes behave like low-priority
/// author rules: `bgcolor`, `width`/`height` on table elements, and
/// `align` (centres a table, or sets text alignment on a cell). Author
/// CSS and inline style win because these are applied before the
/// cascade.
fn apply_presentational_hints(style: &mut ComputedStyle, node: &Handle, tag: &str) {
    if let Some(bg) = dom::attr(node, "bgcolor") {
        if let Some(c) = parse_color(&bg) {
            style.background = Some(c);
        }
    }
    if matches!(
        tag,
        "table" | "td" | "th" | "tr" | "col" | "colgroup" | "hr"
    ) {
        if let Some(w) = dom::attr(node, "width").and_then(|v| parse_attr_length(&v)) {
            style.width = w;
        }
        if let Some(h) = dom::attr(node, "height").and_then(|v| parse_attr_length(&v)) {
            style.height = h;
        }
    }
    // Legacy `<center><table width=...>`: the table box is centred, but
    // the `center` text alignment must not leak into the table's cells.
    if tag == "table" {
        if let Some(parent) = dom::parent(node) {
            if dom::tag_name(&parent).as_deref() == Some("center")
                && style.width != Length::Auto
            {
                style.margin[1] = Length::Auto;
                style.margin[3] = Length::Auto;
                style.text_align = TextAlign::Left;
            }
        }
    }
    if let Some(align) = dom::attr(node, "align") {
        let a = align.trim().to_ascii_lowercase();
        if tag == "table" && a == "center" {
            // `align=center` on a table centres the table box itself.
            style.margin[1] = Length::Auto;
            style.margin[3] = Length::Auto;
            style.text_align = TextAlign::Left;
        } else if matches!(
            tag,
            "td" | "th" | "tr" | "thead" | "tbody" | "tfoot" | "col" | "colgroup" | "div" | "p" | "h1" | "h2" | "h3" | "h4" | "h5" | "h6"
        ) {
            style.text_align = match a.as_str() {
                "center" => TextAlign::Center,
                "right" => TextAlign::Right,
                "justify" => TextAlign::Justify,
                _ => TextAlign::Left,
            };
        }
    }
}
