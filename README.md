# Uniq — a browser engine for old Android devices

A browser engine for **Android 7+ (API 24)**, written mostly in Rust,
built by reusing existing engine components instead of writing an engine
from scratch. Goal: a **real browsing experience** on old devices —
YouTube, news sites, anime streaming sites — everything a normal
browser does. Staying small is a preference, not a constraint: features
are not cut just to stay light.

> Status: **v0.4.0 — real pages load end to end.** The engine fetches
> pages over HTTP(S) itself (stylesheets, images, scripts included),
> lays out with flexbox and grid, runs JavaScript with timers, `fetch`,
> XHR, cookies and storage, and renders a bitmap. It is an **engine
> library only — there is no browser UI** (no Activity, no address bar,
> no tabs). The compatibility bar is the **VIA browser** (Play Store):
> everything VIA can do is the target. See
> [What renders today](#what-renders-today) and
> [What does NOT work yet](#what-does-not-work-yet) — the second list is
> honest, not a roadmap promise.

## Architecture

```
┌─────────────────────────────────────────────────────────────┐
│ embedder (Android app, CLI, …)                              │
│  • supplies a font, displays the bitmap, handles clicks     │
│  • (optionally) installs a real media backend for playback  │
├─────────────────────────────────────────────────────────────┤
│ engine-ffi/  C ABI + JNI bridge (thin)                      │
│  • uniq_engine_new/free/load_html/load_url/pump/            │
│    dispatch_click/pending_navigation/set_font/set_viewport/ │
│    content_height/render/click/eval_js (+ JNI native*)      │
├─────────────────────────────────────────────────────────────┤
│ engine/  uniq-engine crate                                  │
│  • dom.rs     — our TreeSink DOM on top of html5ever        │
│  • css.rs     — cascade + computed styles (cssparser,       │
│                 selectors): flex/grid, @media, vars, calc() │
│  • layout.rs  — block + flex + grid + absolute layout,      │
│                 inline wrapping, hit-testing                │
│  • render.rs  — software painting (tiny-skia + fontdue)     │
│  • js.rs      — Boa JS: DOM, events, timers, fetch, XHR,    │
│                 storage, cookies, media API (feature js)    │
│  • net.rs     — HTTP(S) fetching (ureq) + cookie jar        │
│  • storage.rs — per-origin localStorage / sessionStorage     │
│  • images.rs  — image decoding + cache (image crate)        │
│  • media.rs   — <video>/<audio> state + backend trait       │
│  • lib.rs     — public Engine API                            │
├─────────────────────────────────────────────────────────────┤
│ render/  uniq-render — CLI test harness (URL/file → PNG)    │
└─────────────────────────────────────────────────────────────┘
```

Reused components (Servo's html5ever/cssparser/selectors, tiny-skia,
fontdue, Boa, ureq, image, url) are used as crates, with our own code
as the thin glue between them: DOM wrapper, layout pass, JNI bridge,
CLI. See `THIRD_PARTY_NOTICES.md` for every reused component and its
license.

## Embedding API

Rust:

```rust
let mut engine = uniq_engine::Engine::new();
engine.set_font(&std::fs::read("/system/fonts/Roboto-Regular.ttf")?)?;
engine.set_viewport(1080.0, 1920.0);
engine.load_url("https://example.com/")?;   // fetches page + CSS + images + JS
let rgba = engine.render_rgba();           // premultiplied RGBA, w×h×4
let png = engine.render_png().unwrap();    // or PNG bytes
engine.scroll_to(200.0);
let url = engine.dispatch_click(120.0, 40.0);  // runs JS click handlers, returns link URL
engine.pump_timers(100);                   // let setTimeout / XHR finish
if let Some(nav) = engine.pending_navigation() {
    engine.load_url(&nav)?;                // JS asked to navigate (location.href = ...)
}
let value = engine.evaluate_js("document.title")?;
```

`load_url` returns an error only when the page itself could not be
fetched; missing stylesheets / images / scripts are recorded in
`engine.load_errors()`, script errors in `engine.js_errors()` — the
page still loads. For pages the embedder already has as bytes, use
`load_html(html, base_url)` (inline scripts run, external resources
are left to the embedder via `link_stylesheets()` /
`image_sources()` / `script_sources()` + `add_stylesheet()`).

C ABI (`engine-ffi/`): `uniq_engine_new/free/load_html/load_url/pump/
dispatch_click/pending_navigation/set_font/set_viewport/content_height/
render/render_png/scroll_to/click/eval_js/title` — see the header
comments in `engine-ffi/src/lib.rs` for ownership rules. JNI: the
`native*` methods of `com.uniq.engine.Engine` (create/destroy/
loadHtml/loadUrl/pump/dispatchClick/pendingNavigation/setFont/
setViewport/contentHeight/render/renderPng/scrollTo/click/evalJs/title).

Media playback: the engine ships a built-in software decoder
(`video.rs`): progressive MP4 files (H.264 video via OpenH264 +
AAC audio via Symphonia) decode in-engine, so `<video src="...mp4">`
plays for real — frames are painted and the clock (`currentTime`,
`duration`, `seek`, `pause`) works, with no platform backend. The
`MediaBackend` trait is still there for embedders that want a
platform decoder instead (Android MediaCodec / ExoPlayer, e.g. for
VP9/AV1 or hardware decoding), installed via
`MediaRegistry::set_backend`. See
[What does NOT work yet](#what-does-not-work-yet).

## Build

```sh
cargo check --workspace        # everything, incl. FFI + CLI
cargo test --workspace         # 66 tests: 65 lib/integration tests
                               # (parse, cascade, flex, grid, @media,
                               # vars/calc, images, load_url against a
                               # local server, cookies, storage,
                               # timers, JS, click, scroll, floats,
                               # tables, shadow DOM, workers, video
                               # playback, selector combinators,
                               # inline whitespace/margins, auto
                               # margins, presentational attributes,
                               # object-fit, grid track sizing) + 1 doc-test
cargo test --no-default-features   # fast check without Boa
cargo run -p uniq-render -- <url-or-file>   # render a page to out.png
cargo build --release -p uniq-engine-ffi    # libuniq_engine_ffi.so (cdylib)
```

Requires a Rust toolchain (edition 2021). `cargo test` needs no
network (the network test runs against a local `TcpListener` server);
`cargo build` needs the crates in `Cargo.lock` in the local cargo
registry. Rendering a live URL obviously needs internet.

Android (library targets arm64-v8a + armeabi-v7a, min API 24) — the
`.so` is built with cargo-ndk; no Android SDK is needed for the Rust
check above, and no APK is built here (engine only, no app module):

```sh
cargo ndk -t arm64-v8a -t armeabi-v7a -o <jniLibs> build --release -p uniq-engine-ffi
```

Release profile: `opt-level = "s"`, stripped symbols, `panic = abort`,
thin LTO.

## CLI test harness

```sh
uniq-render [--width 800] [--height 600] [--font /path/to/font.ttf]
            [--out out.png] [--scroll 0] [--wait 0]
            [--shots 0,500,1500] <url | path-to-html-file>
```

`--shots` captures extra frames at the given times (ms after load)
as `<out-stem>-<ms>.png`, to prove a video actually advances.

Fetches a page over http/https (or reads a file), runs it through the
engine — stylesheets, images, scripts, timers included — and writes a
PNG screenshot. `--wait <ms>` runs JS timers for that long after load
(e.g. for `setTimeout` content). If no `--font` is given it looks for
DejaVu Sans in the usual system locations (Roboto on Android); without
a font, text is laid out with estimated widths and not drawn. Prints
title, node count, content height, painted-pixel %, images decoded,
JS/load error counts, and the PNG path.

## What renders today

- HTML parsing with the real HTML5 algorithm (html5ever), including
  error recovery for malformed pages.
- **Network**: the engine fetches the page, linked stylesheets,
  images and external scripts itself (`load_url`), following
  redirects, with a cookie jar (RFC 6265 subset: domain/path match,
  expiry, `HttpOnly`, `document.cookie` interop) and a browser-like
  User-Agent.
- CSS: type / `#id` / `.class` / attribute selectors, descendant /
  child / sibling combinators, comma groups, `:root`, `:empty`,
  `:not()`, `:is()`/`:where()`; cascade by specificity, order and
  `!important`; inline `style=""`; `<style>` blocks; `<link>`
  stylesheets. Auto horizontal margins centre a fixed-width box
  (`margin: 0 auto`). Properties: `display` (block/inline/flex/grid/none),
  `color`, `background(-color)`, `font-size`, `font-weight`,
  `line-height`, `width`/`height` (incl. min/max), `margin`/`padding`
  (incl. shorthands), `border`/`border-width`/`border-color`,
  `text-align`, `position` (static/relative/absolute/fixed),
  `overflow`, `visibility`, `opacity`, `white-space`, `text-decoration`,
  `box-sizing`, `z-index`, `flex` (+ direction/wrap/grow/shrink/
  justify/align/order/gap), `grid` (+ template/columns/rows/areas/
  auto-flow/gap), `@media` (min/max-width), CSS variables
  (`var(--x, fallback)`),   `calc()`, `vw`/`vh`/`vmin`/`vmax`/`rem`,
  `hsl()`/named colors, `font` shorthand, `object-fit`
  (`fill`/`contain`/`cover`/`none`/`scale-down`).
- HTML presentational attributes act like low-priority author rules:
  `bgcolor`, `width`/`height` on table elements, and `align` (centres
  a table, sets cell text alignment). Author CSS still wins.
- Layout: block stacking, **flexbox** (row/column, wrap, grow/shrink,
  justify, align, align-content), **CSS grid** (explicit tracks incl.
  `fr`/`repeat()`/`minmax()`, negative line numbers, CSS-ordered
  auto-placement, spans, implicit rows),
  absolute/fixed positioning, inline text wrapping with real font
  metrics, hit-testing for links and click dispatch.
- Images: real decoding (PNG/JPEG/GIF/WebP via the `image` crate),
  cached by URL, scaled to the laid-out size, with `object-fit`.
- Painting: backgrounds, borders, text (fontdue glyph rasterization),
  real images, video/audio overlays (poster box + label — no decoder),
  underlines — software only, to an RGBA bitmap or PNG.
- JS (feature `js`, default on): inline + external `<script>` in
  document order; `document.getElementById/querySelector(All)/
  getElementsByTagName/ClassName/createElement/title/body/head/
  documentElement/cookie/readyState/location`, element
  `textContent`/`innerHTML`/`innerText`/`outerHTML`, attributes,
  `classList`, `style` (incl. `setProperty`), `dataset`,
  `appendChild/insertBefore/removeChild/replaceChild/remove/cloneNode`,
  `matches/closest`, traversal (`parentNode/children/firstChild/…`),
  `offsetWidth/offsetHeight`, `addEventListener` (element, document,
  window — with bubbling, `stopPropagation`, `preventDefault`),
  `dispatchEvent`; `window`/`self`/`location`/`navigator`/`console`,
  `localStorage`/`sessionStorage` (per-origin), `setTimeout`/
  `setInterval`/`clearTimeout`/`requestAnimationFrame`, `fetch`
  (Response with `ok/status/headers/text()/json()`), `XMLHttpRequest`
  (async + sync), `alert`. `evaluate_js` and `pump_timers` re-lay out
  after running.

## What does NOT work yet

- **YouTube's video player does not play (yet).** Direct
  `<video src="...mp4">` (progressive H.264 + AAC) plays for real —
  see [Media playback](#media-playback) — but YouTube's player needs
  MSE/DASH adaptive streaming and usually serves VP9/AV1, neither of
  which the engine has yet. The built-in decoder also has no audio
  output device: decoded PCM is handed to the embedder through
  `MediaBackend::audio_samples()` (on Android: feed it to
  AudioTrack); the engine itself makes no sound.
- **YouTube / JS-heavy app shells are partial.** The engine runs the
  scripts and renders what the page's static HTML + JS produce, but
  big web apps need APIs this engine does not have yet (`Promise`-based
  APIs beyond `fetch`, `crypto`, `indexedDB`, service workers,
  `canvas` 2D, WebGL). YouTube serves a JS app shell whose feed is
  built by those APIs — expect a shell, not a working feed, until
  those land. (Shadow DOM, custom elements, `MutationObserver`,
  `IntersectionObserver` and dedicated `Worker`s landed in v0.3.0.)
- **CSS grid track sizing is now bounded by the container.** `auto`
  tracks are clamped to the space the fixed tracks and gaps leave, and
  they stretch to fill the container when no `fr` track takes the rest
  (v0.4.0). Before this, an `auto` track took its max-content width
  (3800 px on BBC News), and 24-column grids inside it got no space,
  so body stories squeezed into one ~140 px column. Floats exist but
  do not narrow block boxes (only inline content avoids them); no
  margin collapsing; `rowspan` / `vertical-align` unsupported;
  `cellpadding`, `cellspacing` and `border` attributes on tables are
  ignored (`bgcolor`, `width` and `align` are applied as of v0.4.0).
- No `position: sticky`, no transforms/transitions/animations,
  no `clip-path`, no filters, no `object-position`, no web fonts
  (`@font-face` is parsed but not downloaded).
- No form submission/navigation from `<form>` (links and
  `location.href` work), no downloads, no file upload.
- Text: no bidi, no complex shaping, no `white-space: pre-wrap`
  edge cases, no hyphenation.
- JS: no `getComputedStyle`, no `Promise` constructor exposure beyond
  what Boa provides, no `WebSocket`, no `EventSource`.

## Real sites (checked 2026-12-12, debug CLI, `--wait 2000`)

- **example.com: pass.** 0 JS errors, 0 load errors.
- **Hacker News: good.** Real table rows — rank, title link,
  domain, and a subtext row (points / author / age / comments)
  under each story; header links spaced correctly, the orange
  `bgcolor` header paints, and the 85% table is centred. 0 JS
  errors; 1 load error (the SVG logo, whose format is not decoded).
- **BBC News: partial.** The lead card now follows its own CSS grid:
  the headline block sits beside the hero image in the first row, and
  the red LIVE label floats at the start of the first headline line
  instead of covering it. The three-story list and lower card rows
  render too. Headlines wrap more than on the real site because the
  Reith web fonts are not downloaded (the fallback serif is wider),
  the hero image keeps its own ratio (`aspect-ratio` is unsupported),
  and cards that the CSS places in 5–8 of 24 columns stay narrow at a
  1000 px window. 18 JS errors, 0 load errors.
- **YouTube home: shell only.** Title loads, 0% painted — the feed
  does not build. Direct progressive-MP4 `<video>` playback is
  proven separately (see [Media playback](#media-playback)).
- **YouTube video page / MyAnimeList: not verified in v0.3.**
  The video-page test was not re-run after the v0.2 attempt timed
  out; MyAnimeList's live load was not re-attempted.

## Layout of the repo

```
engine/       uniq-engine crate (dom, css, layout, render, js, net,
              storage, images, media, lib)
engine-ffi/   uniq-engine-ffi crate: C ABI + JNI, no browser code
render/       uniq-render binary: URL/file → PNG
engine/tests/ integration tests (parse, cascade, flex, grid, @media,
              vars/calc, images, load_url + cookies + storage + timers)
```

## License

MIT OR Apache-2.0 (our code). Reused components keep their own
licenses — see `THIRD_PARTY_NOTICES.md`.
