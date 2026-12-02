//! `uniq-render` — CLI test harness for the Uniq engine.
//!
//! Fetches (http/https) or reads (file) a page, runs it through the
//! engine, and writes a PNG screenshot.
//!
//! Usage:
//! ```text
//! uniq-render [--width 800] [--height 600] [--font /path/to/font.ttf]
//!             [--out out.png] [--scroll 0] <url | path-to-html-file>
//! ```
//!
//! If no `--font` is given, the harness looks for DejaVu Sans in the
//! usual system locations (and Roboto on Android). Without a font, text
//! is laid out with estimated widths and not drawn.

use std::env;
use std::fs;
use std::process::ExitCode;

use uniq_engine::Engine;

const DEFAULT_FONT_PATHS: &[&str] = &[
    "/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf",
    "/usr/share/fonts/TTF/DejaVuSans.ttf",
    "/usr/share/fonts/dejavu/DejaVuSans.ttf",
    "/system/fonts/Roboto-Regular.ttf",
];

struct Args {
    input: String,
    width: f32,
    height: f32,
    font: Option<String>,
    out: String,
    scroll: f32,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        input: String::new(),
        width: 800.0,
        height: 600.0,
        font: None,
        out: "out.png".to_string(),
        scroll: 0.0,
    };
    let mut it = env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--width" => args.width = next_float(&mut it, "--width")?,
            "--height" => args.height = next_float(&mut it, "--height")?,
            "--scroll" => args.scroll = next_float(&mut it, "--scroll")?,
            "--font" => args.font = Some(next_value(&mut it, "--font")?),
            "--out" => args.out = next_value(&mut it, "--out")?,
            "--help" | "-h" => {
                print_usage();
                std::process::exit(0);
            }
            other if other.starts_with('-') => return Err(format!("unknown option: {other}")),
            other => {
                if !args.input.is_empty() {
                    return Err("only one input (URL or file) is allowed".to_string());
                }
                args.input = other.to_string();
            }
        }
    }
    if args.input.is_empty() {
        return Err("missing input: a URL or an HTML file".to_string());
    }
    Ok(args)
}

fn next_value(it: &mut impl Iterator<Item = String>, flag: &str) -> Result<String, String> {
    it.next()
        .ok_or_else(|| format!("{flag} needs a value"))
}

fn next_float(it: &mut impl Iterator<Item = String>, flag: &str) -> Result<f32, String> {
    let v = next_value(it, flag)?;
    v.parse::<f32>()
        .map_err(|_| format!("{flag} needs a number, got {v:?}"))
}

fn print_usage() {
    eprintln!(
        "usage: uniq-render [--width 800] [--height 600] [--font /path/to/font.ttf]\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20[--out out.png] [--scroll 0] <url | path-to-html-file>"
    );
}

fn fetch(url: &str) -> Result<Vec<u8>, String> {
    let mut response = ureq::get(url)
        .call()
        .map_err(|e| format!("fetch failed: {e}"))?;
    response
        .body_mut()
        .read_to_vec()
        .map_err(|e| format!("read body failed: {e}"))
}

fn load(arg: &str) -> Result<(Vec<u8>, String), String> {
    if arg.starts_with("http://") || arg.starts_with("https://") {
        Ok((fetch(arg)?, arg.to_string()))
    } else {
        let bytes = fs::read(arg).map_err(|e| format!("read file failed: {e}"))?;
        Ok((bytes, String::new()))
    }
}

fn find_font(explicit: &Option<String>) -> Option<Vec<u8>> {
    if let Some(path) = explicit {
        return fs::read(path).ok();
    }
    DEFAULT_FONT_PATHS.iter().find_map(|p| fs::read(p).ok())
}

fn main() -> ExitCode {
    let args = match parse_args() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("{e}");
            print_usage();
            return ExitCode::from(2);
        }
    };

    let (bytes, base_url) = match load(&args.input) {
        Ok(v) => v,
        Err(e) => {
            eprintln!("{e}");
            return ExitCode::from(1);
        }
    };

    let mut engine = Engine::new();
    match find_font(&args.font) {
        Some(font_bytes) => {
            if let Err(e) = engine.set_font(&font_bytes) {
                eprintln!("warning: font rejected ({e}); text will not be drawn");
            }
        }
        None => eprintln!("warning: no font found; text will not be drawn"),
    }
    engine.set_viewport(args.width, args.height);
    engine.load_html(&bytes, &base_url);

    // Fetch linked stylesheets (the embedder's job in real use) and feed
    // them back to the engine.
    for css_url in engine.link_stylesheets() {
        match fetch(&css_url) {
            Ok(css_bytes) => {
                let css = String::from_utf8_lossy(&css_bytes);
                engine.add_stylesheet(&css);
                println!("stylesheet: {css_url} ({} bytes)", css_bytes.len());
            }
            Err(e) => eprintln!("warning: stylesheet {css_url} not fetched: {e}"),
        }
    }
    if args.scroll != 0.0 {
        engine.scroll_to(args.scroll);
    }

    let title = engine.title();
    let nodes = engine.node_count();
    let content_height = engine.content_height();
    let png = match engine.render_png() {
        Some(p) => p,
        None => {
            eprintln!("render failed: no document");
            return ExitCode::from(1);
        }
    };
    if let Err(e) = fs::write(&args.out, &png) {
        eprintln!("write {} failed: {e}", args.out);
        return ExitCode::from(1);
    }

    println!("source: {}", args.input);
    println!("bytes: {}", bytes.len());
    println!("title: {}", if title.is_empty() { "(none)" } else { &title });
    println!("nodes: {nodes}");
    println!("content height: {:.0}px", content_height);
    println!("viewport: {:.0}x{:.0}", args.width, args.height);
    println!("png: {} ({} bytes)", args.out, png.len());
    ExitCode::SUCCESS
}
