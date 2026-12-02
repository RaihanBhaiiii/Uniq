//! DOM for the Uniq engine.
//!
//! The HTML parser itself is Servo's `html5ever` — we do NOT reimplement
//! parsing. What we write here is the thin glue the parser needs: a
//! [`TreeSink`] implementation that builds our own node tree out of the
//! tokens html5ever produces. This is the "DOM wrapper" of the engine.
//!
//! The tree is a plain `Rc`-based tree with interior mutability, which is
//! also what the (feature-gated) JavaScript bindings mutate.

use std::borrow::Cow;
use std::cell::RefCell;
use std::rc::Rc;

use html5ever::tendril::StrTendril;
use html5ever::tree_builder::{ElementFlags, NodeOrText, QuirksMode, TreeSink};
use html5ever::{parse_document, ParseOpts};
use markup5ever::{Attribute, ExpandedName, QualName};
use tendril::TendrilSink;

/// A handle to a DOM node. Cheap to clone; nodes are reference-counted.
pub type Handle = Rc<Node>;

/// The data held by a node. Element attributes live behind a `RefCell` so
/// the JavaScript bindings can mutate them (setAttribute etc.).
#[derive(Debug)]
pub enum NodeData {
    Document,
    /// Contents of a `<template>` element (a document fragment).
    Fragment,
    Doctype {
        name: StrTendril,
        public_id: StrTendril,
        system_id: StrTendril,
    },
    Element {
        name: QualName,
        attrs: RefCell<Vec<Attribute>>,
        template_contents: RefCell<Option<Handle>>,
    },
    Text {
        contents: RefCell<StrTendril>,
    },
    Comment {
        contents: StrTendril,
    },
    ProcessingInstruction {
        target: StrTendril,
        data: StrTendril,
    },
}

/// A DOM node: its data plus parent/children links.
#[derive(Debug)]
pub struct Node {
    pub parent: RefCell<Option<Handle>>,
    pub children: RefCell<Vec<Handle>>,
    pub data: NodeData,
    /// Last laid-out border-box size (width, height), written by the
    /// layout pass. JS reads it for `offsetWidth` / `offsetHeight`.
    pub layout_size: RefCell<Option<(f32, f32)>>,
}

impl Node {
    fn new(data: NodeData) -> Handle {
        Rc::new(Node {
            parent: RefCell::new(None),
            children: RefCell::new(Vec::new()),
            data,
            layout_size: RefCell::new(None),
        })
    }

    fn new_element(name: QualName, attrs: Vec<Attribute>) -> Handle {
        Node::new(NodeData::Element {
            name,
            attrs: RefCell::new(attrs),
            template_contents: RefCell::new(None),
        })
    }
}

/// The sink handed to html5ever. Owns the document node; every other node
/// is created through the [`TreeSink`] methods below.
pub struct Dom {
    document: Handle,
}

impl Dom {
    pub fn new() -> Self {
        Dom {
            document: Node::new(NodeData::Document),
        }
    }
}

impl Default for Dom {
    fn default() -> Self {
        Self::new()
    }
}

/// Append `child` to `parent`, merging adjacent text nodes (as the HTML
/// spec requires: two text nodes next to each other become one).
fn append_child(parent: &Handle, child: NodeOrText<Handle>) {
    match child {
        NodeOrText::AppendNode(node) => {
            *node.parent.borrow_mut() = Some(parent.clone());
            parent.children.borrow_mut().push(node);
        }
        NodeOrText::AppendText(text) => {
            let mut children = parent.children.borrow_mut();
            if let Some(last) = children.last() {
                if let NodeData::Text { contents } = &last.data {
                    contents.borrow_mut().push_tendril(&text);
                    return;
                }
            }
            let node = Node::new(NodeData::Text {
                contents: RefCell::new(text),
            });
            *node.parent.borrow_mut() = Some(parent.clone());
            children.push(node);
        }
    }
}

/// Insert `new_node` immediately before `sibling` in its parent's children.
fn insert_before(sibling: &Handle, new_node: NodeOrText<Handle>) {
    let parent = match sibling.parent.borrow().clone() {
        Some(p) => p,
        None => return,
    };
    match new_node {
        NodeOrText::AppendNode(node) => {
            // Detach from any old parent first.
            if node.parent.borrow().is_some() {
                remove_from_parent(&node);
            }
            *node.parent.borrow_mut() = Some(parent.clone());
            let mut children = parent.children.borrow_mut();
            let pos = children
                .iter()
                .position(|c| Rc::ptr_eq(c, sibling))
                .unwrap_or(children.len());
            children.insert(pos, node);
        }
        NodeOrText::AppendText(text) => {
            let mut children = parent.children.borrow_mut();
            let pos = children
                .iter()
                .position(|c| Rc::ptr_eq(c, sibling))
                .unwrap_or(children.len());
            // Merge with the previous text sibling if there is one.
            if pos > 0 {
                if let Some(prev) = children.get(pos - 1) {
                    if let NodeData::Text { contents } = &prev.data {
                        contents.borrow_mut().push_tendril(&text);
                        return;
                    }
                }
            }
            let node = Node::new(NodeData::Text {
                contents: RefCell::new(text),
            });
            *node.parent.borrow_mut() = Some(parent.clone());
            children.insert(pos, node);
        }
    }
}

fn remove_from_parent(target: &Handle) {
    if let Some(parent) = target.parent.borrow_mut().take() {
        parent
            .children
            .borrow_mut()
            .retain(|c| !Rc::ptr_eq(c, target));
    }
}

impl TreeSink for Dom {
    type Handle = Handle;
    type Output = Handle;
    type ElemName<'a> = ExpandedName<'a>;

    fn finish(self) -> Handle {
        self.document
    }

    fn parse_error(&self, _msg: Cow<'static, str>) {
        // Parse errors are part of normal HTML parsing (the web is messy);
        // the tree builder recovers from them. We silently ignore them.
    }

    fn get_document(&self) -> Handle {
        self.document.clone()
    }

    fn elem_name<'a>(&'a self, target: &'a Handle) -> ExpandedName<'a> {
        match &target.data {
            NodeData::Element { name, .. } => name.expanded(),
            _ => panic!("elem_name called on a non-element node"),
        }
    }

    fn create_element(
        &self,
        name: QualName,
        attrs: Vec<Attribute>,
        _flags: ElementFlags,
    ) -> Handle {
        Node::new_element(name, attrs)
    }

    fn create_comment(&self, text: StrTendril) -> Handle {
        Node::new(NodeData::Comment { contents: text })
    }

    fn create_pi(&self, target: StrTendril, data: StrTendril) -> Handle {
        Node::new(NodeData::ProcessingInstruction { target, data })
    }

    fn append(&self, parent: &Handle, child: NodeOrText<Handle>) {
        append_child(parent, child);
    }

    fn append_based_on_parent_node(
        &self,
        element: &Handle,
        prev_element: &Handle,
        child: NodeOrText<Handle>,
    ) {
        match element.parent.borrow().clone() {
            Some(parent) => append_child(&parent, child),
            None => append_child(prev_element, child),
        }
    }

    fn append_doctype_to_document(
        &self,
        name: StrTendril,
        public_id: StrTendril,
        system_id: StrTendril,
    ) {
        let node = Node::new(NodeData::Doctype {
            name,
            public_id,
            system_id,
        });
        *node.parent.borrow_mut() = Some(self.document.clone());
        self.document.children.borrow_mut().push(node);
    }

    fn get_template_contents(&self, target: &Handle) -> Handle {
        if let NodeData::Element {
            template_contents, ..
        } = &target.data
        {
            let mut slot = template_contents.borrow_mut();
            if slot.is_none() {
                *slot = Some(Node::new(NodeData::Fragment));
            }
            slot.clone().unwrap()
        } else {
            panic!("get_template_contents called on a non-element node");
        }
    }

    fn same_node(&self, x: &Handle, y: &Handle) -> bool {
        Rc::ptr_eq(x, y)
    }

    fn set_quirks_mode(&self, _mode: QuirksMode) {}

    fn append_before_sibling(&self, sibling: &Handle, new_node: NodeOrText<Handle>) {
        insert_before(sibling, new_node);
    }

    fn add_attrs_if_missing(&self, target: &Handle, attrs: Vec<Attribute>) {
        if let NodeData::Element { attrs: existing, .. } = &target.data {
            let mut existing = existing.borrow_mut();
            for attr in attrs {
                if !existing.iter().any(|a| a.name == attr.name) {
                    existing.push(attr);
                }
            }
        }
    }

    fn remove_from_parent(&self, target: &Handle) {
        remove_from_parent(target);
    }

    fn reparent_children(&self, node: &Handle, new_parent: &Handle) {
        let children: Vec<Handle> = node.children.borrow_mut().drain(..).collect();
        let mut new_children = new_parent.children.borrow_mut();
        for child in children {
            *child.parent.borrow_mut() = Some(new_parent.clone());
            new_children.push(child);
        }
    }
}

/// Parse HTML bytes into a document tree.
///
/// This is Servo's html5ever parser doing the work; we only supply the sink.
pub fn parse_html(input: &[u8]) -> Handle {
    let sink = Dom::new();
    let parser = parse_document(sink, ParseOpts::default());
    parser
        .from_utf8()
        .read_from(&mut &input[..])
        .expect("reading HTML from a byte slice cannot fail")
}

// ---------------------------------------------------------------------------
// Read helpers used by CSS, layout and JS.
// ---------------------------------------------------------------------------

/// Children of a node (cloned handles, in document order).
pub fn children(node: &Handle) -> Vec<Handle> {
    node.children.borrow().clone()
}

/// Parent of a node, if any.
pub fn parent(node: &Handle) -> Option<Handle> {
    node.parent.borrow().clone()
}

/// True if this node is an element.
pub fn is_element(node: &Handle) -> bool {
    matches!(node.data, NodeData::Element { .. })
}

/// True if this node is a text node.
pub fn is_text(node: &Handle) -> bool {
    matches!(node.data, NodeData::Text { .. })
}

/// The lower-cased local tag name of an element, e.g. `"div"`.
pub fn tag_name(node: &Handle) -> Option<String> {
    match &node.data {
        NodeData::Element { name, .. } => Some(name.local.to_string()),
        _ => None,
    }
}

/// The value of an attribute (case-insensitive name lookup), if present.
pub fn attr(node: &Handle, name: &str) -> Option<String> {
    match &node.data {
        NodeData::Element { attrs, .. } => attrs
            .borrow()
            .iter()
            .find(|a| str::eq_ignore_ascii_case(&a.name.local, name))
            .map(|a| a.value.to_string()),
        _ => None,
    }
}

/// All attributes of an element, in document order. Used to serialize
/// `innerHTML`.
pub fn attributes(node: &Handle) -> Vec<(String, String)> {
    match &node.data {
        NodeData::Element { attrs, .. } => attrs
            .borrow()
            .iter()
            .map(|a| (a.name.local.to_string(), a.value.to_string()))
            .collect(),
        _ => Vec::new(),
    }
}

/// Set (or add) an attribute on an element. Used by the JS bindings.
pub fn set_attr(node: &Handle, name: &str, value: &str) {
    if let NodeData::Element { attrs, .. } = &node.data {
        let mut attrs = attrs.borrow_mut();
        if let Some(a) = attrs
            .iter_mut()
            .find(|a| str::eq_ignore_ascii_case(&a.name.local, name))
        {
            a.value = StrTendril::from(value);
        } else {
            attrs.push(Attribute {
                name: QualName::new(None, markup5ever::ns!(), name.into()),
                value: StrTendril::from(value),
            });
        }
    }
}

/// Remove an attribute from an element, if present.
pub fn remove_attr(node: &Handle, name: &str) {
    if let NodeData::Element { attrs, .. } = &node.data {
        attrs
            .borrow_mut()
            .retain(|a| !str::eq_ignore_ascii_case(&a.name.local, name));
    }
}

/// All element children of a node, in document order.
pub fn element_children(node: &Handle) -> Vec<Handle> {
    children(node).into_iter().filter(|c| is_element(c)).collect()
}

/// All elements in the subtree, in document order (pre-order, self first).
pub fn all_elements(root: &Handle) -> Vec<Handle> {
    let mut out = Vec::new();
    let mut stack = vec![root.clone()];
    while let Some(node) = stack.pop() {
        if is_element(&node) {
            out.push(node.clone());
        }
        let mut kids = children(&node);
        kids.reverse();
        stack.extend(kids);
    }
    out
}

/// The concatenated text of a node and its descendants.
pub fn text_content(node: &Handle) -> String {
    let mut out = String::new();
    collect_text(node, &mut out);
    out
}

fn collect_text(node: &Handle, out: &mut String) {
    match &node.data {
        NodeData::Text { contents } => out.push_str(contents.borrow().as_ref()),
        _ => {
            for child in children(node) {
                collect_text(&child, out);
            }
        }
    }
}

/// Replace all children of an element with a single text node.
pub fn set_text_content(node: &Handle, text: &str) {
    if !is_element(node) {
        return;
    }
    node.children.borrow_mut().clear();
    if !text.is_empty() {
        let text_node = Node::new(NodeData::Text {
            contents: RefCell::new(StrTendril::from(text)),
        });
        *text_node.parent.borrow_mut() = Some(node.clone());
        node.children.borrow_mut().push(text_node);
    }
}

/// Append a child element node to a parent element.
pub fn append_node(parent: &Handle, child: Handle) {
    *child.parent.borrow_mut() = Some(parent.clone());
    parent.children.borrow_mut().push(child);
}

/// Detach a node from its parent (used by `element.remove()`).
pub fn remove_node(node: &Handle) {
    remove_from_parent(node);
}

/// Insert `child` into `parent` before `before` (or at the end when
/// `before` is `None`). Used by `insertBefore`.
pub fn insert_before_node(parent: &Handle, child: Handle, before: Option<&Handle>) {
    // Detach from any old parent first.
    if child.parent.borrow().is_some() {
        remove_from_parent(&child);
    }
    *child.parent.borrow_mut() = Some(parent.clone());
    let mut children = parent.children.borrow_mut();
    match before {
        Some(b) => {
            let pos = children
                .iter()
                .position(|c| Rc::ptr_eq(c, b))
                .unwrap_or(children.len());
            children.insert(pos, child);
        }
        None => children.push(child),
    }
}

/// Clone a node. `deep` clones the whole subtree; shallow clones only
/// the element and its attributes.
pub fn clone_node(node: &Handle, deep: bool) -> Handle {
    let cloned = match &node.data {
        NodeData::Element { name, attrs, .. } => Node::new_element(
            name.clone(),
            attrs.borrow().clone(),
        ),
        NodeData::Text { contents } => Node::new(NodeData::Text {
            contents: RefCell::new(contents.borrow().clone()),
        }),
        NodeData::Comment { contents } => Node::new(NodeData::Comment {
            contents: contents.clone(),
        }),
        NodeData::Document => Node::new(NodeData::Document),
        NodeData::Fragment => Node::new(NodeData::Fragment),
        NodeData::Doctype {
            name,
            public_id,
            system_id,
        } => Node::new(NodeData::Doctype {
            name: name.clone(),
            public_id: public_id.clone(),
            system_id: system_id.clone(),
        }),
        NodeData::ProcessingInstruction { target, data } => {
            Node::new(NodeData::ProcessingInstruction {
                target: target.clone(),
                data: data.clone(),
            })
        }
    };
    if deep {
        for child in children(node) {
            let child_clone = clone_node(&child, true);
            append_node(&cloned, child_clone);
        }
    }
    cloned
}

/// Record the laid-out border-box size of a node (layout pass only).
pub fn set_layout_size(node: &Handle, width: f32, height: f32) {
    *node.layout_size.borrow_mut() = Some((width, height));
}

/// The last laid-out border-box size of a node, if it was laid out.
pub fn layout_size(node: &Handle) -> Option<(f32, f32)> {
    *node.layout_size.borrow()
}

/// The previous sibling node (any type), if any.
pub fn prev_sibling(node: &Handle) -> Option<Handle> {
    let p = parent(node)?;
    let kids = children(&p);
    let pos = kids.iter().position(|c| Rc::ptr_eq(c, node))?;
    if pos == 0 {
        None
    } else {
        Some(kids[pos - 1].clone())
    }
}

/// The next sibling node (any type), if any.
pub fn next_sibling(node: &Handle) -> Option<Handle> {
    let p = parent(node)?;
    let kids = children(&p);
    let pos = kids.iter().position(|c| Rc::ptr_eq(c, node))?;
    kids.get(pos + 1).cloned()
}

/// Create a detached element with the given tag name (used by
/// `document.createElement`).
pub fn create_element(tag: &str) -> Handle {
    Node::new_element(
        QualName::new(None, markup5ever::ns!(), tag.into()),
        Vec::new(),
    )
}

/// Create a detached text node (used by JS `prepend` / `append` with
/// string arguments).
pub fn create_text(text: &str) -> Handle {
    Node::new(NodeData::Text {
        contents: RefCell::new(text.into()),
    })
}

/// Parse an HTML fragment and return its top-level nodes (used by JS
/// `insertAdjacentHTML`). The fragment is parsed as a document body so
/// elements, text and comments all come through.
pub fn parse_fragment(html: &str) -> Vec<Handle> {
    let wrapped = format!("<html><body>{html}</body></html>");
    let doc = parse_html(wrapped.as_bytes());
    let body = all_elements(&doc)
        .into_iter()
        .find(|el| tag_name(el).as_deref() == Some("body"));
    match body {
        Some(b) => children(&b),
        None => Vec::new(),
    }
}

/// The previous element sibling, if any.
pub fn prev_element_sibling(node: &Handle) -> Option<Handle> {
    let p = parent(node)?;
    let kids = children(&p);
    let pos = kids.iter().position(|c| Rc::ptr_eq(c, node))?;
    kids[..pos].iter().rev().find(|c| is_element(c)).cloned()
}

/// The next element sibling, if any.
pub fn next_element_sibling(node: &Handle) -> Option<Handle> {
    let p = parent(node)?;
    let kids = children(&p);
    let pos = kids.iter().position(|c| Rc::ptr_eq(c, node))?;
    kids[pos + 1..].iter().find(|c| is_element(c)).cloned()
}

/// Find the first element with the given id (depth-first).
pub fn find_by_id(root: &Handle, id: &str) -> Option<Handle> {
    all_elements(root)
        .into_iter()
        .find(|el| attr(el, "id").as_deref() == Some(id))
}

/// HTML void elements: they never have children or a closing tag.
pub fn is_void_element(tag: &str) -> bool {
    matches!(
        tag,
        "area"
            | "base"
            | "br"
            | "col"
            | "embed"
            | "hr"
            | "img"
            | "input"
            | "link"
            | "meta"
            | "param"
            | "source"
            | "track"
            | "wbr"
    )
}
