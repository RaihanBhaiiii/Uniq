//! JavaScript support via Boa (a pure-Rust JS engine), v0.2.
//! Feature-gated on `js` (default on).
//!
//! Wired DOM surface (all of it actually works — nothing is faked):
//! * `window`: `location`, `navigator`, `console`, `document`,
//!   `setTimeout` / `setInterval` / `clearTimeout` / `clearInterval`,
//!   `requestAnimationFrame`, `fetch`, `XMLHttpRequest`,
//!   `localStorage` / `sessionStorage`, `addEventListener`,
//!   `innerWidth` / `innerHeight`.
//! * `document`: `getElementById`, `querySelector` / `querySelectorAll`,
//!   `getElementsByTagName` / `getElementsByClassName`,
//!   `createElement`, `title` (get/set), `body`, `documentElement`,
//!   `head`, `cookie`, `readyState`, `location`, `addEventListener`.
//! * element: `textContent` / `innerHTML` / `innerText` / `outerHTML`,
//!   `getAttribute` / `setAttribute` / `removeAttribute` /
//!   `hasAttribute`, `appendChild` / `insertBefore` / `removeChild` /
//!   `replaceChild` / `remove` / `cloneNode`, `matches`, `closest`,
//!   `classList`, `className`, `id`, `style`, `dataset`,
//!   `parentNode` / `parentElement` / `children` / `childNodes` /
//!   siblings, `tagName`, `nodeName`, `nodeType`, `href`, `src`,
//!   `value`, `offsetWidth` / `offsetHeight`, `addEventListener` /
//!   `removeEventListener` / `dispatchEvent`.
//! * `<video>` / `<audio>`: `play()` / `pause()` / `load()`,
//!   `paused`, `currentTime`, `duration`, `volume`, `muted`, `loop`,
//!   `autoplay`, `controls`, `src`, `currentSrc`, `readyState`,
//!   `networkState`, `error`, `canPlayType()` — backed by the media
//!   backend (no decoder in this engine: `play()` rejects, see
//!   `media.rs`).
//! * Events are really dispatched: `engine.dispatch_click()` fires
//!   `click` handlers with bubbling; `load` / `DOMContentLoaded` fire
//!   after a page loads. Timers run through `JsRuntime::pump_timers`.
//!
//! Native functions are plain `fn` pointers (Boa's requirement), so
//! the element ↔ DOM-node mapping lives in `thread_local!` registries
//! keyed by a small integer id stored on each JS element object as
//! `__uniq_id`. The document root is kept in a thread-local too.

use std::cell::RefCell;
use std::collections::HashMap;
use std::rc::Rc;
use std::time::{Duration, Instant};

use boa_engine::native_function::NativeFunctionPointer;
use boa_engine::object::builtins::{JsArray, JsPromise};
use boa_engine::object::JsObject;
use boa_engine::property::{Attribute, PropertyDescriptor, PropertyKey};
use boa_engine::{
    Context, JsError, JsResult, JsString, JsValue, NativeFunction, Source, js_string,
};

use crate::css::parse_selector_list;
use crate::dom::{self, Handle};
use crate::media::MediaRegistry;
use crate::net::{Fetcher, USER_AGENT};
use crate::storage::Storage;

thread_local! {
    /// Live JS element objects ↔ DOM nodes.
    static ELEMENTS: RefCell<HashMap<u32, Handle>> = RefCell::new(HashMap::new());
    static NEXT_ID: RefCell<u32> = RefCell::new(1);
    /// The document the current `JsRuntime` is bound to.
    static DOCUMENT_ROOT: RefCell<Option<Handle>> = RefCell::new(None);
    /// Event listeners: node id → event type → handler functions.
    static LISTENERS: RefCell<HashMap<u32, HashMap<String, Vec<JsValue>>>> =
        RefCell::new(HashMap::new());
    /// Window-level listeners: event type → handler functions.
    static WINDOW_LISTENERS: RefCell<HashMap<String, Vec<JsValue>>> =
        RefCell::new(HashMap::new());
    /// Pending timers (setTimeout / setInterval / XHR completion).
    static TIMERS: RefCell<Vec<Timer>> = RefCell::new(Vec::new());
    static NEXT_TIMER_ID: RefCell<u32> = RefCell::new(1);
    /// The fetcher (HTTP + cookie jar) for fetch()/XHR.
    static FETCHER: RefCell<Option<Rc<RefCell<Fetcher>>>> = RefCell::new(None);
    /// Web storage for localStorage / sessionStorage.
    static STORAGE: RefCell<Option<Rc<RefCell<Storage>>>> = RefCell::new(None);
    /// The media registry (video/audio state + backend).
    static MEDIA: RefCell<Option<Rc<MediaRegistry>>> = RefCell::new(None);
    /// URL of the document currently loaded.
    static CURRENT_URL: RefCell<String> = RefCell::new(String::new());
    /// Viewport size for `window.innerWidth` / `innerHeight`.
    static VIEWPORT: RefCell<(f32, f32)> = RefCell::new((800.0, 600.0));
    /// `document.readyState` ("loading" | "complete").
    static READY_STATE: RefCell<String> = RefCell::new("loading".to_string());
    /// Navigation requested by JS (`location.href = ...`).
    static PENDING_NAV: RefCell<Option<String>> = RefCell::new(None);
    /// `element.style` objects (id → JS object) for syncing back to the
    /// `style` attribute after scripts run.
    static STYLE_OBJECTS: RefCell<HashMap<u32, JsValue>> = RefCell::new(HashMap::new());
    /// `element.dataset` objects (id → JS object) for the same sync.
    static DATASET_OBJECTS: RefCell<HashMap<u32, JsValue>> = RefCell::new(HashMap::new());
    /// XHR instances: id → state.
    static XHRS: RefCell<HashMap<u32, XhrState>> = RefCell::new(HashMap::new());
    static NEXT_XHR_ID: RefCell<u32> = RefCell::new(1);
}

/// A pending timer.
struct Timer {
    id: u32,
    due: Instant,
    interval: Option<Duration>,
    kind: TimerKind,
}

enum TimerKind {
    /// Call a JS function (setTimeout / setInterval / rAF).
    Function { func: JsValue, args: Vec<JsValue> },
    /// Finish an async XHR: perform the fetch, then fire handlers.
    XhrComplete { xhr_id: u32 },
}

/// State of one `XMLHttpRequest` instance.
struct XhrState {
    method: String,
    url: String,
    async_flag: bool,
    request_headers: Vec<(String, String)>,
    request_body: Vec<u8>,
    ready_state: u16,
    status: u16,
    status_text: String,
    response_text: String,
    response_headers: Vec<(String, String)>,
    /// The JS XHR object (for firing handlers).
    object: JsValue,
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

/// The `__uniq_id` of a JS object, if it has one.
fn obj_id(obj: &JsObject, ctx: &mut Context) -> JsResult<u32> {
    let id = obj.get(js_string!("__uniq_id"), ctx)?;
    Ok(id.as_number().unwrap_or(0.0) as u32)
}

/// Call a JS function value with `this` + args. Returns `Ok(None)` when
/// the value is not callable.
fn call_function(
    func: &JsValue,
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<Option<JsValue>> {
    match func.as_callable() {
        Some(obj) => Ok(Some(obj.call(this, args, ctx)?)),
        None => Ok(None),
    }
}

/// Get a property of a JS object as a string (empty when missing).
fn obj_string(obj: &JsObject, name: &str, ctx: &mut Context) -> JsResult<String> {
    let v = obj.get(JsString::from(name), ctx)?;
    if v.is_undefined() || v.is_null() {
        Ok(String::new())
    } else {
        Ok(v.to_string(ctx)?.to_std_string_lossy())
    }
}

/// `camelCase` → `kebab-case` (for CSS property names).
fn camel_to_kebab(name: &str) -> String {
    let mut out = String::new();
    for c in name.chars() {
        if c.is_ascii_uppercase() {
            out.push('-');
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(c);
        }
    }
    out
}

/// `kebab-case` → `camelCase`.
fn kebab_to_camel(name: &str) -> String {
    let mut out = String::new();
    let mut upper = false;
    for c in name.chars() {
        if c == '-' {
            upper = true;
        } else if upper {
            out.push(c.to_ascii_uppercase());
            upper = false;
        } else {
            out.push(c);
        }
    }
    out
}

/// CSS properties exposed on `element.style` (camelCase). Kept in sync
/// with the properties `css.rs` understands.
const STYLE_PROPS: &[&str] = &[
    "display", "color", "backgroundColor", "background", "fontSize", "fontWeight",
    "fontFamily", "font", "lineHeight", "width", "height", "minWidth", "maxWidth",
    "minHeight", "maxHeight", "margin", "marginTop", "marginRight", "marginBottom",
    "marginLeft", "padding", "paddingTop", "paddingRight", "paddingBottom",
    "paddingLeft", "border", "borderWidth", "borderColor", "textAlign", "boxSizing",
    "position", "left", "top", "right", "bottom", "zIndex", "overflow", "visibility",
    "opacity", "whiteSpace", "textDecoration", "flexDirection", "flexWrap",
    "justifyContent", "alignItems", "alignContent", "alignSelf", "flexGrow",
    "flexShrink", "flexBasis", "flex", "order", "gap", "rowGap", "columnGap",
    "gridTemplateColumns", "gridTemplateRows", "gridColumn", "gridRow",
    "gridAutoFlow",
];

// --- attribute accessors (generated) ---------------------------------------

/// Generate a getter + setter pair for a plain DOM attribute
/// (e.g. `id`, `className` → `class`, `href`, `src`, `value`).
macro_rules! attr_accessor {
    ($get_fn:ident, $set_fn:ident, $attr:expr) => {
        fn $get_fn(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
            let handle = this_handle(this, ctx)?;
            match dom::attr(&handle, $attr) {
                Some(v) => Ok(JsValue::from(JsString::from(v))),
                None => Ok(JsValue::from(JsString::from(""))),
            }
        }
        fn $set_fn(this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
            let handle = this_handle(this, ctx)?;
            let value = arg_string(args, 0, ctx)?;
            dom::set_attr(&handle, $attr, &value);
            Ok(JsValue::undefined())
        }
    };
}

attr_accessor!(native_get_id, native_set_id, "id");
attr_accessor!(native_get_class_name, native_set_class_name, "class");
attr_accessor!(native_get_href, native_set_href, "href");
attr_accessor!(native_get_src, native_set_src, "src");
attr_accessor!(native_get_value, native_set_value, "value");
attr_accessor!(native_get_title_attr, native_set_title_attr, "title");
attr_accessor!(native_get_alt, native_set_alt, "alt");
attr_accessor!(native_get_lang, native_set_lang, "lang");

// --- element wrapping ------------------------------------------------------

/// Wrap a DOM node as a JS element object with the wired methods.
fn wrap_element(ctx: &mut Context, handle: Handle) -> JsResult<JsValue> {
    let id = register(handle.clone());
    let obj = JsObject::with_object_proto(ctx.intrinsics());
    obj.set(js_string!("__uniq_id"), JsValue::from(id as f64), false, ctx)?;

    let methods: [(&str, NativeFunctionPointer); 16] = [
        ("getAttribute", native_get_attribute),
        ("setAttribute", native_set_attribute),
        ("removeAttribute", native_remove_attribute),
        ("hasAttribute", native_has_attribute),
        ("appendChild", native_append_child),
        ("insertBefore", native_insert_before),
        ("removeChild", native_remove_child),
        ("replaceChild", native_replace_child),
        ("remove", native_remove),
        ("cloneNode", native_clone_node),
        ("insertAdjacentHTML", native_insert_adjacent_html),
        ("prepend", native_prepend),
        ("append", native_append),
        ("addEventListener", native_add_event_listener),
        ("removeEventListener", native_remove_event_listener),
        ("dispatchEvent", native_dispatch_event),
    ];
    for (name, f) in methods {
        let func = NativeFunction::from_fn_ptr(f).to_js_function(ctx.realm());
        obj.set(JsString::from(name), JsValue::from(func), false, ctx)?;
    }
    let extra_methods: [(&str, NativeFunctionPointer); 5] = [
        ("matches", native_matches),
        ("closest", native_closest),
        ("getElementsByTagName", native_el_get_elements_by_tag_name),
        ("getElementsByClassName", native_el_get_elements_by_class_name),
        ("querySelector", native_el_query_selector),
    ];
    for (name, f) in extra_methods {
        let func = NativeFunction::from_fn_ptr(f).to_js_function(ctx.realm());
        obj.set(JsString::from(name), JsValue::from(func), false, ctx)?;
    }
    let extra_methods2: [(&str, NativeFunctionPointer); 1] = [
        ("querySelectorAll", native_el_query_selector_all),
    ];
    for (name, f) in extra_methods2 {
        let func = NativeFunction::from_fn_ptr(f).to_js_function(ctx.realm());
        obj.set(JsString::from(name), JsValue::from(func), false, ctx)?;
    }

    // Accessors: textContent, innerHTML, innerText, outerHTML.
    define_accessor(ctx, &obj, "textContent", native_get_text_content, native_set_text_content)?;
    define_accessor(ctx, &obj, "innerHTML", native_get_inner_html, native_set_inner_html)?;
    define_accessor(ctx, &obj, "innerText", native_get_text_content, native_set_text_content)?;
    define_accessor(ctx, &obj, "outerHTML", native_get_outer_html, native_set_outer_html)?;
    define_accessor(ctx, &obj, "className", native_get_class_name, native_set_class_name)?;
    define_accessor(ctx, &obj, "id", native_get_id, native_set_id)?;
    define_accessor(ctx, &obj, "href", native_get_href, native_set_href)?;
    define_accessor(ctx, &obj, "src", native_get_src, native_set_src)?;
    define_accessor(ctx, &obj, "value", native_get_value, native_set_value)?;
    define_accessor(ctx, &obj, "title", native_get_title_attr, native_set_title_attr)?;
    define_accessor(ctx, &obj, "alt", native_get_alt, native_set_alt)?;
    define_accessor(ctx, &obj, "lang", native_get_lang, native_set_lang)?;

    // Read-only traversal accessors.
    define_getter(ctx, &obj, "parentNode", native_get_parent_node)?;
    define_getter(ctx, &obj, "parentElement", native_get_parent_element)?;
    define_getter(ctx, &obj, "children", native_get_children)?;
    define_getter(ctx, &obj, "childNodes", native_get_child_nodes)?;
    define_getter(ctx, &obj, "firstChild", native_get_first_child)?;
    define_getter(ctx, &obj, "lastChild", native_get_last_child)?;
    define_getter(ctx, &obj, "nextSibling", native_get_next_sibling)?;
    define_getter(ctx, &obj, "previousSibling", native_get_previous_sibling)?;
    define_getter(ctx, &obj, "firstElementChild", native_get_first_element_child)?;
    define_getter(ctx, &obj, "lastElementChild", native_get_last_element_child)?;
    define_getter(ctx, &obj, "nextElementSibling", native_get_next_element_sibling)?;
    define_getter(ctx, &obj, "previousElementSibling", native_get_previous_element_sibling)?;
    define_getter(ctx, &obj, "tagName", native_get_tag_name)?;
    define_getter(ctx, &obj, "nodeName", native_get_node_name)?;
    define_getter(ctx, &obj, "nodeType", native_get_node_type)?;
    define_getter(ctx, &obj, "offsetWidth", native_get_offset_width)?;
    define_getter(ctx, &obj, "offsetHeight", native_get_offset_height)?;

    // classList / style / dataset objects.
    let class_list = make_class_list(ctx, id)?;
    obj.set(js_string!("classList"), JsValue::from(class_list), false, ctx)?;
    let style_obj = make_style_object(ctx, &handle)?;
    obj.set(js_string!("style"), JsValue::from(style_obj.clone()), false, ctx)?;
    STYLE_OBJECTS.with(|m| m.borrow_mut().insert(id, JsValue::from(style_obj)));
    let dataset_obj = make_dataset_object(ctx, &handle)?;
    obj.set(js_string!("dataset"), JsValue::from(dataset_obj.clone()), false, ctx)?;
    DATASET_OBJECTS.with(|m| m.borrow_mut().insert(id, JsValue::from(dataset_obj)));

    // Media elements get the HTMLMediaElement surface too.
    if let Some(tag) = dom::tag_name(&handle) {
        if tag == "video" || tag == "audio" {
            add_media_api(ctx, &obj)?;
        }
    }

    Ok(JsValue::from(obj))
}

/// Define a getter+setter accessor on an object.
fn define_accessor(
    ctx: &mut Context,
    obj: &JsObject,
    name: &str,
    get: NativeFunctionPointer,
    set: NativeFunctionPointer,
) -> JsResult<()> {
    let get_fn = NativeFunction::from_fn_ptr(get).to_js_function(ctx.realm());
    let set_fn = NativeFunction::from_fn_ptr(set).to_js_function(ctx.realm());
    obj.define_property_or_throw(
        JsString::from(name),
        PropertyDescriptor::builder()
            .get(JsValue::from(get_fn))
            .set(JsValue::from(set_fn))
            .enumerable(true)
            .build(),
        ctx,
    )?;
    Ok(())
}

/// Define a getter-only accessor on an object.
fn define_getter(
    ctx: &mut Context,
    obj: &JsObject,
    name: &str,
    get: NativeFunctionPointer,
) -> JsResult<()> {
    let get_fn = NativeFunction::from_fn_ptr(get).to_js_function(ctx.realm());
    obj.define_property_or_throw(
        JsString::from(name),
        PropertyDescriptor::builder()
            .get(JsValue::from(get_fn))
            .enumerable(true)
            .build(),
        ctx,
    )?;
    Ok(())
}

/// Define a plain method on an object.
fn define_method(
    ctx: &mut Context,
    obj: &JsObject,
    name: &str,
    f: NativeFunctionPointer,
) -> JsResult<()> {
    let func = NativeFunction::from_fn_ptr(f).to_js_function(ctx.realm());
    obj.set(JsString::from(name), JsValue::from(func), false, ctx)?;
    Ok(())
}

/// Build the `classList` object for an element id.
fn make_class_list(ctx: &mut Context, id: u32) -> JsResult<JsObject> {
    let obj = JsObject::with_object_proto(ctx.intrinsics());
    obj.set(js_string!("__uniq_id"), JsValue::from(id as f64), false, ctx)?;
    define_method(ctx, &obj, "add", native_class_list_add)?;
    define_method(ctx, &obj, "remove", native_class_list_remove)?;
    define_method(ctx, &obj, "toggle", native_class_list_toggle)?;
    define_method(ctx, &obj, "contains", native_class_list_contains)?;
    define_method(ctx, &obj, "item", native_class_list_item)?;
    define_getter(ctx, &obj, "length", native_class_list_length)?;
    Ok(obj)
}

/// Build the `style` object for an element: plain data properties
/// (camelCase) seeded from the `style=""` attribute, plus
/// `setProperty` / `getPropertyValue` / `removeProperty` / `cssText`.
fn make_style_object(ctx: &mut Context, handle: &Handle) -> JsResult<JsObject> {
    let obj = JsObject::with_object_proto(ctx.intrinsics());
    let id = obj_id_for_handle(handle);
    obj.set(js_string!("__uniq_id"), JsValue::from(id as f64), false, ctx)?;
    if let Some(inline) = dom::attr(handle, "style") {
        for decl in crate::css::parse_inline_style(&inline) {
            let camel = kebab_to_camel(&decl.name);
            obj.set(
                JsString::from(camel),
                JsValue::from(JsString::from(decl.value)),
                false,
                ctx,
            )?;
        }
    }
    define_method(ctx, &obj, "setProperty", native_style_set_property)?;
    define_method(ctx, &obj, "getPropertyValue", native_style_get_property_value)?;
    define_method(ctx, &obj, "removeProperty", native_style_remove_property)?;
    define_accessor(
        ctx,
        &obj,
        "cssText",
        native_style_get_css_text,
        native_style_set_css_text,
    )?;
    Ok(obj)
}

/// The element id for a handle (re-registers the handle if needed so
/// the style object can find it).
fn obj_id_for_handle(handle: &Handle) -> u32 {
    ELEMENTS.with(|e| {
        let map = e.borrow();
        for (id, h) in map.iter() {
            if std::rc::Rc::ptr_eq(h, handle) {
                return *id;
            }
        }
        drop(map);
        register(handle.clone())
    })
}

/// Build the `dataset` object for an element (`data-*` attributes as
/// camelCase data properties).
fn make_dataset_object(ctx: &mut Context, handle: &Handle) -> JsResult<JsObject> {
    let obj = JsObject::with_object_proto(ctx.intrinsics());
    let id = obj_id_for_handle(handle);
    obj.set(js_string!("__uniq_id"), JsValue::from(id as f64), false, ctx)?;
    for (name, value) in dom::attributes(handle) {
        if let Some(data_name) = name.strip_prefix("data-") {
            let camel = kebab_to_camel(data_name);
            obj.set(
                JsString::from(camel),
                JsValue::from(JsString::from(value)),
                false,
                ctx,
            )?;
        }
    }
    Ok(obj)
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

fn native_has_attribute(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let name = arg_string(args, 0, ctx)?;
    Ok(JsValue::from(dom::attr(&handle, &name).is_some()))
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

fn native_insert_before(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let parent = this_handle(this, ctx)?;
    let child_value = args.get(0).cloned().unwrap_or_else(JsValue::undefined);
    let child = this_handle(&child_value, ctx)?;
    let before_value = args.get(1).cloned().unwrap_or_else(JsValue::null);
    let before = if before_value.is_null() {
        None
    } else {
        Some(this_handle(&before_value, ctx)?)
    };
    dom::insert_before_node(&parent, child, before.as_ref());
    Ok(child_value)
}

fn native_remove_child(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let parent = this_handle(this, ctx)?;
    let child_value = args.get(0).cloned().unwrap_or_else(JsValue::undefined);
    let child = this_handle(&child_value, ctx)?;
    if dom::parent(&child).map(|p| std::rc::Rc::ptr_eq(&p, &parent)).unwrap_or(false) {
        dom::remove_node(&child);
        Ok(child_value)
    } else {
        Err(js_err("removeChild: not a child of this node"))
    }
}

fn native_replace_child(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let parent = this_handle(this, ctx)?;
    let new_value = args.get(0).cloned().unwrap_or_else(JsValue::undefined);
    let new_child = this_handle(&new_value, ctx)?;
    let old_value = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    let old_child = this_handle(&old_value, ctx)?;
    if dom::parent(&old_child)
        .map(|p| std::rc::Rc::ptr_eq(&p, &parent))
        .unwrap_or(false)
    {
        dom::insert_before_node(&parent, new_child, Some(&old_child));
        dom::remove_node(&old_child);
        Ok(old_value)
    } else {
        Err(js_err("replaceChild: not a child of this node"))
    }
}

fn native_remove(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    dom::remove_node(&handle);
    Ok(JsValue::undefined())
}

fn native_clone_node(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let deep = args
        .get(0)
        .map(|v| v.as_boolean().unwrap_or(false))
        .unwrap_or(false);
    let cloned = dom::clone_node(&handle, deep);
    wrap_element(ctx, cloned)
}

/// A `prepend` / `append` argument as a DOM node: an element object
/// resolves to its node, anything else becomes a text node.
fn js_value_to_node(value: &JsValue, ctx: &mut Context) -> JsResult<Handle> {
    if let Some(obj) = value.as_object() {
        if let Ok(id) = obj_id(&obj, ctx) {
            if id != 0 {
                if let Some(handle) = lookup(id) {
                    return Ok(handle);
                }
            }
        }
    }
    let s = value.to_string(ctx)?.to_std_string_lossy();
    Ok(dom::create_text(&s))
}

fn native_insert_adjacent_html(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let position = arg_string(args, 0, ctx)?.to_ascii_lowercase();
    let html = arg_string(args, 1, ctx)?;
    let nodes = dom::parse_fragment(&html);
    match position.as_str() {
        "beforebegin" => {
            let Some(parent) = dom::parent(&handle) else {
                return Ok(JsValue::undefined());
            };
            for node in nodes {
                dom::insert_before_node(&parent, node, Some(&handle));
            }
        }
        "afterbegin" => {
            let first = dom::children(&handle).into_iter().next();
            for node in nodes {
                dom::insert_before_node(&handle, node, first.as_ref());
            }
        }
        "beforeend" => {
            for node in nodes {
                dom::remove_node(&node);
                dom::append_node(&handle, node);
            }
        }
        "afterend" => {
            let Some(parent) = dom::parent(&handle) else {
                return Ok(JsValue::undefined());
            };
            let next = dom::next_sibling(&handle);
            for node in nodes {
                dom::insert_before_node(&parent, node, next.as_ref());
            }
        }
        _ => return Err(js_err("insertAdjacentHTML: invalid position")),
    }
    Ok(JsValue::undefined())
}

fn native_prepend(this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let first = dom::children(&handle).into_iter().next();
    for arg in args {
        let node = js_value_to_node(arg, ctx)?;
        dom::insert_before_node(&handle, node, first.as_ref());
    }
    Ok(JsValue::undefined())
}

fn native_append(this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    for arg in args {
        let node = js_value_to_node(arg, ctx)?;
        dom::remove_node(&node);
        dom::append_node(&handle, node);
    }
    Ok(JsValue::undefined())
}

fn native_add_event_listener(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let event_type = arg_string(args, 0, ctx)?;
    let handler = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    if handler.is_callable() {
        let id = obj_id_for_handle(&handle);
        LISTENERS.with(|l| {
            l.borrow_mut()
                .entry(id)
                .or_default()
                .entry(event_type)
                .or_default()
                .push(handler)
        });
    }
    Ok(JsValue::undefined())
}

fn native_remove_event_listener(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let event_type = arg_string(args, 0, ctx)?;
    let handler = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    let id = obj_id_for_handle(&handle);
    LISTENERS.with(|l| {
        if let Some(by_type) = l.borrow_mut().get_mut(&id) {
            if let Some(list) = by_type.get_mut(&event_type) {
                list.retain(|h| h != &handler);
            }
        }
    });
    Ok(JsValue::undefined())
}

fn native_dispatch_event(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let event_value = args.get(0).cloned().unwrap_or_else(JsValue::undefined);
    let event_obj = event_value
        .as_object()
        .ok_or_else(|| js_err("dispatchEvent needs an event object"))?;
    let event_type = obj_string(&event_obj, "type", ctx)?;
    if event_type.is_empty() {
        return Err(js_err("dispatchEvent: event has no type"));
    }
    dispatch_event_at(ctx, handle, &event_type, event_value)?;
    Ok(JsValue::from(true))
}

/// Dispatch an event at `target`, bubbling up to the document root.
/// `event` is the JS event object (its `target` / `currentTarget` are
/// set as it bubbles).
fn dispatch_event_at(
    ctx: &mut Context,
    target: Handle,
    event_type: &str,
    event: JsValue,
) -> JsResult<()> {
    let event_obj = event.as_object().ok_or_else(|| js_err("not an event"))?;
    // Build the bubble path: target, parent, …, root.
    let mut path: Vec<Handle> = vec![target.clone()];
    let mut cur = dom::parent(&target);
    while let Some(p) = cur {
        path.push(p.clone());
        cur = dom::parent(&p);
    }
    // Target phase, then bubbling.
    let mut stopped = false;
    for (i, node) in path.iter().enumerate() {
        if stopped {
            break;
        }
        let node_id = obj_id_for_handle(node);
        let target_value = wrap_element(ctx, target.clone())?;
        let current_value = wrap_element(ctx, node.clone())?;
        event_obj.set(js_string!("target"), target_value, false, ctx)?;
        event_obj.set(js_string!("currentTarget"), current_value.clone(), false, ctx)?;
        // (eventPhase is left at 0; pages rarely read it.)
        let _ = i;
        let handlers: Vec<JsValue> = LISTENERS.with(|l| {
            l.borrow()
                .get(&node_id)
                .and_then(|m| m.get(event_type))
                .cloned()
                .unwrap_or_default()
        });
        for handler in handlers {
            if event_obj
                .get(js_string!("__uniq_stop_immediate"), ctx)?
                .as_boolean()
                .unwrap_or(false)
            {
                break;
            }
            // Handlers run with `this` = the current target element.
            let _ = call_function(&handler, &current_value, &[event.clone()], ctx);
            if event_obj
                .get(js_string!("__uniq_stop"), ctx)?
                .as_boolean()
                .unwrap_or(false)
            {
                stopped = true;
                break;
            }
        }
    }
    // Window listeners (bubble phase only).
    if !stopped {
        let handlers: Vec<JsValue> = WINDOW_LISTENERS.with(|l| {
            l.borrow()
                .get(event_type)
                .cloned()
                .unwrap_or_default()
        });
        for handler in handlers {
            let _ = call_function(&handler, &JsValue::undefined(), &[event.clone()], ctx);
        }
    }
    Ok(())
}

/// Create a plain JS event object: `{type, bubbles, cancelable, ...}`.
fn make_event(ctx: &mut Context, event_type: &str, target: &Handle) -> JsResult<JsValue> {
    let obj = JsObject::with_object_proto(ctx.intrinsics());
    obj.set(
        js_string!("type"),
        JsValue::from(JsString::from(event_type)),
        false,
        ctx,
    )?;
    let target_value = wrap_element(ctx, target.clone())?;
    obj.set(js_string!("target"), target_value.clone(), false, ctx)?;
    obj.set(js_string!("currentTarget"), target_value, false, ctx)?;
    obj.set(js_string!("bubbles"), JsValue::from(true), false, ctx)?;
    obj.set(js_string!("cancelable"), JsValue::from(true), false, ctx)?;
    obj.set(
        js_string!("defaultPrevented"),
        JsValue::from(false),
        false,
        ctx,
    )?;
    obj.set(
        js_string!("__uniq_stop"),
        JsValue::from(false),
        false,
        ctx,
    )?;
    obj.set(
        js_string!("__uniq_stop_immediate"),
        JsValue::from(false),
        false,
        ctx,
    )?;
    define_method(ctx, &obj, "preventDefault", native_event_prevent_default)?;
    define_method(ctx, &obj, "stopPropagation", native_event_stop_propagation)?;
    define_method(
        ctx,
        &obj,
        "stopImmediatePropagation",
        native_event_stop_immediate,
    )?;
    Ok(JsValue::from(obj))
}

fn native_event_prevent_default(
    this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    if let Some(obj) = this.as_object() {
        obj.set(js_string!("defaultPrevented"), JsValue::from(true), false, ctx)?;
    }
    Ok(JsValue::undefined())
}

fn native_event_stop_propagation(
    this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    if let Some(obj) = this.as_object() {
        obj.set(js_string!("__uniq_stop"), JsValue::from(true), false, ctx)?;
    }
    Ok(JsValue::undefined())
}

fn native_event_stop_immediate(
    this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    if let Some(obj) = this.as_object() {
        obj.set(js_string!("__uniq_stop"), JsValue::from(true), false, ctx)?;
        obj.set(js_string!("__uniq_stop_immediate"), JsValue::from(true), false, ctx)?;
    }
    Ok(JsValue::undefined())
}

fn native_matches(this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let selector = arg_string(args, 0, ctx)?;
    let Some(selectors) = parse_selector_list(&selector) else {
        return Err(js_err("invalid selector"));
    };
    Ok(JsValue::from(
        selectors
            .iter()
            .any(|s| crate::css::matches_selector(s, &handle)),
    ))
}

fn native_closest(this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let mut cur = Some(this_handle(this, ctx)?);
    let selector = arg_string(args, 0, ctx)?;
    let Some(selectors) = parse_selector_list(&selector) else {
        return Err(js_err("invalid selector"));
    };
    while let Some(node) = cur {
        if selectors
            .iter()
            .any(|s| crate::css::matches_selector(s, &node))
        {
            return wrap_element(ctx, node);
        }
        cur = dom::parent(&node);
    }
    Ok(JsValue::null())
}

fn native_el_get_elements_by_tag_name(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let tag = arg_string(args, 0, ctx)?.to_ascii_lowercase();
    let mut values = Vec::new();
    for el in dom::all_elements(&handle) {
        let matches = tag == "*"
            || dom::tag_name(&el)
                .map(|t| t.eq_ignore_ascii_case(&tag))
                .unwrap_or(false);
        if matches {
            values.push(wrap_element(ctx, el)?);
        }
    }
    Ok(JsValue::from(JsArray::from_iter(values, ctx)))
}

fn native_el_get_elements_by_class_name(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let class = arg_string(args, 0, ctx)?;
    let mut values = Vec::new();
    for el in dom::all_elements(&handle) {
        let has = dom::attr(&el, "class")
            .map(|v| v.split_whitespace().any(|c| c == class))
            .unwrap_or(false);
        if has {
            values.push(wrap_element(ctx, el)?);
        }
    }
    Ok(JsValue::from(JsArray::from_iter(values, ctx)))
}

fn native_el_query_selector(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let selector = arg_string(args, 0, ctx)?;
    let Some(selectors) = parse_selector_list(&selector) else {
        return Err(js_err("invalid selector"));
    };
    for el in dom::all_elements(&handle) {
        if selectors
            .iter()
            .any(|s| crate::css::matches_selector(s, &el))
        {
            return wrap_element(ctx, el);
        }
    }
    Ok(JsValue::null())
}

fn native_el_query_selector_all(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let selector = arg_string(args, 0, ctx)?;
    let Some(selectors) = parse_selector_list(&selector) else {
        return Err(js_err("invalid selector"));
    };
    let mut values = Vec::new();
    for el in dom::all_elements(&handle) {
        if selectors
            .iter()
            .any(|s| crate::css::matches_selector(s, &el))
        {
            values.push(wrap_element(ctx, el)?);
        }
    }
    Ok(JsValue::from(JsArray::from_iter(values, ctx)))
}

// --- text / html accessors -------------------------------------------------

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

fn native_get_outer_html(
    this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let mut out = String::new();
    serialize_node(&handle, &mut out);
    Ok(JsValue::from(JsString::from(out)))
}

fn native_set_outer_html(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    // Parse the replacement and swap it in place of this node.
    let handle = this_handle(this, ctx)?;
    let html = arg_string(args, 0, ctx)?;
    let fragment = crate::dom::parse_html(html.as_bytes());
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
    if let Some(parent) = dom::parent(&handle) {
        for kid in &kids {
            dom::insert_before_node(&parent, kid.clone(), Some(&handle));
        }
        dom::remove_node(&handle);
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

// --- traversal accessors ---------------------------------------------------

macro_rules! node_getter {
    ($fn_name:ident, $expr:expr) => {
        fn $fn_name(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
            let handle = this_handle(this, ctx)?;
            let result: Option<Handle> = $expr(&handle);
            match result {
                Some(node) => wrap_element(ctx, node),
                None => Ok(JsValue::null()),
            }
        }
    };
}

node_getter!(native_get_parent_node, |n: &Handle| dom::parent(n));
node_getter!(native_get_parent_element, |n: &Handle| {
    dom::parent(n).filter(|p| dom::is_element(p))
});
node_getter!(native_get_first_child, |n: &Handle| dom::children(n)
    .into_iter()
    .next());
node_getter!(native_get_last_child, |n: &Handle| dom::children(n)
    .into_iter()
    .last());
node_getter!(native_get_next_sibling, |n: &Handle| dom::next_sibling(n));
node_getter!(native_get_previous_sibling, |n: &Handle| {
    dom::prev_sibling(n)
});
node_getter!(native_get_first_element_child, |n: &Handle| {
    dom::element_children(n).into_iter().next()
});
node_getter!(native_get_last_element_child, |n: &Handle| {
    dom::element_children(n).into_iter().last()
});
node_getter!(native_get_next_element_sibling, |n: &Handle| {
    dom::next_element_sibling(n)
});
node_getter!(native_get_previous_element_sibling, |n: &Handle| {
    dom::prev_element_sibling(n)
});

fn native_get_children(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let mut values = Vec::new();
    for child in dom::element_children(&handle) {
        values.push(wrap_element(ctx, child)?);
    }
    Ok(JsValue::from(JsArray::from_iter(values, ctx)))
}

fn native_get_child_nodes(
    this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let mut values = Vec::new();
    for child in dom::children(&handle) {
        if dom::is_element(&child) {
            values.push(wrap_element(ctx, child)?);
        } else if dom::is_text(&child) {
            // Text nodes are not wrapped as elements; expose them as
            // plain objects with nodeType 3 and textContent.
            let obj = JsObject::with_object_proto(ctx.intrinsics());
            obj.set(js_string!("nodeType"), JsValue::from(3.0), false, ctx)?;
            obj.set(
                js_string!("textContent"),
                JsValue::from(JsString::from(dom::text_content(&child))),
                false,
                ctx,
            )?;
            obj.set(js_string!("nodeName"), JsValue::from(JsString::from("#text")), false, ctx)?;
            values.push(JsValue::from(obj));
        }
    }
    Ok(JsValue::from(JsArray::from_iter(values, ctx)))
}

fn native_get_tag_name(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let tag = dom::tag_name(&handle).unwrap_or_default();
    Ok(JsValue::from(JsString::from(tag.to_ascii_uppercase())))
}

fn native_get_node_name(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let tag = dom::tag_name(&handle).unwrap_or_default();
    Ok(JsValue::from(JsString::from(tag.to_ascii_uppercase())))
}

fn native_get_node_type(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let _ = this_handle(this, ctx)?;
    Ok(JsValue::from(1.0)) // ELEMENT_NODE
}

fn native_get_offset_width(
    this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let w = dom::layout_size(&handle).map(|(w, _)| w).unwrap_or(0.0);
    Ok(JsValue::from(w as f64))
}

fn native_get_offset_height(
    this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let h = dom::layout_size(&handle).map(|(_, h)| h).unwrap_or(0.0);
    Ok(JsValue::from(h as f64))
}

// --- classList -------------------------------------------------------------

fn class_list_handle(this: &JsValue, ctx: &mut Context) -> JsResult<Handle> {
    this_handle(this, ctx)
}

fn classes_of(handle: &Handle) -> Vec<String> {
    dom::attr(handle, "class")
        .map(|v| v.split_whitespace().map(|s| s.to_string()).collect())
        .unwrap_or_default()
}

fn set_classes(handle: &Handle, classes: &[String]) {
    dom::set_attr(handle, "class", &classes.join(" "));
}

fn native_class_list_add(this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let handle = class_list_handle(this, ctx)?;
    let mut classes = classes_of(&handle);
    for arg in args {
        let name = arg.to_string(ctx)?.to_std_string_lossy();
        if !name.is_empty() && !classes.iter().any(|c| c == &name) {
            classes.push(name);
        }
    }
    set_classes(&handle, &classes);
    Ok(JsValue::undefined())
}

fn native_class_list_remove(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = class_list_handle(this, ctx)?;
    let mut classes = classes_of(&handle);
    for arg in args {
        let name = arg.to_string(ctx)?.to_std_string_lossy();
        classes.retain(|c| c != &name);
    }
    set_classes(&handle, &classes);
    Ok(JsValue::undefined())
}

fn native_class_list_toggle(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = class_list_handle(this, ctx)?;
    let name = arg_string(args, 0, ctx)?;
    let mut classes = classes_of(&handle);
    let present = classes.iter().any(|c| c == &name);
    let force = args.get(1).and_then(|v| v.as_boolean());
    let add = force.unwrap_or(!present);
    if add {
        if !present {
            classes.push(name);
        }
    } else {
        classes.retain(|c| c != &name);
    }
    set_classes(&handle, &classes);
    Ok(JsValue::from(add))
}

fn native_class_list_contains(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = class_list_handle(this, ctx)?;
    let name = arg_string(args, 0, ctx)?;
    Ok(JsValue::from(classes_of(&handle).iter().any(|c| c == &name)))
}

fn native_class_list_item(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = class_list_handle(this, ctx)?;
    let idx = args
        .get(0)
        .and_then(|v| v.as_number())
        .unwrap_or(-1.0) as i64;
    let classes = classes_of(&handle);
    match classes.get(idx as usize) {
        Some(c) => Ok(JsValue::from(JsString::from(c.clone()))),
        None => Ok(JsValue::null()),
    }
}

fn native_class_list_length(
    this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = class_list_handle(this, ctx)?;
    Ok(JsValue::from(classes_of(&handle).len() as f64))
}

// --- style object ----------------------------------------------------------

fn style_handle(this: &JsValue, ctx: &mut Context) -> JsResult<Handle> {
    this_handle(this, ctx)
}

fn native_style_set_property(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = style_handle(this, ctx)?;
    let name = arg_string(args, 0, ctx)?;
    let value = arg_string(args, 1, ctx)?;
    let obj = this.as_object().ok_or_else(|| js_err("not an object"))?;
    let camel = kebab_to_camel(&name);
    obj.set(JsString::from(camel), JsValue::from(JsString::from(value.clone())), false, ctx)?;
    // Write through to the style attribute immediately.
    let mut decls = dom::attr(&handle, "style")
        .map(|s| crate::css::parse_inline_style(&s))
        .unwrap_or_default();
    decls.retain(|d| d.name != name);
    decls.push(crate::css::Declaration {
        name: name.clone(),
        value,
        important: false,
    });
    let css = decls
        .iter()
        .map(|d| format!("{}: {};", d.name, d.value))
        .collect::<Vec<_>>()
        .join(" ");
    dom::set_attr(&handle, "style", &css);
    Ok(JsValue::undefined())
}

fn native_style_get_property_value(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = style_handle(this, ctx)?;
    let name = arg_string(args, 0, ctx)?;
    let obj = this.as_object().ok_or_else(|| js_err("not an object"))?;
    let camel = kebab_to_camel(&name);
    let v = obj.get(JsString::from(camel), ctx)?;
    if v.is_undefined() {
        // Fall back to the style attribute.
        let value = dom::attr(&handle, "style")
            .map(|s| crate::css::parse_inline_style(&s))
            .unwrap_or_default()
            .into_iter()
            .find(|d| d.name == name)
            .map(|d| d.value)
            .unwrap_or_default();
        Ok(JsValue::from(JsString::from(value)))
    } else {
        Ok(v)
    }
}

fn native_style_remove_property(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = style_handle(this, ctx)?;
    let name = arg_string(args, 0, ctx)?;
    let obj = this.as_object().ok_or_else(|| js_err("not an object"))?;
    let camel = kebab_to_camel(&name);
    obj.delete_property_or_throw(JsString::from(camel), ctx)?;
    let mut decls = dom::attr(&handle, "style")
        .map(|s| crate::css::parse_inline_style(&s))
        .unwrap_or_default();
    decls.retain(|d| d.name != name);
    let css = decls
        .iter()
        .map(|d| format!("{}: {};", d.name, d.value))
        .collect::<Vec<_>>()
        .join(" ");
    dom::set_attr(&handle, "style", &css);
    Ok(JsValue::from(JsString::from(String::new())))
}

fn native_style_get_css_text(
    this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = style_handle(this, ctx)?;
    Ok(JsValue::from(JsString::from(
        dom::attr(&handle, "style").unwrap_or_default(),
    )))
}

fn native_style_set_css_text(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let handle = style_handle(this, ctx)?;
    let css = arg_string(args, 0, ctx)?;
    dom::set_attr(&handle, "style", &css);
    // Re-seed the data properties from the new text.
    let obj = this.as_object().ok_or_else(|| js_err("not an object"))?;
    for decl in crate::css::parse_inline_style(&css) {
        let camel = kebab_to_camel(&decl.name);
        obj.set(
            JsString::from(camel),
            JsValue::from(JsString::from(decl.value)),
            false,
            ctx,
        )?;
    }
    Ok(JsValue::undefined())
}

// --- media API -------------------------------------------------------------

/// Add the `HTMLMediaElement` surface to a `<video>` / `<audio>` object.
fn add_media_api(ctx: &mut Context, obj: &JsObject) -> JsResult<()> {
    define_method(ctx, obj, "play", native_media_play)?;
    define_method(ctx, obj, "pause", native_media_pause)?;
    define_method(ctx, obj, "load", native_media_load)?;
    define_method(ctx, obj, "canPlayType", native_media_can_play_type)?;
    define_accessor(ctx, obj, "currentTime", native_media_get_current_time, native_media_set_current_time)?;
    define_accessor(ctx, obj, "volume", native_media_get_volume, native_media_set_volume)?;
    define_accessor(ctx, obj, "muted", native_media_get_muted, native_media_set_muted)?;
    define_accessor(ctx, obj, "loop", native_media_get_loop, native_media_set_loop)?;
    define_accessor(ctx, obj, "autoplay", native_media_get_autoplay, native_media_set_autoplay)?;
    define_accessor(ctx, obj, "controls", native_media_get_controls, native_media_set_controls)?;
    define_getter(ctx, obj, "duration", native_media_get_duration)?;
    define_getter(ctx, obj, "paused", native_media_get_paused)?;
    define_getter(ctx, obj, "currentSrc", native_media_get_current_src)?;
    define_getter(ctx, obj, "readyState", native_media_get_ready_state)?;
    define_getter(ctx, obj, "networkState", native_media_get_network_state)?;
    define_getter(ctx, obj, "error", native_media_get_error)?;
    Ok(())
}

fn media_state(ctx: &mut Context, this: &JsValue) -> JsResult<Rc<RefCell<crate::media::MediaState>>> {
    let obj = this
        .as_object()
        .ok_or_else(|| js_err("media method called on a non-element"))?;
    let id = obj_id(&obj, ctx)?;
    let registry = MEDIA.with(|m| m.borrow().clone());
    let Some(registry) = registry else {
        return Err(js_err("no media registry"));
    };
    Ok(registry.state_for(id))
}

fn native_media_play(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let handle = this_handle(this, ctx)?;
    let state = media_state(ctx, this)?;
    let src = dom::attr(&handle, "src").unwrap_or_else(|| {
        dom::element_children(&handle)
            .into_iter()
            .find(|c| dom::tag_name(c).as_deref() == Some("source"))
            .and_then(|s| dom::attr(&s, "src"))
            .unwrap_or_default()
    });
    let mut st = state.borrow_mut();
    st.src = src.clone();
    st.current_src = src.clone();
    if src.is_empty() {
        st.network_state = 3;
        return Ok(JsValue::from(JsPromise::reject(
            js_err("play() failed: no source"),
            ctx,
        )?));
    }
    // Ask the backend to load. The built-in backend has no decoder, so
    // this fails honestly; a platform backend (MediaCodec) succeeds.
    let loaded = MEDIA.with(|m| {
        m.borrow()
            .as_ref()
            .map(|r| r.load(&src))
            .unwrap_or(Err("no media registry".to_string()))
    });
    match loaded {
        Ok(duration) => {
            st.duration = duration;
            st.ready_state = 4;
            st.network_state = 1;
            st.playable = true;
            st.paused = false;
            st.error = None;
            Ok(JsValue::from(JsPromise::resolve(JsValue::undefined(), ctx)?))
        }
        Err(e) => {
            st.network_state = 3;
            st.ready_state = 0;
            st.playable = false;
            st.error = Some(e.clone());
            Ok(JsValue::from(JsPromise::reject(js_err(&e), ctx)?))
        }
    }
}

fn native_media_pause(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let state = media_state(ctx, this)?;
    let mut st = state.borrow_mut();
    st.paused = true;
    MEDIA.with(|m| {
        if let Some(r) = m.borrow().as_ref() {
            r.pause();
        }
    });
    Ok(JsValue::undefined())
}

fn native_media_load(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let state = media_state(ctx, this)?;
    let mut st = state.borrow_mut();
    st.network_state = 2;
    st.ready_state = 0;
    st.current_time = 0.0;
    Ok(JsValue::undefined())
}

fn native_media_can_play_type(
    _this: &JsValue,
    _args: &[JsValue],
    _ctx: &mut Context,
) -> JsResult<JsValue> {
    // No decoder in this engine: nothing can play (yet).
    Ok(JsValue::from(JsString::from("")))
}

fn native_media_get_current_time(
    this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let state = media_state(ctx, this)?;
    let t = state.borrow().current_time;
    Ok(JsValue::from(t))
}

fn native_media_set_current_time(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let state = media_state(ctx, this)?;
    let t = args.get(0).and_then(|v| v.as_number()).unwrap_or(0.0);
    state.borrow_mut().current_time = t.max(0.0);
    Ok(JsValue::undefined())
}

fn native_media_get_volume(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let state = media_state(ctx, this)?;
    let v = state.borrow().volume;
    Ok(JsValue::from(v))
}

fn native_media_set_volume(this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let state = media_state(ctx, this)?;
    let v = args.get(0).and_then(|v| v.as_number()).unwrap_or(1.0);
    state.borrow_mut().volume = v.clamp(0.0, 1.0);
    Ok(JsValue::undefined())
}

macro_rules! media_bool_accessor {
    ($get_fn:ident, $set_fn:ident, $field:ident) => {
        fn $get_fn(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
            let state = media_state(ctx, this)?;
            let v = state.borrow().$field;
            Ok(JsValue::from(v))
        }
        fn $set_fn(this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
            let state = media_state(ctx, this)?;
            let v = args.get(0).map(|v| v.as_boolean().unwrap_or(false)).unwrap_or(false);
            state.borrow_mut().$field = v;
            Ok(JsValue::undefined())
        }
    };
}

media_bool_accessor!(native_media_get_muted, native_media_set_muted, muted);
media_bool_accessor!(native_media_get_loop, native_media_set_loop, loop_);
media_bool_accessor!(native_media_get_autoplay, native_media_set_autoplay, autoplay);
media_bool_accessor!(native_media_get_controls, native_media_set_controls, controls);

fn native_media_get_duration(
    this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let state = media_state(ctx, this)?;
    let d = state.borrow().duration_js();
    Ok(JsValue::from(d))
}

fn native_media_get_paused(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let state = media_state(ctx, this)?;
    let p = state.borrow().paused;
    Ok(JsValue::from(p))
}

fn native_media_get_current_src(
    this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let state = media_state(ctx, this)?;
    let src = state.borrow().current_src.clone();
    Ok(JsValue::from(JsString::from(src)))
}

fn native_media_get_ready_state(
    this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let state = media_state(ctx, this)?;
    let s = state.borrow().ready_state;
    Ok(JsValue::from(s as f64))
}

fn native_media_get_network_state(
    this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let state = media_state(ctx, this)?;
    let s = state.borrow().network_state;
    Ok(JsValue::from(s as f64))
}

fn native_media_get_error(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let state = media_state(ctx, this)?;
    let error = state.borrow().error.clone();
    match &error {
        Some(msg) => {
            let obj = JsObject::with_object_proto(ctx.intrinsics());
            obj.set(js_string!("code"), JsValue::from(4.0), false, ctx)?;
            obj.set(js_string!("message"), JsValue::from(JsString::from(msg.clone())), false, ctx)?;
            Ok(JsValue::from(obj))
        }
        None => Ok(JsValue::null()),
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

fn native_doc_get_elements_by_tag_name(
    _this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let Some(root) = document_root() else {
        return Ok(JsValue::from(JsArray::from_iter(std::iter::empty(), ctx)));
    };
    let tag = arg_string(args, 0, ctx)?.to_ascii_lowercase();
    let mut values = Vec::new();
    for el in dom::all_elements(&root) {
        let matches = tag == "*"
            || dom::tag_name(&el)
                .map(|t| t.eq_ignore_ascii_case(&tag))
                .unwrap_or(false);
        if matches {
            values.push(wrap_element(ctx, el)?);
        }
    }
    Ok(JsValue::from(JsArray::from_iter(values, ctx)))
}

fn native_doc_get_elements_by_class_name(
    _this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let Some(root) = document_root() else {
        return Ok(JsValue::from(JsArray::from_iter(std::iter::empty(), ctx)));
    };
    let class = arg_string(args, 0, ctx)?;
    let mut values = Vec::new();
    for el in dom::all_elements(&root) {
        let has = dom::attr(&el, "class")
            .map(|v| v.split_whitespace().any(|c| c == class))
            .unwrap_or(false);
        if has {
            values.push(wrap_element(ctx, el)?);
        }
    }
    Ok(JsValue::from(JsArray::from_iter(values, ctx)))
}

fn native_doc_add_event_listener(
    _this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let Some(root) = document_root() else {
        return Ok(JsValue::undefined());
    };
    let event_type = arg_string(args, 0, ctx)?;
    let handler = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    if handler.is_callable() {
        let id = obj_id_for_handle(&root);
        LISTENERS.with(|l| {
            l.borrow_mut()
                .entry(id)
                .or_default()
                .entry(event_type)
                .or_default()
                .push(handler)
        });
    }
    Ok(JsValue::undefined())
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

fn native_set_title(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let Some(root) = document_root() else {
        return Ok(JsValue::undefined());
    };
    let title = arg_string(args, 0, ctx)?;
    if let Some(title_el) = dom::all_elements(&root)
        .into_iter()
        .find(|el| dom::tag_name(el).as_deref() == Some("title"))
    {
        dom::set_text_content(&title_el, &title);
    } else if let Some(head) = dom::all_elements(&root)
        .into_iter()
        .find(|el| dom::tag_name(el).as_deref() == Some("head"))
    {
        let title_el = dom::create_element("title");
        dom::set_text_content(&title_el, &title);
        dom::append_node(&head, title_el);
    }
    Ok(JsValue::undefined())
}

fn find_doc_element(tag: &str) -> Option<Handle> {
    document_root().and_then(|root| {
        dom::all_elements(&root)
            .into_iter()
            .find(|el| dom::tag_name(el).as_deref() == Some(tag))
    })
}

fn native_get_body(_this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    match find_doc_element("body") {
        Some(el) => wrap_element(ctx, el),
        None => Ok(JsValue::null()),
    }
}

fn native_get_document_element(
    _this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    match find_doc_element("html") {
        Some(el) => wrap_element(ctx, el),
        None => Ok(JsValue::null()),
    }
}

fn native_get_head(_this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    match find_doc_element("head") {
        Some(el) => wrap_element(ctx, el),
        None => Ok(JsValue::null()),
    }
}

fn native_get_cookie(_this: &JsValue, _args: &[JsValue], _ctx: &mut Context) -> JsResult<JsValue> {
    let url = CURRENT_URL.with(|u| u.borrow().clone());
    let parsed = url::Url::parse(&url).ok();
    let value = FETCHER.with(|f| {
        f.borrow()
            .as_ref()
            .and_then(|fetcher| {
                parsed
                    .as_ref()
                    .map(|u| fetcher.borrow().jar.document_cookie(u))
            })
            .unwrap_or_default()
    });
    Ok(JsValue::from(JsString::from(value)))
}

fn native_set_cookie(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let value = arg_string(args, 0, ctx)?;
    let url = CURRENT_URL.with(|u| u.borrow().clone());
    if let Ok(parsed) = url::Url::parse(&url) {
        FETCHER.with(|f| {
            if let Some(fetcher) = f.borrow().as_ref() {
                fetcher.borrow_mut().jar.set_document_cookie(&value, &parsed);
            }
        });
    }
    Ok(JsValue::undefined())
}

fn native_get_ready_state(
    _this: &JsValue,
    _args: &[JsValue],
    _ctx: &mut Context,
) -> JsResult<JsValue> {
    let state = READY_STATE.with(|s| s.borrow().clone());
    Ok(JsValue::from(JsString::from(state)))
}

// --- window: timers --------------------------------------------------------

fn next_timer_id() -> u32 {
    NEXT_TIMER_ID.with(|n| {
        let mut n = n.borrow_mut();
        let id = *n;
        *n = n.wrapping_add(1).max(1);
        id
    })
}

fn native_set_timeout(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let func = args.get(0).cloned().unwrap_or_else(JsValue::undefined);
    let delay = args
        .get(1)
        .and_then(|v| v.as_number())
        .unwrap_or(0.0)
        .max(0.0) as u64;
    let extra: Vec<JsValue> = args.get(2..).unwrap_or(&[]).to_vec();
    let _ = ctx;
    if !func.is_callable() {
        return Err(js_err("setTimeout: first argument is not a function"));
    }
    let id = next_timer_id();
    TIMERS.with(|t| {
        t.borrow_mut().push(Timer {
            id,
            due: Instant::now() + Duration::from_millis(delay),
            interval: None,
            kind: TimerKind::Function { func, args: extra },
        })
    });
    Ok(JsValue::from(id as f64))
}

fn native_set_interval(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let func = args.get(0).cloned().unwrap_or_else(JsValue::undefined);
    let delay = args
        .get(1)
        .and_then(|v| v.as_number())
        .unwrap_or(0.0)
        .max(0.0) as u64;
    let extra: Vec<JsValue> = args.get(2..).unwrap_or(&[]).to_vec();
    let _ = ctx;
    if !func.is_callable() {
        return Err(js_err("setInterval: first argument is not a function"));
    }
    let id = next_timer_id();
    TIMERS.with(|t| {
        t.borrow_mut().push(Timer {
            id,
            due: Instant::now() + Duration::from_millis(delay),
            interval: Some(Duration::from_millis(delay.max(1))),
            kind: TimerKind::Function { func, args: extra },
        })
    });
    Ok(JsValue::from(id as f64))
}

fn native_clear_timeout(_this: &JsValue, args: &[JsValue], _ctx: &mut Context) -> JsResult<JsValue> {
    let id = args.get(0).and_then(|v| v.as_number()).unwrap_or(0.0) as u32;
    TIMERS.with(|t| t.borrow_mut().retain(|timer| timer.id != id));
    Ok(JsValue::undefined())
}

fn native_request_animation_frame(
    _this: &JsValue,
    args: &[JsValue],
    _ctx: &mut Context,
) -> JsResult<JsValue> {
    let func = args.get(0).cloned().unwrap_or_else(JsValue::undefined);
    if !func.is_callable() {
        return Err(js_err("requestAnimationFrame: argument is not a function"));
    }
    let id = next_timer_id();
    TIMERS.with(|t| {
        t.borrow_mut().push(Timer {
            id,
            due: Instant::now() + Duration::from_millis(16),
            interval: None,
            kind: TimerKind::Function {
                func,
                args: vec![JsValue::from(0.0)],
            },
        })
    });
    Ok(JsValue::from(id as f64))
}

// --- window: fetch ---------------------------------------------------------

fn status_text(status: u16) -> &'static str {
    match status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        301 => "Moved Permanently",
        302 => "Found",
        304 => "Not Modified",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "",
    }
}

thread_local! {
    /// Response bodies for fetch(): response id → body bytes.
    static RESPONSES: RefCell<HashMap<u32, Vec<u8>>> = RefCell::new(HashMap::new());
    static NEXT_RESPONSE_ID: RefCell<u32> = RefCell::new(1);
}

fn make_response(ctx: &mut Context, resp: &crate::net::FetchResponse) -> JsResult<JsValue> {
    let id = NEXT_RESPONSE_ID.with(|n| {
        let mut n = n.borrow_mut();
        let id = *n;
        *n = n.wrapping_add(1).max(1);
        id
    });
    RESPONSES.with(|r| r.borrow_mut().insert(id, resp.body.clone()));
    let obj = JsObject::with_object_proto(ctx.intrinsics());
    obj.set(js_string!("__uniq_resp_id"), JsValue::from(id as f64), false, ctx)?;
    obj.set(
        js_string!("ok"),
        JsValue::from(resp.is_ok()),
        false,
        ctx,
    )?;
    obj.set(js_string!("status"), JsValue::from(resp.status as f64), false, ctx)?;
    obj.set(
        js_string!("statusText"),
        JsValue::from(JsString::from(status_text(resp.status))),
        false,
        ctx,
    )?;
    obj.set(
        js_string!("url"),
        JsValue::from(JsString::from(resp.url.clone())),
        false,
        ctx,
    )?;
    // headers object
    let headers_obj = JsObject::with_object_proto(ctx.intrinsics());
    let headers = resp.headers.clone();
    let headers_id = id;
    HEADERS.with(|h| h.borrow_mut().insert(headers_id, headers));
    headers_obj.set(js_string!("__uniq_headers_id"), JsValue::from(headers_id as f64), false, ctx)?;
    define_method(ctx, &headers_obj, "get", native_headers_get)?;
    define_method(ctx, &headers_obj, "has", native_headers_has)?;
    obj.set(js_string!("headers"), JsValue::from(headers_obj), false, ctx)?;
    define_method(ctx, &obj, "text", native_response_text)?;
    define_method(ctx, &obj, "json", native_response_json)?;
    Ok(JsValue::from(obj))
}

thread_local! {
    /// Response headers for fetch(): response id → headers.
    static HEADERS: RefCell<HashMap<u32, Vec<(String, String)>>> = RefCell::new(HashMap::new());
}

fn prop_id(obj: &JsObject, name: &str, ctx: &mut Context) -> JsResult<u32> {
    let id = obj.get(JsString::from(name), ctx)?;
    Ok(id.as_number().unwrap_or(0.0) as u32)
}

/// A `PropertyKey` as a plain string, if it has one (symbols don't).
fn property_key_string(key: &PropertyKey) -> Option<String> {
    match key {
        PropertyKey::String(s) => Some(s.to_std_string_lossy()),
        PropertyKey::Index(i) => Some(i.get().to_string()),
        PropertyKey::Symbol(_) => None,
    }
}

fn native_headers_get(this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let name = arg_string(args, 0, ctx)?;
    let obj = this.as_object().ok_or_else(|| js_err("not an object"))?;
    let id = prop_id(&obj, "__uniq_headers_id", ctx)?;
    let value = HEADERS.with(|h| {
        h.borrow()
            .get(&id)
            .and_then(|headers| {
                headers
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(&name))
                    .map(|(_, v)| v.clone())
            })
    });
    match value {
        Some(v) => Ok(JsValue::from(JsString::from(v))),
        None => Ok(JsValue::null()),
    }
}

fn native_headers_has(this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let name = arg_string(args, 0, ctx)?;
    let obj = this.as_object().ok_or_else(|| js_err("not an object"))?;
    let id = prop_id(&obj, "__uniq_headers_id", ctx)?;
    let has = HEADERS.with(|h| {
        h.borrow()
            .get(&id)
            .map(|headers| headers.iter().any(|(n, _)| n.eq_ignore_ascii_case(&name)))
            .unwrap_or(false)
    });
    Ok(JsValue::from(has))
}

fn response_body(this: &JsValue, ctx: &mut Context) -> JsResult<Vec<u8>> {
    let obj = this.as_object().ok_or_else(|| js_err("not an object"))?;
    let id = prop_id(&obj, "__uniq_resp_id", ctx)?;
    Ok(RESPONSES
        .with(|r| r.borrow().get(&id).cloned())
        .unwrap_or_default())
}

fn native_response_text(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let body = response_body(this, ctx)?;
    let text = String::from_utf8_lossy(&body).into_owned();
    Ok(JsValue::from(JsPromise::resolve(
        JsValue::from(JsString::from(text)),
        ctx,
    )?))
}

fn native_response_json(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let body = response_body(this, ctx)?;
    let text = String::from_utf8_lossy(&body).into_owned();
    // JSON.parse(text)
    let global = ctx.global_object();
    let json = global.get(js_string!("JSON"), ctx)?;
    let json_obj = json.as_object().ok_or_else(|| js_err("no JSON"))?;
    let parse = json_obj.get(js_string!("parse"), ctx)?;
    let parsed = parse
        .as_callable()
        .ok_or_else(|| js_err("JSON.parse is not callable"))?
        .call(&JsValue::from(json_obj.clone()), &[JsValue::from(JsString::from(text))], ctx)?;
    Ok(JsValue::from(JsPromise::resolve(parsed, ctx)?))
}

fn native_fetch(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let url_arg = arg_string(args, 0, ctx)?;
    let base = CURRENT_URL.with(|u| u.borrow().clone());
    let resolved = match url::Url::parse(&url_arg) {
        Ok(u) => u.to_string(),
        Err(_) => match url::Url::parse(&base).and_then(|b| b.join(&url_arg)) {
            Ok(u) => u.to_string(),
            Err(_) => url_arg.clone(),
        },
    };
    // Options: {method, headers, body}
    let mut method = "GET".to_string();
    let mut headers: Vec<(String, String)> = Vec::new();
    let mut body: Vec<u8> = Vec::new();
    if let Some(options) = args.get(1).and_then(|v| v.as_object()) {
        if let Ok(m) = obj_string(&options, "method", ctx) {
            if !m.is_empty() {
                method = m.to_ascii_uppercase();
            }
        }
        if let Ok(b) = obj_string(&options, "body", ctx) {
            if !b.is_empty() {
                body = b.into_bytes();
            }
        }
        let headers_value = options.get(js_string!("headers"), ctx)?;
        if let Some(headers_obj) = headers_value.as_object() {
            for key in headers_obj.own_property_keys(ctx)? {
                let name = property_key_string(&key).unwrap_or_default();
                if name.is_empty() {
                    continue;
                }
                let value = obj_string(&headers_obj, &name, ctx)?;
                headers.push((name, value));
            }
        }
    }
    let result = FETCHER.with(|f| {
        f.borrow().as_ref().map(|fetcher| {
            fetcher
                .borrow_mut()
                .request(&method, &resolved, &headers, &body)
        })
    });
    match result {
        Some(Ok(resp)) => {
            let response_obj = make_response(ctx, &resp)?;
            Ok(JsValue::from(JsPromise::resolve(response_obj, ctx)?))
        }
        Some(Err(e)) => Ok(JsValue::from(JsPromise::reject(js_err(&e), ctx)?)),
        None => Ok(JsValue::from(JsPromise::reject(
            js_err("fetch: no fetcher"),
            ctx,
        )?)),
    }
}

// --- window: XMLHttpRequest ------------------------------------------------

thread_local! {
    /// XHR event listeners: xhr id → event type → handlers.
    static XHR_LISTENERS: RefCell<HashMap<u32, HashMap<String, Vec<JsValue>>>> =
        RefCell::new(HashMap::new());
}

fn make_xhr_object(ctx: &mut Context) -> JsResult<JsValue> {
    let id = NEXT_XHR_ID.with(|n| {
        let mut n = n.borrow_mut();
        let id = *n;
        *n = n.wrapping_add(1).max(1);
        id
    });
    let obj = JsObject::with_object_proto(ctx.intrinsics());
    obj.set(js_string!("__uniq_xhr_id"), JsValue::from(id as f64), false, ctx)?;
    let state = XhrState {
        method: String::new(),
        url: String::new(),
        async_flag: true,
        request_headers: Vec::new(),
        request_body: Vec::new(),
        ready_state: 0,
        status: 0,
        status_text: String::new(),
        response_text: String::new(),
        response_headers: Vec::new(),
        object: JsValue::from(obj.clone()),
    };
    XHRS.with(|x| x.borrow_mut().insert(id, state));
    define_method(ctx, &obj, "open", native_xhr_open)?;
    define_method(ctx, &obj, "send", native_xhr_send)?;
    define_method(ctx, &obj, "setRequestHeader", native_xhr_set_request_header)?;
    define_method(ctx, &obj, "getResponseHeader", native_xhr_get_response_header)?;
    define_method(
        ctx,
        &obj,
        "getAllResponseHeaders",
        native_xhr_get_all_response_headers,
    )?;
    define_method(ctx, &obj, "abort", native_xhr_abort)?;
    define_method(ctx, &obj, "addEventListener", native_xhr_add_event_listener)?;
    define_method(ctx, &obj, "removeEventListener", native_xhr_remove_event_listener)?;
    define_getter(ctx, &obj, "readyState", native_xhr_get_ready_state)?;
    define_getter(ctx, &obj, "status", native_xhr_get_status)?;
    define_getter(ctx, &obj, "statusText", native_xhr_get_status_text)?;
    define_getter(ctx, &obj, "responseText", native_xhr_get_response_text)?;
    define_getter(ctx, &obj, "response", native_xhr_get_response_text)?;
    // on* handler slots (plain data properties).
    for slot in ["onreadystatechange", "onload", "onerror", "onprogress", "ontimeout"] {
        obj.set(JsString::from(slot), JsValue::null(), false, ctx)?;
    }
    obj.set(js_string!("responseType"), JsValue::from(JsString::from("")), false, ctx)?;
    obj.set(js_string!("timeout"), JsValue::from(0.0), false, ctx)?;
    Ok(JsValue::from(obj))
}

fn xhr_id_of(this: &JsValue, ctx: &mut Context) -> JsResult<u32> {
    let obj = this.as_object().ok_or_else(|| js_err("not an XHR"))?;
    prop_id(&obj, "__uniq_xhr_id", ctx)
}

fn fire_xhr_event(ctx: &mut Context, xhr_id: u32, event_type: &str) -> JsResult<()> {
    let object = XHRS.with(|x| x.borrow().get(&xhr_id).map(|s| s.object.clone()));
    let Some(object) = object else {
        return Ok(());
    };
    // on* property handler.
    let slot = match event_type {
        "readystatechange" => "onreadystatechange",
        "load" => "onload",
        "error" => "onerror",
        _ => "",
    };
    if !slot.is_empty() {
        if let Some(obj) = object.as_object() {
            let handler = obj.get(JsString::from(slot), ctx)?;
            if handler.is_callable() {
                let _ = call_function(&handler, &object, &[], ctx);
            }
        }
    }
    // addEventListener handlers.
    let handlers: Vec<JsValue> = XHR_LISTENERS.with(|l| {
        l.borrow()
            .get(&xhr_id)
            .and_then(|m| m.get(event_type))
            .cloned()
            .unwrap_or_default()
    });
    for handler in handlers {
        let _ = call_function(&handler, &object, &[], ctx);
    }
    Ok(())
}

fn native_xhr_open(this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let id = xhr_id_of(this, ctx)?;
    let method = arg_string(args, 0, ctx)?.to_ascii_uppercase();
    let url_arg = arg_string(args, 1, ctx)?;
    let async_flag = args.get(2).and_then(|v| v.as_boolean()).unwrap_or(true);
    let base = CURRENT_URL.with(|u| u.borrow().clone());
    let resolved = match url::Url::parse(&url_arg) {
        Ok(u) => u.to_string(),
        Err(_) => match url::Url::parse(&base).and_then(|b| b.join(&url_arg)) {
            Ok(u) => u.to_string(),
            Err(_) => url_arg.clone(),
        },
    };
    XHRS.with(|x| {
        if let Some(state) = x.borrow_mut().get_mut(&id) {
            state.method = method;
            state.url = resolved;
            state.async_flag = async_flag;
            state.ready_state = 1;
        }
    });
    fire_xhr_event(ctx, id, "readystatechange")?;
    Ok(JsValue::undefined())
}

fn native_xhr_set_request_header(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let id = xhr_id_of(this, ctx)?;
    let name = arg_string(args, 0, ctx)?;
    let value = arg_string(args, 1, ctx)?;
    XHRS.with(|x| {
        if let Some(state) = x.borrow_mut().get_mut(&id) {
            state.request_headers.push((name, value));
        }
    });
    Ok(JsValue::undefined())
}

fn native_xhr_send(this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let id = xhr_id_of(this, ctx)?;
    let body = args
        .get(0)
        .map(|v| {
            if v.is_undefined() || v.is_null() {
                Vec::new()
            } else {
                v.to_string(ctx)
                    .map(|s| s.to_std_string_lossy().into_bytes())
                    .unwrap_or_default()
            }
        })
        .unwrap_or_default();
    let is_async = XHRS.with(|x| {
        x.borrow()
            .get(&id)
            .map(|s| s.async_flag)
            .unwrap_or(true)
    });
    XHRS.with(|x| {
        if let Some(state) = x.borrow_mut().get_mut(&id) {
            state.request_body = body;
        }
    });
    if is_async {
        // The fetch happens when the timer pump runs.
        let timer_id = next_timer_id();
        TIMERS.with(|t| {
            t.borrow_mut().push(Timer {
                id: timer_id,
                due: Instant::now(),
                interval: None,
                kind: TimerKind::XhrComplete { xhr_id: id },
            })
        });
    } else {
        complete_xhr(ctx, id)?;
    }
    Ok(JsValue::undefined())
}

/// Perform an XHR's fetch and update its state, firing events.
fn complete_xhr(ctx: &mut Context, xhr_id: u32) -> JsResult<()> {
    let (method, url, headers, body) = XHRS.with(|x| {
        x.borrow()
            .get(&xhr_id)
            .map(|s| {
                (
                    s.method.clone(),
                    s.url.clone(),
                    s.request_headers.clone(),
                    s.request_body.clone(),
                )
            })
            .unwrap_or_default()
    });
    let result = FETCHER.with(|f| {
        f.borrow().as_ref().map(|fetcher| {
            fetcher
                .borrow_mut()
                .request(&method, &url, &headers, &body)
        })
    });
    match result {
        Some(Ok(resp)) => {
            XHRS.with(|x| {
                if let Some(state) = x.borrow_mut().get_mut(&xhr_id) {
                    state.status = resp.status;
                    state.status_text = status_text(resp.status).to_string();
                    state.response_text = resp.text();
                    state.response_headers = resp.headers.clone();
                    state.ready_state = 4;
                }
            });
            fire_xhr_event(ctx, xhr_id, "readystatechange")?;
            fire_xhr_event(ctx, xhr_id, "load")?;
        }
        _ => {
            XHRS.with(|x| {
                if let Some(state) = x.borrow_mut().get_mut(&xhr_id) {
                    state.status = 0;
                    state.ready_state = 4;
                }
            });
            fire_xhr_event(ctx, xhr_id, "readystatechange")?;
            fire_xhr_event(ctx, xhr_id, "error")?;
        }
    }
    Ok(())
}

fn native_xhr_get_response_header(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let id = xhr_id_of(this, ctx)?;
    let name = arg_string(args, 0, ctx)?;
    let value = XHRS.with(|x| {
        x.borrow()
            .get(&id)
            .and_then(|s| {
                s.response_headers
                    .iter()
                    .find(|(n, _)| n.eq_ignore_ascii_case(&name))
                    .map(|(_, v)| v.clone())
            })
    });
    match value {
        Some(v) => Ok(JsValue::from(JsString::from(v))),
        None => Ok(JsValue::null()),
    }
}

fn native_xhr_get_all_response_headers(
    this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let id = xhr_id_of(this, ctx)?;
    let text = XHRS.with(|x| {
        x.borrow()
            .get(&id)
            .map(|s| {
                s.response_headers
                    .iter()
                    .map(|(n, v)| format!("{n}: {v}"))
                    .collect::<Vec<_>>()
                    .join("\r\n")
            })
            .unwrap_or_default()
    });
    Ok(JsValue::from(JsString::from(text)))
}

fn native_xhr_abort(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let id = xhr_id_of(this, ctx)?;
    XHRS.with(|x| {
        if let Some(state) = x.borrow_mut().get_mut(&id) {
            state.ready_state = 0;
        }
    });
    // Drop any pending completion timer for this XHR.
    TIMERS.with(|t| {
        t.borrow_mut().retain(|timer| {
            !matches!(timer.kind, TimerKind::XhrComplete { xhr_id } if xhr_id == id)
        })
    });
    Ok(JsValue::undefined())
}

fn native_xhr_add_event_listener(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let id = xhr_id_of(this, ctx)?;
    let event_type = arg_string(args, 0, ctx)?;
    let handler = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    if handler.is_callable() {
        XHR_LISTENERS.with(|l| {
            l.borrow_mut()
                .entry(id)
                .or_default()
                .entry(event_type)
                .or_default()
                .push(handler)
        });
    }
    Ok(JsValue::undefined())
}

fn native_xhr_remove_event_listener(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let id = xhr_id_of(this, ctx)?;
    let event_type = arg_string(args, 0, ctx)?;
    let handler = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    XHR_LISTENERS.with(|l| {
        if let Some(by_type) = l.borrow_mut().get_mut(&id) {
            if let Some(list) = by_type.get_mut(&event_type) {
                list.retain(|h| h != &handler);
            }
        }
    });
    Ok(JsValue::undefined())
}

macro_rules! xhr_getter {
    ($fn_name:ident, $field:ident, $as:expr) => {
        fn $fn_name(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
            let id = xhr_id_of(this, ctx)?;
            let value = XHRS.with(|x| x.borrow().get(&id).map(|s| s.$field.clone()));
            match value {
                Some(v) => Ok($as(v)),
                None => Ok(JsValue::undefined()),
            }
        }
    };
}

xhr_getter!(native_xhr_get_ready_state, ready_state, |v: u16| JsValue::from(
    v as f64
));
xhr_getter!(native_xhr_get_status, status, |v: u16| JsValue::from(
    v as f64
));
xhr_getter!(native_xhr_get_status_text, status_text, |v: String| JsValue::from(
    JsString::from(v)
));
xhr_getter!(native_xhr_get_response_text, response_text, |v: String| JsValue::from(
    JsString::from(v)
));

// --- window: storage ---------------------------------------------------------

fn make_storage_object(ctx: &mut Context, session: bool) -> JsResult<JsObject> {
    let obj = JsObject::with_object_proto(ctx.intrinsics());
    obj.set(
        js_string!("__uniq_session"),
        JsValue::from(session),
        false,
        ctx,
    )?;
    define_method(ctx, &obj, "getItem", native_storage_get_item)?;
    define_method(ctx, &obj, "setItem", native_storage_set_item)?;
    define_method(ctx, &obj, "removeItem", native_storage_remove_item)?;
    define_method(ctx, &obj, "clear", native_storage_clear)?;
    define_method(ctx, &obj, "key", native_storage_key)?;
    define_getter(ctx, &obj, "length", native_storage_length)?;
    Ok(obj)
}

fn storage_session(this: &JsValue, ctx: &mut Context) -> JsResult<bool> {
    let obj = this.as_object().ok_or_else(|| js_err("not an object"))?;
    Ok(obj
        .get(js_string!("__uniq_session"), ctx)?
        .as_boolean()
        .unwrap_or(false))
}

fn storage_origin() -> String {
    let url = CURRENT_URL.with(|u| u.borrow().clone());
    Storage::origin_of(&url)
}

fn native_storage_get_item(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let session = storage_session(this, ctx)?;
    let key = arg_string(args, 0, ctx)?;
    let origin = storage_origin();
    let value = STORAGE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|storage| storage.borrow().get(&origin, &key, session))
    });
    match value {
        Some(v) => Ok(JsValue::from(JsString::from(v))),
        None => Ok(JsValue::null()),
    }
}

fn native_storage_set_item(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let session = storage_session(this, ctx)?;
    let key = arg_string(args, 0, ctx)?;
    let value = arg_string(args, 1, ctx)?;
    let origin = storage_origin();
    STORAGE.with(|s| {
        if let Some(storage) = s.borrow().as_ref() {
            storage.borrow_mut().set(&origin, &key, &value, session);
        }
    });
    Ok(JsValue::undefined())
}

fn native_storage_remove_item(
    this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let session = storage_session(this, ctx)?;
    let key = arg_string(args, 0, ctx)?;
    let origin = storage_origin();
    STORAGE.with(|s| {
        if let Some(storage) = s.borrow().as_ref() {
            storage.borrow_mut().remove(&origin, &key, session);
        }
    });
    Ok(JsValue::undefined())
}

fn native_storage_clear(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let session = storage_session(this, ctx)?;
    let origin = storage_origin();
    STORAGE.with(|s| {
        if let Some(storage) = s.borrow().as_ref() {
            storage.borrow_mut().clear(&origin, session);
        }
    });
    Ok(JsValue::undefined())
}

fn native_storage_key(this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let session = storage_session(this, ctx)?;
    let index = args.get(0).and_then(|v| v.as_number()).unwrap_or(0.0) as usize;
    let origin = storage_origin();
    let value = STORAGE.with(|s| {
        s.borrow()
            .as_ref()
            .and_then(|storage| storage.borrow().key(&origin, index, session))
    });
    match value {
        Some(v) => Ok(JsValue::from(JsString::from(v))),
        None => Ok(JsValue::null()),
    }
}

fn native_storage_length(this: &JsValue, _args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let session = storage_session(this, ctx)?;
    let origin = storage_origin();
    let len = STORAGE.with(|s| {
        s.borrow()
            .as_ref()
            .map(|storage| storage.borrow().len(&origin, session))
            .unwrap_or(0)
    });
    Ok(JsValue::from(len as f64))
}

// --- window: console / location / navigator ----------------------------------

fn console_log(level: &str, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let mut parts = Vec::new();
    for arg in args {
        parts.push(arg.to_string(ctx)?.to_std_string_lossy());
    }
    eprintln!("[uniq console {level}] {}", parts.join(" "));
    Ok(JsValue::undefined())
}

fn native_console_log(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    console_log("log", args, ctx)
}
fn native_console_warn(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    console_log("warn", args, ctx)
}
fn native_console_error(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    console_log("error", args, ctx)
}
fn native_console_info(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    console_log("info", args, ctx)
}
fn native_console_debug(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    console_log("debug", args, ctx)
}

fn current_url_parsed() -> Option<url::Url> {
    let url = CURRENT_URL.with(|u| u.borrow().clone());
    url::Url::parse(&url).ok()
}

fn native_location_get_href(
    _this: &JsValue,
    _args: &[JsValue],
    _ctx: &mut Context,
) -> JsResult<JsValue> {
    let url = CURRENT_URL.with(|u| u.borrow().clone());
    Ok(JsValue::from(JsString::from(url)))
}

fn native_location_set_href(
    _this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let href = arg_string(args, 0, ctx)?;
    let resolved = match url::Url::parse(&href) {
        Ok(u) => u.to_string(),
        Err(_) => match current_url_parsed().and_then(|b| b.join(&href).ok()) {
            Some(u) => u.to_string(),
            None => href,
        },
    };
    PENDING_NAV.with(|p| *p.borrow_mut() = Some(resolved));
    Ok(JsValue::undefined())
}

macro_rules! location_part {
    ($fn_name:ident, $part:expr) => {
        fn $fn_name(_this: &JsValue, _args: &[JsValue], _ctx: &mut Context) -> JsResult<JsValue> {
            let value = current_url_parsed()
                .map(|u| $part(&u))
                .unwrap_or_default();
            Ok(JsValue::from(JsString::from(value)))
        }
    };
}

location_part!(native_location_get_protocol, |u: &url::Url| format!(
    "{}:",
    u.scheme()
));
location_part!(native_location_get_host, |u: &url::Url| u
    .host_str()
    .map(|h| match u.port() {
        Some(p) => format!("{h}:{p}"),
        None => h.to_string(),
    })
    .unwrap_or_default());
location_part!(native_location_get_hostname, |u: &url::Url| u
    .host_str()
    .unwrap_or("")
    .to_string());
location_part!(native_location_get_pathname, |u: &url::Url| u.path().to_string());
location_part!(native_location_get_search, |u: &url::Url| u
    .query()
    .map(|q| format!("?{q}"))
    .unwrap_or_default());
location_part!(native_location_get_hash, |u: &url::Url| u
    .fragment()
    .map(|f| format!("#{f}"))
    .unwrap_or_default());
location_part!(native_location_get_origin, |u: &url::Url| u
    .origin()
    .ascii_serialization());

fn native_location_reload(
    _this: &JsValue,
    _args: &[JsValue],
    _ctx: &mut Context,
) -> JsResult<JsValue> {
    let url = CURRENT_URL.with(|u| u.borrow().clone());
    PENDING_NAV.with(|p| *p.borrow_mut() = Some(url));
    Ok(JsValue::undefined())
}

fn native_alert(_this: &JsValue, args: &[JsValue], ctx: &mut Context) -> JsResult<JsValue> {
    let msg = args
        .get(0)
        .map(|v| v.to_string(ctx).map(|s| s.to_std_string_lossy()).unwrap_or_default())
        .unwrap_or_default();
    eprintln!("[uniq alert] {msg}");
    Ok(JsValue::undefined())
}

// --- JsRuntime ---------------------------------------------------------------

/// A Boa `Context` bound to one document, with `window` + `document`.
pub struct JsRuntime {
    context: Context,
}

impl JsRuntime {
    /// Create a runtime bound to `document_root` and install `window`
    /// + `document`. `fetcher` / `storage` / `media` are shared with the
    /// engine (so cookies, storage and media state persist across loads).
    pub fn new(
        document_root: Handle,
        fetcher: Rc<RefCell<Fetcher>>,
        storage: Rc<RefCell<Storage>>,
        media: Rc<MediaRegistry>,
        base_url: &str,
        viewport: (f32, f32),
    ) -> JsResult<Self> {
        DOCUMENT_ROOT.with(|d| *d.borrow_mut() = Some(document_root.clone()));
        FETCHER.with(|f| *f.borrow_mut() = Some(fetcher));
        STORAGE.with(|s| *s.borrow_mut() = Some(storage));
        MEDIA.with(|m| *m.borrow_mut() = Some(media));
        CURRENT_URL.with(|u| *u.borrow_mut() = base_url.to_string());
        VIEWPORT.with(|v| *v.borrow_mut() = viewport);
        READY_STATE.with(|s| *s.borrow_mut() = "loading".to_string());
        PENDING_NAV.with(|p| *p.borrow_mut() = None);

        let mut context = Context::builder().build()?;

        // --- document object ---
        let doc = JsObject::with_object_proto(context.intrinsics());
        let doc_id = obj_id_for_handle(&document_root);
        doc.set(js_string!("__uniq_id"), JsValue::from(doc_id as f64), false, &mut context)?;
        let doc_methods: [(&str, NativeFunctionPointer); 8] = [
            ("getElementById", native_get_element_by_id),
            ("querySelector", native_query_selector),
            ("querySelectorAll", native_query_selector_all),
            ("createElement", native_create_element),
            ("createElementNS", native_create_element),
            ("getElementsByTagName", native_doc_get_elements_by_tag_name),
            ("getElementsByClassName", native_doc_get_elements_by_class_name),
            ("addEventListener", native_doc_add_event_listener),
        ];
        for (name, f) in doc_methods {
            let func = NativeFunction::from_fn_ptr(f).to_js_function(context.realm());
            doc.set(JsString::from(name), JsValue::from(func), false, &mut context)?;
        }
        define_accessor(
            &mut context,
            &doc,
            "title",
            native_get_title,
            native_set_title,
        )?;
        define_accessor(
            &mut context,
            &doc,
            "cookie",
            native_get_cookie,
            native_set_cookie,
        )?;
        define_getter(&mut context, &doc, "body", native_get_body)?;
        define_getter(&mut context, &doc, "documentElement", native_get_document_element)?;
        define_getter(&mut context, &doc, "head", native_get_head)?;
        define_getter(&mut context, &doc, "readyState", native_get_ready_state)?;

        // --- location object ---
        let location = JsObject::with_object_proto(context.intrinsics());
        define_accessor(
            &mut context,
            &location,
            "href",
            native_location_get_href,
            native_location_set_href,
        )?;
        define_getter(&mut context, &location, "protocol", native_location_get_protocol)?;
        define_getter(&mut context, &location, "host", native_location_get_host)?;
        define_getter(&mut context, &location, "hostname", native_location_get_hostname)?;
        define_getter(&mut context, &location, "pathname", native_location_get_pathname)?;
        define_getter(&mut context, &location, "search", native_location_get_search)?;
        define_getter(&mut context, &location, "hash", native_location_get_hash)?;
        define_getter(&mut context, &location, "origin", native_location_get_origin)?;
        define_method(&mut context, &location, "reload", native_location_reload)?;
        define_method(&mut context, &location, "replace", native_location_set_href)?;
        define_method(&mut context, &location, "assign", native_location_set_href)?;
        doc.set(
            js_string!("location"),
            JsValue::from(location.clone()),
            false,
            &mut context,
        )?;

        // --- console object ---
        let console = JsObject::with_object_proto(context.intrinsics());
        define_method(&mut context, &console, "log", native_console_log)?;
        define_method(&mut context, &console, "warn", native_console_warn)?;
        define_method(&mut context, &console, "error", native_console_error)?;
        define_method(&mut context, &console, "info", native_console_info)?;
        define_method(&mut context, &console, "debug", native_console_debug)?;

        // --- navigator object ---
        let navigator = JsObject::with_object_proto(context.intrinsics());
        navigator.set(
            js_string!("userAgent"),
            JsValue::from(JsString::from(USER_AGENT)),
            false,
            &mut context,
        )?;
        navigator.set(
            js_string!("platform"),
            JsValue::from(JsString::from("Linux")),
            false,
            &mut context,
        )?;
        navigator.set(
            js_string!("language"),
            JsValue::from(JsString::from("en-US")),
            false,
            &mut context,
        )?;
        navigator.set(
            js_string!("languages"),
            JsValue::from(JsArray::from_iter(
                [
                    JsValue::from(JsString::from("en-US")),
                    JsValue::from(JsString::from("en")),
                ],
                &mut context,
            )),
            false,
            &mut context,
        )?;
        navigator.set(js_string!("onLine"), JsValue::from(true), false, &mut context)?;
        navigator.set(
            js_string!("appName"),
            JsValue::from(JsString::from("Uniq")),
            false,
            &mut context,
        )?;
        navigator.set(
            js_string!("appVersion"),
            JsValue::from(JsString::from("0.2.0")),
            false,
            &mut context,
        )?;

        // --- storage objects ---
        let local_storage = make_storage_object(&mut context, false)?;
        let session_storage = make_storage_object(&mut context, true)?;

        // --- window object ---
        let window = JsObject::with_object_proto(context.intrinsics());
        window.set(
            js_string!("document"),
            JsValue::from(doc.clone()),
            false,
            &mut context,
        )?;
        window.set(
            js_string!("location"),
            JsValue::from(location.clone()),
            false,
            &mut context,
        )?;
        window.set(
            js_string!("navigator"),
            JsValue::from(navigator.clone()),
            false,
            &mut context,
        )?;
        window.set(
            js_string!("console"),
            JsValue::from(console.clone()),
            false,
            &mut context,
        )?;
        window.set(
            js_string!("localStorage"),
            JsValue::from(local_storage),
            false,
            &mut context,
        )?;
        window.set(
            js_string!("sessionStorage"),
            JsValue::from(session_storage),
            false,
            &mut context,
        )?;
        window.set(
            js_string!("window"),
            JsValue::from(window.clone()),
            false,
            &mut context,
        )?;
        window.set(
            js_string!("self"),
            JsValue::from(window.clone()),
            false,
            &mut context,
        )?;
        window.set(
            js_string!("top"),
            JsValue::from(window.clone()),
            false,
            &mut context,
        )?;
        define_method(&mut context, &window, "setTimeout", native_set_timeout)?;
        define_method(&mut context, &window, "setInterval", native_set_interval)?;
        define_method(&mut context, &window, "clearTimeout", native_clear_timeout)?;
        define_method(&mut context, &window, "clearInterval", native_clear_timeout)?;
        define_method(
            &mut context,
            &window,
            "requestAnimationFrame",
            native_request_animation_frame,
        )?;
        define_method(&mut context, &window, "fetch", native_fetch)?;
        define_method(&mut context, &window, "alert", native_alert)?;
        define_method(
            &mut context,
            &window,
            "addEventListener",
            native_window_add_event_listener,
        )?;
        define_method(
            &mut context,
            &window,
            "removeEventListener",
            native_window_remove_event_listener,
        )?;
        define_getter(&mut context, &window, "innerWidth", native_get_inner_width)?;
        define_getter(&mut context, &window, "innerHeight", native_get_inner_height)?;

        // --- globals ---
        let register = |context: &mut Context, name: &str, value: JsValue| {
            context.register_global_property(
                JsString::from(name),
                value,
                Attribute::all(),
            )
        };
        register(&mut context, "window", JsValue::from(window.clone()))?;
        register(&mut context, "self", JsValue::from(window.clone()))?;
        register(&mut context, "document", JsValue::from(doc))?;
        register(&mut context, "location", JsValue::from(location))?;
        register(&mut context, "console", JsValue::from(console))?;
        register(&mut context, "navigator", JsValue::from(navigator))?;
        {
            let f = NativeFunction::from_fn_ptr(native_fetch).to_js_function(context.realm());
            register(&mut context, "fetch", JsValue::from(f))?;
        }
        {
            let f = NativeFunction::from_fn_ptr(native_set_timeout).to_js_function(context.realm());
            register(&mut context, "setTimeout", JsValue::from(f))?;
        }
        {
            let f = NativeFunction::from_fn_ptr(native_set_interval).to_js_function(context.realm());
            register(&mut context, "setInterval", JsValue::from(f))?;
        }
        {
            let f = NativeFunction::from_fn_ptr(native_clear_timeout).to_js_function(context.realm());
            register(&mut context, "clearTimeout", JsValue::from(f.clone()))?;
            register(&mut context, "clearInterval", JsValue::from(f))?;
        }
        {
            let f =
                NativeFunction::from_fn_ptr(native_request_animation_frame).to_js_function(context.realm());
            register(&mut context, "requestAnimationFrame", JsValue::from(f))?;
        }
        {
            // XMLHttpRequest constructor.
            let f = NativeFunction::from_fn_ptr(native_xhr_constructor).to_js_function(context.realm());
            register(&mut context, "XMLHttpRequest", JsValue::from(f))?;
        }
        {
            let f = NativeFunction::from_fn_ptr(native_alert).to_js_function(context.realm());
            register(&mut context, "alert", JsValue::from(f))?;
        }
        {
            let ls = make_storage_object(&mut context, false)?;
            register(&mut context, "localStorage", JsValue::from(ls))?;
            let ss = make_storage_object(&mut context, true)?;
            register(&mut context, "sessionStorage", JsValue::from(ss))?;
        }

        Ok(JsRuntime { context })
    }

    /// Evaluate a script. Returns the value of the last expression, or an
    /// error if the script throws / fails to parse. After running, style
    /// / dataset objects are synced back to the DOM and pending promise
    /// jobs are flushed.
    pub fn eval(&mut self, code: &str) -> JsResult<JsValue> {
        let result = self.context.eval(Source::from_bytes(code.as_bytes()));
        self.sync_styles();
        let _ = self.context.run_jobs();
        result
    }

    /// Evaluate a script and return its result as a string.
    pub fn eval_to_string(&mut self, code: &str) -> JsResult<String> {
        let value = self.eval(code)?;
        Ok(value.to_string(&mut self.context)?.to_std_string_lossy())
    }

    /// Run pending promise jobs.
    pub fn run_jobs(&mut self) -> JsResult<()> {
        self.context.run_jobs()
    }

    /// Run due timers (and XHR completions) for up to `max_wait`,
    /// sleeping between checks so `setTimeout(fn, 100)` actually fires
    /// 100ms later. Returns after the wait, even if timers remain.
    pub fn pump_timers(&mut self, max_wait: Duration) -> JsResult<()> {
        let deadline = Instant::now() + max_wait;
        let mut iterations = 0;
        loop {
            iterations += 1;
            if iterations > 10_000 {
                break;
            }
            // Collect due timers.
            let due: Vec<Timer> = TIMERS.with(|t| {
                let mut timers = t.borrow_mut();
                let now = Instant::now();
                let mut due = Vec::new();
                let mut i = 0;
                while i < timers.len() {
                    if timers[i].due <= now {
                        due.push(timers.remove(i));
                    } else {
                        i += 1;
                    }
                }
                due
            });
            for timer in due {
                match timer.kind {
                    TimerKind::Function { func, args } => {
                        let _ = call_function(
                            &func,
                            &JsValue::undefined(),
                            &args,
                            &mut self.context,
                        );
                        if let Some(interval) = timer.interval {
                            TIMERS.with(|t| {
                                t.borrow_mut().push(Timer {
                                    id: timer.id,
                                    due: Instant::now() + interval,
                                    interval: Some(interval),
                                    kind: TimerKind::Function { func, args },
                                })
                            });
                        }
                    }
                    TimerKind::XhrComplete { xhr_id } => {
                        let _ = complete_xhr(&mut self.context, xhr_id);
                    }
                }
                let _ = self.context.run_jobs();
            }
            self.sync_styles();
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            // Sleep until the next timer is due (or the deadline).
            let next_due = TIMERS.with(|t| {
                t.borrow()
                    .iter()
                    .map(|timer| timer.due)
                    .min()
            });
            let sleep_for = match next_due {
                Some(due) if due > now => (due - now).min(deadline - now),
                Some(_) => Duration::from_millis(0),
                None => deadline - now,
            };
            if sleep_for.is_zero() {
                continue;
            }
            std::thread::sleep(sleep_for.min(Duration::from_millis(50)));
        }
        Ok(())
    }

    /// Dispatch an event at a DOM node (bubbling to the document root
    /// and then to window listeners).
    pub fn dispatch_event(&mut self, node: Handle, event_type: &str) -> JsResult<()> {
        let event = make_event(&mut self.context, event_type, &node)?;
        dispatch_event_at(&mut self.context, node, event_type, event)
    }

    /// Dispatch a window-level event (`load`, `DOMContentLoaded`, …).
    pub fn dispatch_window_event(&mut self, event_type: &str) -> JsResult<()> {
        let Some(root) = document_root() else {
            return Ok(());
        };
        let event = make_event(&mut self.context, event_type, &root)?;
        // Document listeners first (the document node is in the bubble
        // path), then window listeners.
        let _ = dispatch_event_at(&mut self.context, root, event_type, event);
        Ok(())
    }

    /// Mark the document loaded (`document.readyState = "complete"`).
    pub fn set_ready_state(&mut self, state: &str) {
        READY_STATE.with(|s| *s.borrow_mut() = state.to_string());
    }

    /// Navigation requested by JS (`location.href = ...`), if any.
    pub fn pending_navigation(&self) -> Option<String> {
        PENDING_NAV.with(|p| p.borrow().clone())
    }

    /// Sync `element.style` / `element.dataset` data properties back to
    /// the DOM attributes (scripts mutate the JS objects directly, so
    /// the attributes only update here and in `setProperty`).
    pub fn sync_styles(&mut self) {
        let styles: Vec<(u32, JsValue)> = STYLE_OBJECTS.with(|m| {
            m.borrow()
                .iter()
                .map(|(id, v)| (*id, v.clone()))
                .collect()
        });
        for (id, style_value) in styles {
            let Some(handle) = lookup(id) else {
                continue;
            };
            let Some(obj) = style_value.as_object() else {
                continue;
            };
            let mut decls: Vec<(String, String)> = Vec::new();
            for prop in STYLE_PROPS {
                if let Ok(v) = obj.get(JsString::from(*prop), &mut self.context) {
                    if v.is_undefined() || v.is_null() {
                        continue;
                    }
                    if let Ok(s) = v.to_string(&mut self.context) {
                        let s = s.to_std_string_lossy();
                        if !s.is_empty() {
                            decls.push((camel_to_kebab(prop), s));
                        }
                    }
                }
            }
            if decls.is_empty() {
                continue;
            }
            let css = decls
                .iter()
                .map(|(n, v)| format!("{n}: {v};"))
                .collect::<Vec<_>>()
                .join(" ");
            dom::set_attr(&handle, "style", &css);
        }
        let datasets: Vec<(u32, JsValue)> = DATASET_OBJECTS.with(|m| {
            m.borrow()
                .iter()
                .map(|(id, v)| (*id, v.clone()))
                .collect()
        });
        for (id, dataset_value) in datasets {
            let Some(handle) = lookup(id) else {
                continue;
            };
            let Some(obj) = dataset_value.as_object() else {
                continue;
            };
            if let Ok(keys) = obj.own_property_keys(&mut self.context) {
                for key in keys {
                    let Some(name) = property_key_string(&key) else {
                        continue;
                    };
                    if name == "__uniq_id" {
                        continue;
                    }
                    if let Ok(v) = obj.get(JsString::from(name.clone()), &mut self.context) {
                        if v.is_undefined() {
                            continue;
                        }
                        if let Ok(s) = v.to_string(&mut self.context) {
                            let attr = format!("data-{}", camel_to_kebab(&name));
                            dom::set_attr(&handle, &attr, &s.to_std_string_lossy());
                        }
                    }
                }
            }
        }
    }
}

fn native_xhr_constructor(
    _this: &JsValue,
    _args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    make_xhr_object(ctx)
}

fn native_window_add_event_listener(
    _this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let event_type = arg_string(args, 0, ctx)?;
    let handler = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    if handler.is_callable() {
        WINDOW_LISTENERS.with(|l| {
            l.borrow_mut()
                .entry(event_type)
                .or_default()
                .push(handler)
        });
    }
    Ok(JsValue::undefined())
}

fn native_window_remove_event_listener(
    _this: &JsValue,
    args: &[JsValue],
    ctx: &mut Context,
) -> JsResult<JsValue> {
    let event_type = arg_string(args, 0, ctx)?;
    let handler = args.get(1).cloned().unwrap_or_else(JsValue::undefined);
    WINDOW_LISTENERS.with(|l| {
        if let Some(list) = l.borrow_mut().get_mut(&event_type) {
            list.retain(|h| h != &handler);
        }
    });
    Ok(JsValue::undefined())
}

fn native_get_inner_width(_this: &JsValue, _args: &[JsValue], _ctx: &mut Context) -> JsResult<JsValue> {
    let (w, _) = VIEWPORT.with(|v| *v.borrow());
    Ok(JsValue::from(w as f64))
}

fn native_get_inner_height(
    _this: &JsValue,
    _args: &[JsValue],
    _ctx: &mut Context,
) -> JsResult<JsValue> {
    let (_, h) = VIEWPORT.with(|v| *v.borrow());
    Ok(JsValue::from(h as f64))
}
