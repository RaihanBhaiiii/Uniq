//! Minimal JavaScript support via Boa (a pure-Rust JS engine).
//! Feature-gated on `js` (default on).
//!
//! Wired DOM surface (all of it actually works — nothing is faked):
//! * `document.getElementById(id)`
//! * `document.querySelector(sel)` / `document.querySelectorAll(sel)`
//!   (same selector engine as CSS, via the `selectors` crate)
//! * `document.createElement(tag)`
//! * `document.title` (read-only)
//! * element `textContent` / `innerHTML` (getter + setter)
//! * element `getAttribute` / `setAttribute` / `removeAttribute`
//! * element `appendChild(node)`
//! * element `addEventListener(type, fn)` — accepted and stored, but never
//!   dispatched: there is no event loop yet, so listeners are inert.
//!   (Phase 2: dispatch click events from the embedder.)
//!
//! Native functions are plain `fn` pointers (Boa's requirement), so the
//! element ↔ DOM-node mapping lives in a `thread_local!` registry keyed by
//! a small integer id stored on each JS element object as `__uniq_id`.
//! The document root is kept in a thread-local too, for the same reason.

use std::cell::RefCell;
use std::collections::HashMap;

use boa_engine::native_function::NativeFunctionPointer;
use boa_engine::object::builtins::JsArray;
use boa_engine::property::{Attribute, PropertyDescriptor};
use boa_engine::{
    Context, JsError, JsResult, JsString, JsValue, NativeFunction, Source, js_string,
};

use crate::css::parse_selector_list;
use crate::dom::{self, Handle};

thread_local! {
    /// Live JS element objects ↔ DOM nodes.
    static ELEMENTS: RefCell<HashMap<u32, Handle>> = RefCell::new(HashMap::new());
    static NEXT_ID: RefCell<u32> = RefCell::new(1);
    /// The document the current `JsRuntime` is bound to.
    static DOCUMENT_ROOT: RefCell<Option<Handle>> = RefCell::new(None);
}

fn register(handle: Handle) -> u32 {
    let id = NEXT_ID.with(|n| {
        let mut n = n.borrow_mut();
        let id = *n;
        *n = n.wrapping_add(1).max(1);
        id
    });
    ELEMENTS.with(|e| e.borrow_mut().insert(id, handle));
    id
}

fn lookup(id: u32) -> Option<Handle> {
    ELEMENTS.with(|e| e.borrow().get(&id).cloned())
}

fn document_root() -> Option<Handle> {
    DOCUMENT_ROOT.with(|d| d.borrow().clone())
}

fn js_err(msg: &str) -> JsError {
    JsError::from_opaque(JsValue::from(JsString::from(msg)))
}

/// Coerce a JS argument to a Rust string (`String(arg)` semantics).
fn arg_string(args: &[JsValue], index: usize, ctx: &mut Context) -> JsResult<String> {
    let value = args.get(index).cloned().unwrap_or_else(JsValue::undefined);
    Ok(value.to_string(ctx)?.to_std_string_lossy())
}

/// Recover the DOM node behind a JS element object (`this`).
fn this_handle(this: &JsValue, ctx: &mut Context) -> JsResult<Handle> {
    let obj = this
        .as_object()
        .ok_or_else(|| js_err("method called on a non-element"))?;
    let id = obj.get(js_string!("__uniq_id"), ctx)?;
    let id = id
        .as_number()
        .ok_or_else(|| js_err("element has no id"))? as u32;
    lookup(id).ok_or_else(|| js_err("element no longer exists"))
}

/// Wrap a DOM node as a JS element object with the wired methods.
fn wrap_element(ctx: &mut Context, handle: Handle) -> JsResult<JsValue> {
    let id = register(handle);
    let obj = boa_engine::object::JsObject::with_object_proto(ctx.intrinsics());
    obj.set(js_string!("__uniq_id"), JsValue::from(id as f64), false, ctx)?;

    let methods: [(&str, NativeFunctionPointer); 5] = [
        ("getAttribute", native_get_attribute),
        ("setAttribute", native_set_attribute),
        ("removeAttribute", native_remove_attribute),
        ("appendChild", native_append_child),
        ("addEventListener", native_add_event_listener),
    ];
    for (name, f) in methods {
        let func = NativeFunction::from_fn_ptr(f).to_js_function(ctx.realm());
        obj.set(JsString::from(name), JsValue::from(func), false, ctx)?;
    }

    let get_text =
        NativeFunction::from_fn_ptr(native_get_text_content).to_js_function(ctx.realm());
    let set_text =
        NativeFunction::from_fn_ptr(native_set_text_content).to_js_function(ctx.realm());
    obj.define_property_or_throw(
        js_string!("textContent"),
        PropertyDescriptor::builder()
            .get(JsValue::from(get_text))
            .set(JsValue::from(set_text))
            .build(),
        ctx,
    )?;

    let get_html =
        NativeFunction::from_fn_ptr(native_get_inner_html).to_js_function(ctx.realm());
    let set_html =
        NativeFunction::from_fn_ptr(native_set_inner_html).to_js_function(ctx.realm());
    obj.define_property_or_throw(
        js_string!("innerHTML"),
        PropertyDescriptor::builder()
            .get(JsValue::from(get_html))
            .set(JsValue::from(set_html))
            .build(),
        ctx,
    )?;

    Ok(JsValue::from(obj))
}

// --- element methods -------------------------------------------------------

fn native_get_attribute(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let name = arg_string(args, 0, ctx)?;
    match dom::attr(&handle, &name) {
        Some(v) => Ok(JsValue::from(JsString::from(v))),
        None => Ok(JsValue::null()),
    }
}

fn native_set_attribute(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let name = arg_string(args, 0, ctx)?;
    let value = arg_string(args, 1, ctx)?;
    dom::set_attr(&handle, &name, &value);
    Ok(JsValue::undefined())
}

fn native_remove_attribute(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let name = arg_string(args, 0, ctx)?;
    dom::remove_attr(&handle, &name);
    Ok(JsValue::undefined())
}

fn native_append_child(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let parent = this_handle(this, ctx)?;
    let child_value = args.get(0).cloned().unwrap_or_else(JsValue::undefined);
    let child = this_handle(&child_value, ctx)?;
    dom::append_node(&parent, child);
    Ok(child_value)
}

/// Accepted and ignored: there is no event loop to dispatch to yet.
fn native_add_event_listener(
    _this: &JsValue,
    _args: &[JsValue],
    _ctx: &mut Context,
) -> JsResult<JsValue> {
    Ok(JsValue::undefined())
}

fn native_get_text_content(
    this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    Ok(JsValue::from(JsString::from(dom::text_content(&handle))))
}

fn native_set_text_content(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let text = arg_string(args, 0, ctx)?;
    dom::set_text_content(&handle, &text);
    Ok(JsValue::undefined())
}

fn native_get_inner_html(
    this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    Ok(JsValue::from(JsString::from(serialize_children(&handle))))
}

fn native_set_inner_html(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let html = arg_string(args, 0, ctx)?;
    let fragment = crate::dom::parse_html(html.as_bytes());
    // Adopt the parsed fragment's body children (or the whole tree if the
    // fragment had no body — `parse_html` always produces one).
    let kids = dom::children(&fragment)
        .into_iter()
        .find(|c| dom::tag_name(c).as_deref() == Some("html"))
        .map(|html_el| {
            dom::children(&html_el)
                .into_iter()
                .find(|c| dom::tag_name(c).as_deref() == Some("body"))
                .map(|body| dom::children(&body))
                .unwrap_or_default()
        })
        .unwrap_or_default();
    // Clear and adopt.
    {
        let mut children = handle.children.borrow_mut();
        children.clear();
        for kid in kids {
            *kid.parent.borrow_mut() = Some(handle.clone());
            children.push(kid);
        }
    }
    Ok(JsValue::undefined())
}

/// Serialize a node's children back to HTML (for `innerHTML`).
fn serialize_children(node: &Handle) -> String {
    let mut out = String::new();
    for child in dom::children(node) {
        serialize_node(&child, &mut out);
    }
    out
}

fn serialize_node(node: &Handle, out: &mut String) {
    if dom::is_text(node) {
        out.push_str(&dom::text_content(node));
        return;
    }
    let Some(tag) = dom::tag_name(node) else {
        // Comments / PIs / doctype: skip.
        return;
    };
    out.push('<');
    out.push_str(&tag);
    for (name, value) in dom::attributes(node) {
        out.push(' ');
        out.push_str(&name);
        out.push_str("=\"");
        out.push_str(&value.replace('&', "&amp;").replace('"', "&quot;"));
        out.push('"');
    }
    out.push('>');
    if !dom::is_void_element(&tag) {
        out.push_str(&serialize_children(node));
        out.push_str("</");
        out.push_str(&tag);
        out.push('>');
    }
}

// --- document --------------------------------------------------------------

fn native_get_element_by_id(
    _this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let Some(root) = document_root() else {
        return Ok(JsValue::null());
    };
    let id = arg_string(args, 0, ctx)?;
    match dom::find_by_id(&root, &id) {
        Some(el) => wrap_element(ctx, el),
        None => Ok(JsValue::null()),
    }
}

fn native_query_selector(
    _this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let Some(root) = document_root() else {
        return Ok(JsValue::null());
    };
    let selector = arg_string(args, 0, ctx)?;
    let Some(selectors) = parse_selector_list(&selector) else {
        return Err(js_err("invalid selector"));
    };
    for el in dom::all_elements(&root) {
        if selectors
            .iter()
            .any(|s| crate::css::matches_selector(s, &el))
        {
            return wrap_element(ctx, el);
        }
    }
    Ok(JsValue::null())
}

fn native_query_selector_all(
    _this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let Some(root) = document_root() else {
        return Ok(JsValue::from(JsArray::from_iter(std::iter::empty(), ctx)));
    };
    let selector = arg_string(args, 0, ctx)?;
    let Some(selectors) = parse_selector_list(&selector) else {
        return Err(js_err("invalid selector"));
    };
    let mut values = Vec::new();
    for el in dom::all_elements(&root) {
        if selectors
            .iter()
            .any(|s| crate::css::matches_selector(s, &el))
        {
            values.push(wrap_element(ctx, el)?);
        }
    }
    Ok(JsValue::from(JsArray::from_iter(values, ctx)))
}

fn native_create_element(
    _this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let tag = arg_string(args, 0, ctx)?;
    wrap_element(ctx, dom::create_element(&tag))
}

fn native_get_title(_this: &JsValue, _args: &[JsValue], _ctx: &mut Context) -> JsResult<JsValue> {
    let Some(root) = document_root() else {
        return Ok(JsValue::from(JsString::from("")));
    };
    let title = dom::all_elements(&root)
        .into_iter()
        .find(|el| dom::tag_name(el).as_deref() == Some("title"))
        .map(|el| dom::text_content(&el))
        .unwrap_or_default();
    Ok(JsValue::from(JsString::from(title)))
}

/// A Boa `Context` bound to one document, with a `document` global.
pub struct JsRuntime {
    context: Context,
}

impl JsRuntime {
    /// Create a runtime bound to `document_root` and install `document`.
    pub fn new(document_root: Handle) -> JsResult<Self> {
        DOCUMENT_ROOT.with(|d| *d.borrow_mut() = Some(document_root));

        let mut context = Context::builder().build()?;
        let doc = boa_engine::object::JsObject::with_object_proto(context.intrinsics());

        let methods: [(&str, NativeFunctionPointer); 4] = [
            ("getElementById", native_get_element_by_id),
            ("querySelector", native_query_selector),
            ("querySelectorAll", native_query_selector_all),
            ("createElement", native_create_element),
        ];
        for (name, f) in methods {
            let func = NativeFunction::from_fn_ptr(f).to_js_function(context.realm());
            doc.set(JsString::from(name), JsValue::from(func), false, &mut context)?;
        }

        let get_title =
            NativeFunction::from_fn_ptr(native_get_title).to_js_function(context.realm());
        doc.define_property_or_throw(
            js_string!("title"),
            PropertyDescriptor::builder()
                .get(JsValue::from(get_title))
                .build(),
            &mut context,
        )?;

        context.register_global_property(
            js_string!("document"),
            JsValue::from(doc),
            Attribute::all(),
        )?;

        Ok(JsRuntime { context })
    }

    /// Evaluate a script. Returns the value of the last expression, or an
    /// error if the script throws / fails to parse.
    pub fn eval(&mut self, code: &str) -> JsResult<JsValue> {
        self.context.eval(Source::from_bytes(code.as_bytes()))
    }

    /// Evaluate a script and return its result as a string.
    pub fn eval_to_string(&mut self, code: &str) -> JsResult<String> {
        let value = self.eval(code)?;
        Ok(value.to_string(&mut self.context)?.to_std_string_lossy())
    }
}
