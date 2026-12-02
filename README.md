# Uniq — a lightweight browser engine for old Android devices

A browser engine for **Android 7+ (API 24)**, written mostly in Rust,
built by reusing existing engine components instead of writing an engine
from scratch. Goal: render modern websites on old devices, stay small,
and keep the engine separate from any browser UI.

> Status: **v0.1.0 — engine core works end to end.** It parses HTML,
> applies CSS, lays out, paints a bitmap, and runs JavaScript against a
> small DOM binding. It is an **engine library only — there is no
> browser UI** (no Activity, no address bar, no tabs). See
> [What renders today](#what-renders-today) and
> [What does NOT work yet](#what-does-not-work-yet).

## Architecture

```
┌─────────────────────────────────────────────────────────────┐
│ embedder (Android app, CLI, …)                              │
│  • fetches pages (HTTP) and linked stylesheets              │
│  • supplies a font, displays the bitmap, handles clicks     │
├─────────────────────────────────────────────────────────────┤
│ engine-ffi/  C ABI + JNI bridge (thin)                      │
│  • uniq_engine_new/free/load_html/set_font/set_viewport/    │
│    content_height/render/click/eval_js (+ JNI native*)      │
├─────────────────────────────────────────────────────────────┤
│ engine/  uniq-engine crate                                  │
│  • dom.rs    — our TreeSink DOM on top of html5ever         │
│  • css.rs    — cascade + computed styles (cssparser,        │
│                selectors)                                   │
│  • layout.rs — block layout, inline wrapping, hit-testing   │
│  • render.rs — software painting (tiny-skia + fontdue)      │
│  • js.rs     — Boa JS with a small DOM binding (feature js) │
│  • lib.rs    — public Engine API                            │
├─────────────────────────────────────────────────────────────┤
│ render/  uniq-render — CLI test harness (URL/file → PNG)    │
└─────────────────────────────────────────────────────────────┘
```

Reused components (Servo's html5ever/cssparser/selectors, tiny-skia,
fontdue, Boa, url) are used as crates, with our own code as the thin
glue between them: DOM wrapper, layout pass, JNI bridge, CLI. See
`THIRD_PARTY_NOTICES.md` for every reused component and its license.

## Embedding API

Rust:

```rust
let mut engine = uniq_engine::Engine::new();
engine.set_font(&std::fs::read("/system/fonts/Roboto-Regular.ttf")?)?;
engine.set_viewport(1080.0, 1920.0);
engine.load_html(html_bytes, "https://example.com/");
// The embedder fetches linked stylesheets and feeds them back:
for css_url in engine.link_stylesheets() {
    engine.add_stylesheet(&fetch(&css_url)?);
}
let rgba = engine.render_rgba();           // premultiplied RGBA, w×h×4
let png = engine.render_png().unwrap();    // or PNG bytes
engine.scroll_to(200.0);
let url = engine.click(120.0, 40.0);       // hit-test → resolved URL
let value = engine.evaluate_js("document.title")?;
```

C ABI (`engine-ffi/`): `uniq_engine_new/free/load_html/set_font/
set_viewport/content_height/render/render_png/scroll_to/click/eval_js/
title` — see the header comments in `engine-ffi/src/lib.rs` for
ownership rules. JNI: the `native*` methods of
`com.uniq.engine.Engine` (create/destroy/loadHtml/setFont/setViewport/
contentHeight/render/renderPng/scrollTo/click/evalJs/title).

## Build

```sh
cargo check --workspace        # everything, incl. FFI + CLI
cargo test                     # 7 tests: parse, cascade, render, JS, click, scroll
cargo test --no-default-features   # fast check without Boa
cargo run -p uniq-render -- <url-or-file>   # render a page to out.png
cargo build --release -p uniq-engine-ffi    # libuniq_engine_ffi.so (cdylib)
```

Requires a Rust toolchain (edition 2021). No network needed once the
dependencies in `Cargo.lock` are in the local cargo registry.

Android (library targets arm64-v8a + armeabi-v7a, min API 24) — the
`.so` is built with cargo-ndk; no Android SDK is needed for the Rust
check above, and no APK is built here (engine only, no app module):

```sh
cargo ndk -t arm64-v8a -t armeabi-v7a -o <jniLibs> build --release -p uniq-engine-ffi
```

Release profile: `opt-level = "s"`, stripped symbols, `panic = abort`,
thin LTO — keep the `.so` small.

## CLI test harness

```sh
uniq-render [--width 800] [--height 600] [--font /path/to/font.ttf]
            [--out out.png] [--scroll 0] <url | path-to-html-file>
```

Fetches (http/https) or reads (file) a page, runs it through the
engine (including linked stylesheets and inline scripts), and writes a
PNG screenshot. If no `--font` is given it looks for DejaVu Sans in the
usual system locations (Roboto on Android); without a font, text is
laid out with estimated widths and not drawn. Prints title, node
count, content height and the PNG path.

## What renders today

- HTML parsing with the real HTML5 algorithm (html5ever), including
  error recovery for malformed pages.
- CSS: type / `#id` / `.class` / attribute selectors, descendant /
  child / sibling combinators, comma groups, `:root`, `:empty`,
  `:not()`, `:is()`/`:where()`; cascade by specificity, order and
  `!important`; inline `style=""`; `<style>` blocks; `<link>`
  stylesheets via the embedder. Properties: `display`, `color`,
  `background(-color)`, `font-size`, `font-weight`, `line-height`,
  `width`/`height`, `margin`/`padding` (incl. shorthands),
  `border`/`border-width`/`border-color`, `text-align`.
- Layout: block stacking, inline text wrapping with real font
  metrics, images as placeholders with intrinsic/attribute/CSS size,
  form controls as bordered boxes, centered/right-aligned text,
  hit-testing for links.
- Painting: backgrounds, borders, text (fontdue glyph rasterization),
  image placeholders, controls — software only, to an RGBA bitmap
  or PNG.
- JS (feature `js`, default on): inline `<script>` runs on load;
  `document.getElementById/querySelector/querySelectorAll/
  createElement/title`, element `textContent`/`innerHTML`
  (getter + setter), `getAttribute/setAttribute/removeAttribute`,
  `appendChild`; `addEventListener` is accepted but inert (no event
  loop yet). `evaluate_js` re-lays out after running.

## What does NOT work yet

- No flexbox, grid, floats, margin collapsing, `position`,
  `z-index`, or table layout. Percentage `height` resolves against
  0 (effectively `auto`).
- No `@media` (at-rules are skipped), no `font` shorthand, no
  `max-width`/`min-width`, no `vh`/`vw` units, no CSS variables,
  no `light-dark()` / `color-scheme`.
- No image decoding — `<img>` is a grey placeholder box with alt text.
- No external `<script src>` execution (URLs are listed via
  `script_sources()` for the embedder; it may fetch and
  `evaluate_js` them).
- No form submission, no navigation, no cookies, no storage — the
  engine renders one document; the embedder owns the rest.
- JS: no event dispatch (click handlers never fire), no `fetch`/
  `XMLHttpRequest`, no `window`, no timers, no `localStorage`,
  no `innerHTML` parsing of `<svg>`/namespaced content.
- Text: no bidi, no complex shaping, no `white-space: pre`, no
  text decoration (underline/strikethrough), no web fonts.

## Layout of the repo

```
engine/       uniq-engine crate (dom, css, layout, render, js, lib)
engine-ffi/   uniq-engine-ffi crate: C ABI + JNI, no browser code
render/       uniq-render binary: URL/file → PNG
engine/tests/ integration tests (parse, cascade, render, JS, click, scroll)
```

## License

MIT OR Apache-2.0 (our code). Reused components keep their own
licenses — see `THIRD_PARTY_NOTICES.md`.
