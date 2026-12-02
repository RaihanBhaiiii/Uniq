//! v0.2.0 tests: flexbox, grid, @media, CSS vars / calc(), image
//! decoding, and `load_url` against a tiny local HTTP server (offline
//! safe — nothing here touches the real internet).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::thread;

use uniq_engine::images::DecodedImage;
use uniq_engine::Engine;

const FONT: &[u8] = include_bytes!("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf");

fn engine_with(html: &str, width: f32) -> Engine {
    let mut engine = Engine::new();
    engine.set_font(FONT).expect("test font must load");
    engine.set_viewport(width, 600.0);
    engine.load_html(html.as_bytes(), "https://example.test/");
    engine
}

fn offset_width(engine: &mut Engine, id: &str) -> f64 {
    engine
        .evaluate_js(&format!("document.getElementById('{id}').offsetWidth"))
        .expect("js eval")
        .parse::<f64>()
        .expect("offsetWidth is a number")
}

#[test]
fn flex_row_distributes_width() {
    let mut engine = engine_with(
        "<html><head><style>\
         #row { display: flex; width: 600px; } \
         #row div { flex: 1; height: 10px; } \
         </style></head><body>\
         <div id=\"row\"><div id=\"a\"></div><div id=\"b\"></div><div id=\"c\"></div></div>\
         </body></html>",
        800.0,
    );
    // 600px container, three flex:1 children → 200px each.
    assert_eq!(offset_width(&mut engine, "a"), 200.0);
    assert_eq!(offset_width(&mut engine, "b"), 200.0);
    assert_eq!(offset_width(&mut engine, "c"), 200.0);
}

#[test]
fn flex_column_stacks_children() {
    let engine = engine_with(
        "<html><head><style>\
         #col { display: flex; flex-direction: column; width: 100px; } \
         #col div { height: 50px; } \
         </style></head><body>\
         <div id=\"col\"><div></div><div></div></div>\
         </body></html>",
        800.0,
    );
    assert!(engine.content_height() >= 100.0);
}

#[test]
fn grid_two_columns() {
    let mut engine = engine_with(
        "<html><head><style>\
         #g { display: grid; grid-template-columns: 200px 200px; } \
         #g div { height: 10px; } \
         </style></head><body>\
         <div id=\"g\"><div id=\"a\"></div><div id=\"b\"></div></div>\
         </body></html>",
        800.0,
    );
    assert_eq!(offset_width(&mut engine, "a"), 200.0);
    assert_eq!(offset_width(&mut engine, "b"), 200.0);
}

#[test]
fn media_query_applies_by_viewport() {
    let html = "<html><head><style>\
         #box { width: 300px; height: 10px; } \
         @media (max-width: 500px) { #box { width: 100px; } } \
         </style></head><body><div id=\"box\"></div></body></html>";
    let mut narrow = engine_with(html, 400.0);
    assert_eq!(offset_width(&mut narrow, "box"), 100.0);
    let mut wide = engine_with(html, 800.0);
    assert_eq!(offset_width(&mut wide, "box"), 300.0);
}

#[test]
fn css_var_and_calc_resolve() {
    let mut engine = engine_with(
        "<html><head><style>\
         :root { --w: 120px; } \
         #box { width: calc(var(--w) + 20px); height: 10px; } \
         </style></head><body><div id=\"box\"></div></body></html>",
        800.0,
    );
    assert_eq!(offset_width(&mut engine, "box"), 140.0);
}

#[test]
fn image_decode_1x1_png() {
    // A 1x1 transparent PNG.
    let bytes: &[u8] = &[
        0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48,
        0x44, 0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00,
        0x00, 0x1F, 0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78,
        0x9C, 0x63, 0x00, 0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00,
        0x00, 0x00, 0x00, 0x49, 0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
    ];
    let img = DecodedImage::decode(bytes).expect("1x1 png must decode");
    assert_eq!((img.width, img.height), (1, 1));
    assert!(DecodedImage::decode(b"not an image").is_err());
}

// --- local test server ------------------------------------------------------

/// A 1x1 transparent PNG (same bytes as above).
const PNG_1X1: &[u8] = &[
    0x89, 0x50, 0x4E, 0x47, 0x0D, 0x0A, 0x1A, 0x0A, 0x00, 0x00, 0x00, 0x0D, 0x49, 0x48, 0x44,
    0x52, 0x00, 0x00, 0x00, 0x01, 0x00, 0x00, 0x00, 0x01, 0x08, 0x06, 0x00, 0x00, 0x00, 0x1F,
    0x15, 0xC4, 0x89, 0x00, 0x00, 0x00, 0x0A, 0x49, 0x44, 0x41, 0x54, 0x78, 0x9C, 0x63, 0x00,
    0x01, 0x00, 0x00, 0x05, 0x00, 0x01, 0x0D, 0x0A, 0x2D, 0xB4, 0x00, 0x00, 0x00, 0x00, 0x49,
    0x45, 0x4E, 0x44, 0xAE, 0x42, 0x60, 0x82,
];

const PAGE: &str = "<html><head><title>Local Test</title>\
<link rel=\"stylesheet\" href=\"/style.css\">\
<script src=\"/app.js\"></script></head><body>\
<div id=\"box\">box</div>\
<img src=\"/img.png\" width=\"10\" height=\"10\">\
<img src=\"data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAAEAAAABCAYAAAAfFcSJAAAADUlEQVR42mP8z8BQDwAEhQGAhKmMIQAAAABJRU5ErkJggg==\" width=\"5\" height=\"5\">\
<p id=\"out\">unset</p>\
<script>\
  document.cookie = 'seen=yes';\
  localStorage.setItem('k', 'v');\
  fetch('/api').then(function (r) { return r.text(); }).then(function (t) {\
    document.getElementById('out').textContent = t;\
  });\
  setTimeout(function () { document.getElementById('box').textContent = 'timed'; }, 10);\
</script></body></html>";

const PAGE2: &str = "<html><head><title>Page Two</title></head><body>\
<p id=\"stored\">?</p>\
<script>document.getElementById('stored').textContent = localStorage.getItem('k');</script>\
</body></html>";

/// Serve pages on 127.0.0.1 and record every `Cookie:` header seen.
fn start_server(seen_cookies: Arc<Mutex<Vec<String>>>) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = match stream {
                Ok(s) => s,
                Err(_) => continue,
            };
            // Read until the end of the header block (requests can arrive
            // in more than one TCP segment).
            let mut raw: Vec<u8> = Vec::new();
            loop {
                let mut chunk = [0u8; 4096];
                match stream.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => {
                        raw.extend_from_slice(&chunk[..n]);
                        if raw.windows(4).any(|w| w == b"\r\n\r\n") {
                            break;
                        }
                    }
                    Err(_) => break,
                }
            }
            let request = String::from_utf8_lossy(&raw).into_owned();
            let path = request
                .lines()
                .next()
                .and_then(|l| l.split_whitespace().nth(1))
                .unwrap_or("/")
                .to_string();
            for line in request.lines() {
                // Header names are serialized lowercase by the http crate.
                if let Some(cookie) = line.strip_prefix("cookie:") {
                    seen_cookies
                        .lock()
                        .unwrap()
                        .push(cookie.trim().to_string());
                }
            }
            let (status, content_type, body, extra_headers): (
                &str,
                &str,
                Vec<u8>,
                &str,
            ) = match path.as_str() {
                "/" => (
                    "200 OK",
                    "text/html",
                    PAGE.as_bytes().to_vec(),
                    "Set-Cookie: server=1; Path=/\r\n",
                ),
                "/style.css" => (
                    "200 OK",
                    "text/css",
                    b"#box { width: 123px; height: 10px; }".to_vec(),
                    "",
                ),
                "/app.js" => (
                    "200 OK",
                    "application/javascript",
                    b"document.getElementById('box').setAttribute('data-js', 'ran');".to_vec(),
                    "",
                ),
                "/img.png" => ("200 OK", "image/png", PNG_1X1.to_vec(), ""),
                "/api" => ("200 OK", "text/plain", b"hello-api".to_vec(), ""),
                "/page2" => ("200 OK", "text/html", PAGE2.as_bytes().to_vec(), ""),
                _ => ("404 Not Found", "text/plain", b"nope".to_vec(), ""),
            };
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(&body);
            let _ = stream.flush();
        }
    });
    port
}

#[test]
fn load_url_local_server_end_to_end() {
    let seen_cookies = Arc::new(Mutex::new(Vec::new()));
    let port = start_server(seen_cookies.clone());
    let base = format!("http://127.0.0.1:{port}");

    let mut engine = Engine::new();
    engine.set_font(FONT).expect("test font must load");
    engine.set_viewport(800.0, 600.0);
    engine
        .load_url(&format!("{base}/"))
        .expect("local page must load");

    assert_eq!(engine.title(), "Local Test");
    assert!(engine.content_height() > 0.0, "page must lay out");
    assert!(engine.load_errors().is_empty(), "load errors: {:?}", engine.load_errors());
    assert!(engine.js_errors().is_empty(), "js errors: {:?}", engine.js_errors());
    // External stylesheet applied.
    assert_eq!(offset_width(&mut engine, "box"), 123.0);
    // External script ran.
    let ran = engine
        .evaluate_js("document.getElementById('box').getAttribute('data-js')")
        .expect("js eval");
    assert_eq!(ran, "ran");
    // Image fetched + decoded (one remote PNG, one data: URI PNG).
    assert_eq!(engine.images_decoded(), 2);
    // fetch() worked (promise resolved during load).
    let out = engine
        .evaluate_js("document.getElementById('out').textContent")
        .expect("js eval");
    assert_eq!(out, "hello-api");
    // setTimeout fired during the load pump.
    let box_text = engine
        .evaluate_js("document.getElementById('box').textContent")
        .expect("js eval");
    assert_eq!(box_text, "timed");
    // document.cookie round-trips.
    let cookie = engine.evaluate_js("document.cookie").expect("js eval");
    assert!(cookie.contains("seen=yes"), "cookie: {cookie:?}");
    assert!(cookie.contains("server=1"), "cookie: {cookie:?}");

    // Second page on the same origin: cookies are sent, localStorage
    // persists.
    engine
        .load_url(&format!("{base}/page2"))
        .expect("page2 must load");
    let stored = engine
        .evaluate_js("document.getElementById('stored').textContent")
        .expect("js eval");
    assert_eq!(stored, "v");
    let cookies = seen_cookies.lock().unwrap();
    assert!(
        cookies.iter().any(|c| c.contains("seen=yes")),
        "server never saw the JS cookie: {cookies:?}"
    );
    assert!(
        cookies.iter().any(|c| c.contains("server=1")),
        "server never saw its own cookie: {cookies:?}"
    );
}

#[test]
fn load_url_404_is_an_error() {
    let seen_cookies = Arc::new(Mutex::new(Vec::new()));
    let port = start_server(seen_cookies);
    let mut engine = Engine::new();
    let result = engine.load_url(&format!("http://127.0.0.1:{port}/missing"));
    assert!(result.is_err(), "404 must fail load_url");
}

#[test]
fn noscript_content_never_paints() {
    let engine = engine_with(
        "<html><body><p>real</p>\
         <noscript><p>line one</p><p>line two</p><p>line three</p><p>line four</p><p>line five</p></noscript></body></html>",
        800.0,
    );
    // Five extra paragraphs inside <noscript> must not add any height:
    // one visible paragraph is ~50px; five more would be ~200px.
    assert!(
        engine.content_height() < 100.0,
        "noscript leaked into layout, height: {}",
        engine.content_height()
    );
}

#[test]
fn insert_adjacent_html_and_prepend_append() {
    let mut engine = engine_with(
        "<html><body><div id=\"d\"><p id=\"m\">mid</p></div></body></html>",
        800.0,
    );
    engine
        .evaluate_js(
            "var d = document.getElementById('d'); \
             d.insertAdjacentHTML('afterbegin', '<p id=\"a\">first</p>'); \
             d.insertAdjacentHTML('beforeend', '<p id=\"z\">last</p>'); \
             d.prepend('>>'); \
             d.append(document.createElement('span'));",
        )
        .expect("js eval");
    let first = engine
        .evaluate_js("document.getElementById('d').children[0].id")
        .expect("js eval");
    assert_eq!(first, "a");
    let text = engine
        .evaluate_js("document.getElementById('d').textContent")
        .expect("js eval");
    assert!(text.starts_with(">>"), "prepended text first: {text:?}");
    assert!(text.contains("last"), "beforeend node present: {text:?}");
    let last_tag = engine
        .evaluate_js(
            "document.getElementById('d').children[document.getElementById('d').children.length - 1].tagName",
        )
        .expect("js eval");
    assert_eq!(last_tag, "SPAN");
}

#[test]
fn timers_and_xhr_basics() {
    let mut engine = engine_with(
        "<html><body><p id=\"x\">0</p>\
         <script>\
         var n = 0;\
         setInterval(function () { n += 1; document.getElementById('x').textContent = n; }, 20);\
         </script></body></html>",
        800.0,
    );
    engine.pump_timers(100);
    let text = engine
        .evaluate_js("document.getElementById('x').textContent")
        .expect("js eval");
    let n: i64 = text.parse().unwrap_or(0);
    assert!(n >= 2, "interval should have fired at least twice, got {n}");
}
