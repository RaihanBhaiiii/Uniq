//! `uniq-render` — CLI test harness for the Uniq engine.
//!
//! Loads a page (fetched over http/https, or read from a file) through
//! the engine and writes a PNG screenshot of the viewport.
//!
//! Usage:
//! ```text
//! uniq-render [--width 800] [--height 600] [--font /path/to/font.ttf]
//!             [--out out.png] [--scroll 0] [--wait 0] <url | path-to-html-file>
//! ```
//!
//! `--wait <ms>` runs JS timers for that long after load (e.g. for
//! `setTimeout` content). If no `--font` is given, the harness looks for
//! DejaVu Sans in the usual system locations (and Roboto on Android).
//! Without a font, text is laid out with estimated widths and not drawn.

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
    wait_ms: u64,
    /// Extra captures: after load, pump timers to each of these
    /// cumulative times (ms) and write `<out-stem>-<ms>.png` per shot.
    /// Used to verify video frames actually advance over time.
    shots: Vec<u64>,
}

fn parse_args() -> Result<Args, String> {
    let mut args = Args {
        input: String::new(),
        width: 800.0,
        height: 600.0,
        font: None,
        out: "out.png".to_string(),
        scroll: 0.0,
        wait_ms: 0,
        shots: Vec::new(),
    };
    let mut it = env::args().skip(1);
    while let Some(arg) = it.next() {
        match arg.as_str() {
            "--width" => args.width = next_float(&mut it, "--width")?,
            "--height" => args.height = next_float(&mut it, "--height")?,
            "--scroll" => args.scroll = next_float(&mut it, "--scroll")?,
            "--wait" => {
                args.wait_ms = next_value(&mut it, "--wait")?
                    .parse::<u64>()
                    .map_err(|_| "--wait needs a number of milliseconds".to_string())?
            }
            "--shots" => {
                let raw = next_value(&mut it, "--shots")?;
                let mut times: Vec<u64> = Vec::new();
                for part in raw.split(',') {
                    let t = part
                        .trim()
                        .parse::<u64>()
                        .map_err(|_| "--shots needs comma-separated milliseconds".to_string())?;
                    times.push(t);
                }
                times.sort_unstable();
                args.shots = times;
            }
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
    it.next().ok_or_else(|| format!("{flag} needs a value"))
}

fn next_float(it: &mut impl Iterator<Item = String>, flag: &str) -> Result<f32, String> {
    let v = next_value(it, flag)?;
    v.parse::<f32>()
        .map_err(|_| format!("{flag} needs a number, got {v:?}"))
}

fn print_usage() {
    eprintln!(
        "usage: uniq-render [--width 800] [--height 600] [--font /path/to/font.ttf]\n\
         \x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20\x20[--out out.png] [--scroll 0] [--wait 0] [--shots 0,500,1500] <url | path-to-html-file>"
    );
}

fn find_font(explicit: &Option<String>) -> Option<Vec<u8>> {
    if let Some(path) = explicit {
        return fs::read(path).ok();
    }
    DEFAULT_FONT_PATHS.iter().find_map(|p| fs::read(p).ok())
}

/// Fraction of pixels in the rendered viewport that are not (near-)white:
/// a rough "did anything paint?" signal.
fn non_white_fraction(rgba: &[u8]) -> f64 {
    if rgba.is_empty() {
        return 0.0;
    }
    let pixels = rgba.len() / 4;
    let mut painted = 0usize;
    for px in rgba.chunks_exact(4) {
        if px[0] < 250 || px[1] < 250 || px[2] < 250 {
            painted += 1;
        }
    }
    painted as f64 / pixels as f64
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

    let is_url = args.input.starts_with("http://") || args.input.starts_with("https://");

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

    if is_url {
        // The engine fetches the page, its stylesheets, images and
        // scripts, and runs the JS.
        if let Err(e) = engine.load_url(&args.input) {
            eprintln!("load failed: {e}");
            return ExitCode::from(1);
        }
    } else {
        let bytes = match fs::read(&args.input) {
            Ok(b) => b,
            Err(e) => {
                eprintln!("read file failed: {e}");
                return ExitCode::from(1);
            }
        };
        engine.load_html(&bytes, "");
    }

    if args.wait_ms > 0 {
        engine.pump_timers(args.wait_ms);
    }
    if args.scroll != 0.0 {
        engine.scroll_to(args.scroll);
    }

    // Media status (video currentTime / duration / paused).
    fn print_media(engine: &Engine) {
        for m in engine.media_info() {
            println!(
                "media: src={} current_time={:.2} duration={} paused={} playable={}",
                if m.current_src.is_empty() {
                    "(none)"
                } else {
                    &m.current_src
                },
                m.current_time,
                match m.duration {
                    Some(d) => format!("{d:.2}"),
                    None => "NaN".to_string(),
                },
                m.paused,
                m.playable
            );
        }
    }
    print_media(&engine);

    if !args.shots.is_empty() {
        let stem = args.out.strip_suffix(".png").unwrap_or(&args.out);
        let mut prev = 0u64;
        for t in &args.shots {
            if *t > prev {
                engine.pump_timers(t - prev);
            }
            prev = *t;
            print_media(&engine);
            let png = match engine.render_png() {
                Some(p) => p,
                None => {
                    eprintln!("render failed: no document");
                    return ExitCode::from(1);
                }
            };
            let path = format!("{stem}-{t}.png");
            if let Err(e) = fs::write(&path, &png) {
                eprintln!("write {path} failed: {e}");
                return ExitCode::from(1);
            }
            let painted = non_white_fraction(&engine.render_rgba());
            println!("shot {t}ms: painted {:.1}% png: {path} ({} bytes)", painted * 100.0, png.len());
        }
    }

    let title = engine.title();
    let nodes = engine.node_count();
    let content_height = engine.content_height();
    let rgba = engine.render_rgba();
    let painted = non_white_fraction(&rgba);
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
    println!("final url: {}", engine.current_url());
    println!("title: {}", if title.is_empty() { "(none)" } else { &title });
    println!("nodes: {nodes}");
    println!("content height: {:.0}px", content_height);
    println!("viewport: {:.0}x{:.0}", args.width, args.height);
    println!("painted: {:.1}%", painted * 100.0);
    println!("images decoded: {}", engine.images_decoded());
    println!("media backend: {}", engine.media_backend_name());
    println!("js errors: {}", engine.js_errors().len());
    for e in engine.js_errors() {
        println!("  js error: {e}");
    }
    println!("load errors: {}", engine.load_errors().len());
    for e in engine.load_errors().iter().take(10) {
        println!("  load error: {e}");
    }
    if let Some(nav) = engine.pending_navigation() {
        println!("pending navigation: {nav}");
    }
    println!("png: {} ({} bytes)", args.out, png.len());
    ExitCode::SUCCESS
}
