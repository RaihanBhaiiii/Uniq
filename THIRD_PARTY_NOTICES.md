# Third-party notices

Uniq reuses existing browser-engine components instead of reimplementing
them. Each crate below is used under its own license — see the crate's
own `LICENSE` file in the cargo registry / on crates.io. Our own glue
code (DOM wrapper, CSS cascade, layout pass, renderer, JS binding,
FFI, CLI) is MIT OR Apache-2.0.

Licenses below were verified from each crate's `Cargo.toml` in the
local cargo registry on 2026-12-02.

| Component | Crate (version used) | License | Used for |
| --- | --- | --- | --- |
| Servo HTML parser | `html5ever` 0.40.1, `markup5ever` 0.40.0, `tendril` 0.5.1 | MIT OR Apache-2.0 | HTML parsing (DOM) |
| Servo CSS | `cssparser` 0.38.0, `selectors` 0.43.0 | MPL-2.0 | CSS parsing, selector matching, specificity |
| Selector hash trait | `precomputed-hash` 0.1.1 | MIT | Hash trait required by `selectors` |
| Software rasterizer | `tiny-skia` 0.12.0, `tiny-skia-path` 0.12.0 | BSD-3-Clause | Painting to an RGBA bitmap |
| Font rasterization | `fontdue` 0.9.5 | MIT OR Apache-2.0 OR Zlib | Text measurement and glyph rasterization |
| JavaScript engine | `boa_engine` 0.22.0 (optional, `js` feature) | Unlicense OR MIT | JS execution + DOM binding |
| URL parsing | `url` 2.5.9 | MIT OR Apache-2.0 | URL parsing/resolution |
| HTTP fetch | `ureq` 3.5.2 | MIT OR Apache-2.0 | Engine HTTP(S) fetching (`net.rs`) + cookies |
| Image decoding | `image` 0.25.10 | MIT OR Apache-2.0 | PNG/JPEG/GIF/WebP decoding (`images.rs`) |
| MP4 demuxing | `mp4` 0.14.0 | MIT | Progressive MP4 parsing for video (`video.rs`) |
| H.264 decoding | `openh264` 0.4.4, `openh264-sys2` 0.4.4 | BSD-2-Clause | H.264 video decoding (Cisco OpenH264 C source, bundled in the crate and compiled at build time — no system ffmpeg, no downloads) |
| AAC audio decoding | `symphonia` 0.5.5, `symphonia-core` 0.5.5, `symphonia-codec-aac` 0.5.5 | MPL-2.0 | AAC audio decoding from MP4 (`video.rs`; the `mp4` crate demuxes, symphonia only decodes raw AAC frames) |
| Base64 | `base64` 0.23.1 | MIT OR Apache-2.0 | Decoding `data:` URIs for `<img>` |
| JNI bindings | `jni` 0.22.4 | MIT OR Apache-2.0 | Android embedding |
| C library types | `libc` 0.2.191 | MIT OR Apache-2.0 | `malloc`/`free` in the C ABI |
| Small vectors | `smallvec` 1.16.6 | MIT OR Apache-2.0 | Transitive (via html5ever/cssparser) |

Notes:

- `cssparser` and `selectors` are MPL-2.0: they are used as
  unmodified crates (dynamic dependency, no changes), which keeps
  their MPL obligations satisfied by attribution here and in
  `Cargo.lock`. If any MPL-licensed crate were ever patched or
  vendored, its source and changes would need to be published
  alongside. The same applies to the `symphonia` crates (MPL-2.0),
  used unmodified for AAC decoding.
- `openh264` / `openh264-sys2` are BSD-2-Clause: redistribution of
  the `.so` must retain the copyright notice (see the crates'
  `LICENSE` files). Note: Cisco's OpenH264 also carries its own
  patent-license terms for the H.264 codec — see
  <https://github.com/cisco/openh264#license> before shipping a
  commercial build.
- `tiny-skia` is BSD-3-Clause: its copyright notice is in the crate;
  redistribution of the `.so` must retain it (see the crate's
  `LICENSE` file).
- The test font used by the CLI and tests on this machine is DejaVu
  Sans (`/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf`), which is
  under its own license (Bitstream Vera / Arev based, free license)
  and is **not** shipped with the engine — the engine loads whatever
  font the embedder supplies (on Android: Roboto from the system).
