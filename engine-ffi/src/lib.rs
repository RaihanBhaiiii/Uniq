//! Thin C ABI + JNI embedding API for the Uniq engine.
//!
//! No browser code lives here — only the engine. The engine is an opaque
//! handle (`uniq_engine_new` / `uniq_engine_free`); every other call takes
//! that handle.
//!
//! Ownership rules for the C ABI:
//! * Strings returned by `uniq_engine_click` / `uniq_engine_dispatch_click`
//!   / `uniq_engine_pending_navigation` / `uniq_engine_eval_js` /
//!   `uniq_engine_title` are heap-allocated with `malloc`; free them with
//!   `uniq_engine_free_string`.
//! * `uniq_engine_render_png` allocates its buffer with `malloc`; free it
//!   with `uniq_engine_free_buffer`.
//! * `uniq_engine_render` writes into a caller-supplied buffer.
//! * `uniq_engine_version` returns a static string — do not free it.
//! * Null inputs are handled gracefully (error value, never a crash).
//!
//! JNI methods are the `native*` methods of `com.uniq.engine.Engine`
//! (see README.md for the Kotlin side).

use std::ffi::{CStr, CString};
use std::os::raw::{c_char, c_float, c_int, c_void};
use std::ptr;
use std::slice;

use uniq_engine::Engine;

/// Opaque engine handle.
pub struct UniqEngine {
    engine: Engine,
}

fn engine_ptr(ptr: *mut UniqEngine) -> Option<&'static mut Engine> {
    if ptr.is_null() {
        None
    } else {
        // SAFETY: `ptr` came from `uniq_engine_new` and is alive until
        // `uniq_engine_free` (callers must not use it after freeing).
        Some(unsafe { &mut (*ptr).engine })
    }
}

fn cstr_to_string(ptr: *const c_char) -> String {
    if ptr.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(ptr) }
        .to_string_lossy()
        .into_owned()
}

fn string_to_c(s: &str) -> *mut c_char {
    CString::new(s).unwrap_or_default().into_raw()
}

/// Engine version string, e.g. `"0.2.0"`. Static storage — do not free.
#[no_mangle]
pub extern "C" fn uniq_engine_version() -> *const c_char {
    static VERSION: &[u8] = b"0.2.0\0";
    VERSION.as_ptr() as *const c_char
}

/// Create a new engine. Free it with `uniq_engine_free`.
#[no_mangle]
pub extern "C" fn uniq_engine_new() -> *mut UniqEngine {
    Box::into_raw(Box::new(UniqEngine {
        engine: Engine::new(),
    }))
}

/// Free an engine created by `uniq_engine_new`. Null is a no-op.
#[no_mangle]
pub extern "C" fn uniq_engine_free(ptr: *mut UniqEngine) {
    if !ptr.is_null() {
        unsafe {
            drop(Box::from_raw(ptr));
        }
    }
}

/// Load `len` bytes of HTML at `html`, with `base_url` as the base URL
/// (may be null). Returns 0 on success, -1 if the handle is null.
#[no_mangle]
pub extern "C" fn uniq_engine_load_html(
    ptr: *mut UniqEngine,
    html: *const u8,
    len: usize,
    base_url: *const c_char,
) -> c_int {
    let Some(engine) = engine_ptr(ptr) else {
        return -1;
    };
    if html.is_null() {
        return -1;
    }
    let bytes = unsafe { slice::from_raw_parts(html, len) };
    engine.load_html(bytes, &cstr_to_string(base_url));
    0
}

/// Fetch a page over HTTP(S) and load it (stylesheets, images, scripts
/// included). Returns 0 on success, -1 on error (bad handle, null URL,
/// or the page itself could not be fetched).
#[no_mangle]
pub extern "C" fn uniq_engine_load_url(ptr: *mut UniqEngine, url: *const c_char) -> c_int {
    let Some(engine) = engine_ptr(ptr) else {
        return -1;
    };
    if url.is_null() {
        return -1;
    }
    match engine.load_url(&cstr_to_string(url)) {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

/// Run due JS timers (and XHR completions) for up to `ms` milliseconds,
/// then re-lay out. Returns -1 if the handle is null.
#[no_mangle]
pub extern "C" fn uniq_engine_pump(ptr: *mut UniqEngine, ms: u64) -> c_int {
    let Some(engine) = engine_ptr(ptr) else {
        return -1;
    };
    engine.pump_timers(ms);
    0
}

/// Dispatch a `click` at a point in *viewport* coordinates: runs JS
/// `click` handlers on the element (and ancestors), then re-lays out.
/// Returns a heap-allocated URL string (free with
/// `uniq_engine_free_string`) when the clicked element is inside an
/// `<a href>`, or null.
#[no_mangle]
pub extern "C" fn uniq_engine_dispatch_click(
    ptr: *mut UniqEngine,
    x: c_float,
    y: c_float,
) -> *mut c_char {
    let Some(engine) = engine_ptr(ptr) else {
        return ptr::null_mut();
    };
    match engine.dispatch_click(x, y) {
        Some(url) => string_to_c(&url),
        None => ptr::null_mut(),
    }
}

/// Navigation requested by JS (`location.href = ...`), if any.
/// Heap-allocated; free with `uniq_engine_free_string`. Returns null
/// when no navigation is pending (or the handle is null).
#[no_mangle]
pub extern "C" fn uniq_engine_pending_navigation(ptr: *mut UniqEngine) -> *mut c_char {
    let Some(engine) = engine_ptr(ptr) else {
        return ptr::null_mut();
    };
    match engine.pending_navigation() {
        Some(url) => string_to_c(&url),
        None => ptr::null_mut(),
    }
}

/// Load a font (TTF/OTF bytes) for text measurement and rendering.
/// Returns 0 on success, -1 on error (bad handle, null data, bad font).
#[no_mangle]
pub extern "C" fn uniq_engine_set_font(
    ptr: *mut UniqEngine,
    data: *const u8,
    len: usize,
) -> c_int {
    let Some(engine) = engine_ptr(ptr) else {
        return -1;
    };
    if data.is_null() {
        return -1;
    }
    let bytes = unsafe { slice::from_raw_parts(data, len) };
    match engine.set_font(bytes) {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

/// Set the viewport size in CSS pixels. Returns -1 if the handle is null.
#[no_mangle]
pub extern "C" fn uniq_engine_set_viewport(
    ptr: *mut UniqEngine,
    width: c_float,
    height: c_float,
) -> c_int {
    let Some(engine) = engine_ptr(ptr) else {
        return -1;
    };
    engine.set_viewport(width, height);
    0
}

/// Total content height in CSS pixels, or -1 if the handle is null.
#[no_mangle]
pub extern "C" fn uniq_engine_content_height(ptr: *mut UniqEngine) -> c_float {
    match engine_ptr(ptr) {
        Some(engine) => engine.content_height(),
        None => -1.0,
    }
}

/// Render the current viewport into a caller-supplied buffer as
/// premultiplied RGBA (`width × height × 4` bytes). Returns the number of
/// bytes written, or -1 on error (bad handle, null buffer, buffer too
/// small). The viewport size is the one set with `uniq_engine_set_viewport`.
#[no_mangle]
pub extern "C" fn uniq_engine_render(
    ptr: *mut UniqEngine,
    out: *mut u8,
    out_len: usize,
) -> c_int {
    let Some(engine) = engine_ptr(ptr) else {
        return -1;
    };
    if out.is_null() {
        return -1;
    }
    let rgba = engine.render_rgba();
    if rgba.len() > out_len {
        return -1;
    }
    unsafe {
        ptr::copy_nonoverlapping(rgba.as_ptr(), out, rgba.len());
    }
    rgba.len() as c_int
}

/// Render the current viewport to a PNG. Allocates the buffer with
/// `malloc` and returns it via `out`/`out_len`; free it with
/// `uniq_engine_free_buffer`. Returns 0 on success, -1 on error.
#[no_mangle]
pub extern "C" fn uniq_engine_render_png(
    ptr: *mut UniqEngine,
    out: *mut *mut u8,
    out_len: *mut usize,
) -> c_int {
    let Some(engine) = engine_ptr(ptr) else {
        return -1;
    };
    if out.is_null() || out_len.is_null() {
        return -1;
    }
    let Some(png) = engine.render_png() else {
        return -1;
    };
    let buf = unsafe { libc::malloc(png.len()) as *mut u8 };
    if buf.is_null() {
        return -1;
    }
    unsafe {
        ptr::copy_nonoverlapping(png.as_ptr(), buf, png.len());
        *out = buf;
        *out_len = png.len();
    }
    0
}

/// Scroll the viewport to `y` (document space), clamped. Returns -1 if
/// the handle is null.
#[no_mangle]
pub extern "C" fn uniq_engine_scroll_to(ptr: *mut UniqEngine, y: c_float) -> c_int {
    let Some(engine) = engine_ptr(ptr) else {
        return -1;
    };
    engine.scroll_to(y);
    0
}

/// Hit-test a point in *viewport* coordinates. Returns a heap-allocated
/// URL string (free with `uniq_engine_free_string`) or null if no link
/// is at that point.
#[no_mangle]
pub extern "C" fn uniq_engine_click(
    ptr: *mut UniqEngine,
    x: c_float,
    y: c_float,
) -> *mut c_char {
    let Some(engine) = engine_ptr(ptr) else {
        return ptr::null_mut();
    };
    match engine.click(x, y) {
        Some(url) => string_to_c(&url),
        None => ptr::null_mut(),
    }
}

/// Evaluate JavaScript in the document's context. Returns a
/// heap-allocated result string (free with `uniq_engine_free_string`),
/// or null on error (no document, JS off, script threw).
#[no_mangle]
pub extern "C" fn uniq_engine_eval_js(
    ptr: *mut UniqEngine,
    code: *const c_char,
) -> *mut c_char {
    let Some(engine) = engine_ptr(ptr) else {
        return ptr::null_mut();
    };
    match engine.evaluate_js(&cstr_to_string(code)) {
        Ok(result) => string_to_c(&result),
        Err(_) => ptr::null_mut(),
    }
}

/// The document title. Heap-allocated; free with
/// `uniq_engine_free_string`. Returns null if the handle is null.
#[no_mangle]
pub extern "C" fn uniq_engine_title(ptr: *mut UniqEngine) -> *mut c_char {
    let Some(engine) = engine_ptr(ptr) else {
        return ptr::null_mut();
    };
    string_to_c(&engine.title())
}

/// Free a string returned by `uniq_engine_click`, `uniq_engine_eval_js`
/// or `uniq_engine_title`. Null is a no-op.
#[no_mangle]
pub extern "C" fn uniq_engine_free_string(s: *mut c_char) {
    if !s.is_null() {
        unsafe {
            drop(CString::from_raw(s));
        }
    }
}

/// Free a buffer returned by `uniq_engine_render_png`. Null is a no-op.
#[no_mangle]
pub extern "C" fn uniq_engine_free_buffer(buf: *mut u8) {
    if !buf.is_null() {
        unsafe {
            libc::free(buf as *mut c_void);
        }
    }
}

/// Parse `len` bytes of HTML at `ptr` and return the element count.
/// Returns -1 if `ptr` is null. (Convenience helper; does not need a
/// handle.)
#[no_mangle]
pub extern "C" fn uniq_parse_element_count(ptr: *const c_char, len: usize) -> c_int {
    if ptr.is_null() {
        return -1;
    }
    let bytes = unsafe { slice::from_raw_parts(ptr as *const u8, len) };
    let doc = uniq_engine::Document::parse(bytes);
    doc.element_count() as c_int
}

/// Parse a NUL-terminated HTML string and return the element count.
/// Returns -1 if `ptr` is null or not valid UTF-8.
#[no_mangle]
pub extern "C" fn uniq_parse_html_str(ptr: *const c_char) -> c_int {
    if ptr.is_null() {
        return -1;
    }
    let text = unsafe { CStr::from_ptr(ptr) };
    match text.to_str() {
        Ok(s) => uniq_engine::Document::parse(s.as_bytes()).element_count() as c_int,
        Err(_) => -1,
    }
}

// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// JNI: the `native*` methods of `com.uniq.engine.Engine`.
// On failure these return a null/zero value rather than throwing.
//
// jni 0.22 note: native methods receive `JNIEnv` (= `EnvUnowned`); the
// string/byte-array helpers live on `Env`, so each method runs its body
// inside `env.with_env(|env| ...)`. Errors are swallowed into a default
// return value (`ThrowRuntimeExAndDefault` only throws if a *Java*
// exception is pending — our code returns defaults instead).
// ---------------------------------------------------------------------------

use jni::errors::ThrowRuntimeExAndDefault;
use jni::objects::{JByteArray, JClass, JString};
use jni::refs::Reference;
use jni::sys::{jfloat, jint, jlong};
use jni::EnvUnowned;

const JNI_CLASS: &str = "com/uniq/engine/Engine";

fn jni_engine(handle: jlong) -> Option<&'static mut Engine> {
    if handle == 0 {
        None
    } else {
        Some(unsafe { &mut (*(handle as *mut UniqEngine)).engine })
    }
}

/// `nativeCreate() -> long`
#[no_mangle]
pub extern "system" fn Java_com_uniq_engine_Engine_nativeCreate(
    _env: EnvUnowned,
    _class: JClass,
) -> jlong {
    uniq_engine_new() as jlong
}

/// `nativeDestroy(long handle)`
#[no_mangle]
pub extern "system" fn Java_com_uniq_engine_Engine_nativeDestroy(
    _env: EnvUnowned,
    _class: JClass,
    handle: jlong,
) {
    uniq_engine_free(handle as *mut UniqEngine);
}

/// `nativeLoadHtml(long handle, String html, String baseUrl)`
#[no_mangle]
pub extern "system" fn Java_com_uniq_engine_Engine_nativeLoadHtml<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    html: JString<'local>,
    base_url: JString<'local>,
) {
    env.with_env(|env| -> jni::errors::Result<()> {
        let Some(engine) = jni_engine(handle) else {
            return Ok(());
        };
        let html = html.try_to_string(env).unwrap_or_default();
        let base = base_url.try_to_string(env).unwrap_or_default();
        engine.load_html(html.as_bytes(), &base);
        Ok(())
    })
    .resolve::<ThrowRuntimeExAndDefault>();
}

/// `nativeLoadUrl(long handle, String url) -> int` (0 ok, -1 error)
#[no_mangle]
pub extern "system" fn Java_com_uniq_engine_Engine_nativeLoadUrl<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    url: JString<'local>,
) -> jint {
    env.with_env(|env| -> jni::errors::Result<jint> {
        let Some(engine) = jni_engine(handle) else {
            return Ok(-1);
        };
        let url = url.try_to_string(env).unwrap_or_default();
        Ok(match engine.load_url(&url) {
            Ok(()) => 0,
            Err(_) => -1,
        })
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

/// `nativePump(long handle, long ms)` — run due JS timers for up to `ms`
/// milliseconds, then re-lay out.
#[no_mangle]
pub extern "system" fn Java_com_uniq_engine_Engine_nativePump<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    ms: jlong,
) {
    env.with_env(|_env| -> jni::errors::Result<()> {
        if let Some(engine) = jni_engine(handle) {
            engine.pump_timers(ms.max(0) as u64);
        }
        Ok(())
    })
    .resolve::<ThrowRuntimeExAndDefault>();
}

/// `nativeDispatchClick(long handle, float x, float y) -> String`
/// (null if no link at that point)
#[no_mangle]
pub extern "system" fn Java_com_uniq_engine_Engine_nativeDispatchClick<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    x: jfloat,
    y: jfloat,
) -> JString<'local> {
    env.with_env(|env| -> jni::errors::Result<JString<'local>> {
        let Some(engine) = jni_engine(handle) else {
            return Ok(JString::default());
        };
        match engine.dispatch_click(x, y) {
            Some(url) => Ok(env.new_string(url)?),
            None => Ok(JString::default()),
        }
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

/// `nativePendingNavigation(long handle) -> String`
/// (null when no navigation is pending)
#[no_mangle]
pub extern "system" fn Java_com_uniq_engine_Engine_nativePendingNavigation<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JString<'local> {
    env.with_env(|env| -> jni::errors::Result<JString<'local>> {
        let Some(engine) = jni_engine(handle) else {
            return Ok(JString::default());
        };
        match engine.pending_navigation() {
            Some(url) => Ok(env.new_string(url)?),
            None => Ok(JString::default()),
        }
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

/// `nativeSetFont(long handle, byte[] fontData) -> int` (0 ok, -1 error)
#[no_mangle]
pub extern "system" fn Java_com_uniq_engine_Engine_nativeSetFont<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    data: JByteArray<'local>,
) -> jint {
    env.with_env(|env| -> jni::errors::Result<jint> {
        let Some(engine) = jni_engine(handle) else {
            return Ok(-1);
        };
        if data.is_null() {
            return Ok(-1);
        }
        let bytes = env.convert_byte_array(data)?;
        Ok(match engine.set_font(&bytes) {
            Ok(()) => 0,
            Err(_) => -1,
        })
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

/// `nativeSetViewport(long handle, float width, float height)`
#[no_mangle]
pub extern "system" fn Java_com_uniq_engine_Engine_nativeSetViewport<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    width: jfloat,
    height: jfloat,
) {
    env.with_env(|_env| -> jni::errors::Result<()> {
        if let Some(engine) = jni_engine(handle) {
            engine.set_viewport(width, height);
        }
        Ok(())
    })
    .resolve::<ThrowRuntimeExAndDefault>();
}

/// `nativeContentHeight(long handle) -> float`
#[no_mangle]
pub extern "system" fn Java_com_uniq_engine_Engine_nativeContentHeight<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> jfloat {
    env.with_env(|_env| -> jni::errors::Result<jfloat> {
        Ok(jni_engine(handle).map(|e| e.content_height()).unwrap_or(-1.0))
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

/// `nativeRender(long handle) -> byte[]` (premultiplied RGBA)
#[no_mangle]
pub extern "system" fn Java_com_uniq_engine_Engine_nativeRender<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JByteArray<'local> {
    env.with_env(|env| -> jni::errors::Result<JByteArray<'local>> {
        let Some(engine) = jni_engine(handle) else {
            return Ok(JByteArray::default());
        };
        let rgba = engine.render_rgba();
        Ok(env.byte_array_from_slice(&rgba)?)
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

/// `nativeRenderPng(long handle) -> byte[]`
#[no_mangle]
pub extern "system" fn Java_com_uniq_engine_Engine_nativeRenderPng<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JByteArray<'local> {
    env.with_env(|env| -> jni::errors::Result<JByteArray<'local>> {
        let Some(engine) = jni_engine(handle) else {
            return Ok(JByteArray::default());
        };
        match engine.render_png() {
            Some(png) => Ok(env.byte_array_from_slice(&png)?),
            None => Ok(JByteArray::default()),
        }
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

/// `nativeScrollTo(long handle, float y)`
#[no_mangle]
pub extern "system" fn Java_com_uniq_engine_Engine_nativeScrollTo<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    y: jfloat,
) {
    env.with_env(|_env| -> jni::errors::Result<()> {
        if let Some(engine) = jni_engine(handle) {
            engine.scroll_to(y);
        }
        Ok(())
    })
    .resolve::<ThrowRuntimeExAndDefault>();
}

/// `nativeClick(long handle, float x, float y) -> String` (null if no link)
#[no_mangle]
pub extern "system" fn Java_com_uniq_engine_Engine_nativeClick<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    x: jfloat,
    y: jfloat,
) -> JString<'local> {
    env.with_env(|env| -> jni::errors::Result<JString<'local>> {
        let Some(engine) = jni_engine(handle) else {
            return Ok(JString::default());
        };
        match engine.click(x, y) {
            Some(url) => Ok(env.new_string(url)?),
            None => Ok(JString::default()),
        }
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

/// `nativeEvalJs(long handle, String code) -> String` (null on error)
#[no_mangle]
pub extern "system" fn Java_com_uniq_engine_Engine_nativeEvalJs<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
    code: JString<'local>,
) -> JString<'local> {
    env.with_env(|env| -> jni::errors::Result<JString<'local>> {
        let Some(engine) = jni_engine(handle) else {
            return Ok(JString::default());
        };
        let code = code.try_to_string(env).unwrap_or_default();
        match engine.evaluate_js(&code) {
            Ok(result) => Ok(env.new_string(result)?),
            Err(_) => Ok(JString::default()),
        }
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

/// `nativeTitle(long handle) -> String`
#[no_mangle]
pub extern "system" fn Java_com_uniq_engine_Engine_nativeTitle<'local>(
    mut env: EnvUnowned<'local>,
    _class: JClass<'local>,
    handle: jlong,
) -> JString<'local> {
    env.with_env(|env| -> jni::errors::Result<JString<'local>> {
        let Some(engine) = jni_engine(handle) else {
            return Ok(JString::default());
        };
        Ok(env.new_string(engine.title())?)
    })
    .resolve::<ThrowRuntimeExAndDefault>()
}

/// Silence the unused-constant warning when only the C ABI is used.
#[allow(dead_code)]
fn _jni_class_name() -> &'static str {
    JNI_CLASS
}
