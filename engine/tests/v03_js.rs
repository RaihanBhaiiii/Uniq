//! v0.3 JS tests: watchdog, MutationObserver, IntersectionObserver,
//! Worker, custom elements + Shadow DOM. All through the public Engine
//! API (`load_html` + `evaluate_js` + `pump_timers`).

use std::io::{Read, Write};
use std::net::TcpListener;
use std::thread;

use uniq_engine::Engine;

const FONT: &[u8] = include_bytes!("/usr/share/fonts/truetype/dejavu/DejaVuSans.ttf");

fn engine_with(html: &str) -> Engine {
    let mut engine = Engine::new();
    engine.set_font(FONT).expect("test font must load");
    engine.set_viewport(800.0, 600.0);
    engine.load_html(html.as_bytes(), "https://example.test/");
    engine
}

fn js(engine: &mut Engine, code: &str) -> String {
    engine.evaluate_js(code).expect("js eval")
}

// --- 1. watchdog -----------------------------------------------------------

#[test]
fn watchdog_infinite_loop_errors_instead_of_hanging() {
    let mut engine = engine_with("<html><body><p>hi</p></body></html>");
    assert!(engine.evaluate_js("while(true){}").is_err());
    assert!(engine.evaluate_js("for(;;){}").is_err());
    // The engine is still usable after the watchdog fires.
    assert_eq!(js(&mut engine, "1 + 1"), "2");
    assert!(engine.evaluate_js("let i = 0; while (i < 10) { i++; } i").is_ok());
}

#[test]
fn watchdog_infinite_loop_script_is_recorded_as_js_error() {
    let mut engine = engine_with(
        "<html><body><script>while(true){}</script><p>hi</p></body></html>",
    );
    assert!(
        !engine.js_errors().is_empty(),
        "loop script must land in js_errors, got {:?}",
        engine.js_errors()
    );
}

// --- 2. MutationObserver ----------------------------------------------------

#[test]
fn mutation_observer_sees_append_and_set_attribute() {
    let mut engine = engine_with(
        "<html><body><div id=\"box\"></div></body></html>",
    );
    js(
        &mut engine,
        "window.__mo = []; \
         new MutationObserver(function(recs){ \
           for (const r of recs) window.__mo.push(r.type + ':' + (r.attributeName || '')); \
         }).observe(document.getElementById('box'), \
           {childList: true, attributes: true, subtree: true});",
    );
    js(
        &mut engine,
        "document.getElementById('box').appendChild(document.createElement('span')); \
         document.getElementById('box').setAttribute('data-x', '1');",
    );
    assert_eq!(js(&mut engine, "window.__mo.join(',')"), "childList:,attributes:data-x");
}

// --- 3. IntersectionObserver -------------------------------------------------

#[test]
fn intersection_observer_fires_for_element_in_view() {
    let mut engine = engine_with(
        "<html><body><div id=\"box\" style=\"width:100px;height:100px\">x</div></body></html>",
    );
    js(
        &mut engine,
        "window.__io = []; \
         new IntersectionObserver(function(entries){ \
           for (const e of entries) window.__io.push(e.isIntersecting + ':' + e.intersectionRatio); \
         }).observe(document.getElementById('box'));",
    );
    engine.pump_timers(50);
    assert_eq!(js(&mut engine, "window.__io.join(',')"), "true:1");
}

// --- 4. Worker ---------------------------------------------------------------

const WORKER_JS: &[u8] = b"onmessage = function(e){ postMessage('echo:' + e.data); };\npostMessage('ready');\n";

fn start_worker_server() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind test server");
    let port = listener.local_addr().unwrap().port();
    thread::spawn(move || {
        for stream in listener.incoming() {
            let mut stream = match stream {
                Ok(s) => s,
                Err(_) => continue,
            };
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
            let (status, body): (&str, &[u8]) = if path == "/worker.js" {
                ("200 OK", WORKER_JS)
            } else {
                ("404 Not Found", b"nope")
            };
            let header = format!(
                "HTTP/1.1 {status}\r\nContent-Type: application/javascript\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = stream.write_all(header.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    port
}

#[test]
fn worker_posts_message_back_and_echoes() {
    let port = start_worker_server();
    let mut engine = engine_with("<html><body><p>hi</p></body></html>");
    js(
        &mut engine,
        &format!(
            "window.__wlog = []; \
             window.__w = new Worker('http://127.0.0.1:{port}/worker.js'); \
             window.__w.onmessage = function(e){{ window.__wlog.push(e.data); }};"
        ),
    );
    engine.pump_timers(800);
    assert!(
        js(&mut engine, "window.__wlog.join(',')").contains("ready"),
        "worker 'ready' message not received, log={}",
        js(&mut engine, "window.__wlog.join(',')")
    );
    js(&mut engine, "window.__w.postMessage('ping')");
    engine.pump_timers(800);
    assert!(
        js(&mut engine, "window.__wlog.join(',')").contains("echo:ping"),
        "worker echo not received, log={}",
        js(&mut engine, "window.__wlog.join(',')")
    );
    js(&mut engine, "window.__w.terminate()");
    engine.pump_timers(50);
}

// --- 5. custom elements -------------------------------------------------------

#[test]
fn custom_elements_define_create_and_callbacks() {
    let mut engine = engine_with(
        "<html><body><my-el id=\"pre\"></my-el></body></html>",
    );
    js(
        &mut engine,
        "window.__connected = 0; window.__disconnected = 0; window.__wd = 0; \
         function MyEl(){ this.setAttribute('data-built', 'yes'); } \
         window.MyEl = MyEl; \
         MyEl.prototype.connectedCallback = function(){ window.__connected++; }; \
         MyEl.prototype.disconnectedCallback = function(){ window.__disconnected++; }; \
         customElements.whenDefined('my-el').then(function(){ window.__wd = 1; }); \
         customElements.define('my-el', MyEl); \
         const el = document.createElement('my-el'); \
         document.body.appendChild(el); \
         window.__el = el; \
         window.__lenBeforeRemove = document.getElementsByTagName('my-el').length; \
         el.remove();",
    );
    // define() upgraded the parser-created element (constructor ran,
    // connectedCallback fired) and createElement + appendChild ran the
    // constructor + connectedCallback for the new one.
    assert_eq!(
        js(&mut engine, "document.getElementById('pre').getAttribute('data-built')"),
        "yes"
    );
    // Two custom elements while both are attached; one after el.remove().
    assert_eq!(js(&mut engine, "window.__lenBeforeRemove"), "2");
    assert_eq!(
        js(&mut engine, "document.getElementsByTagName('my-el').length"),
        "1"
    );
    assert_eq!(js(&mut engine, "window.__connected"), "2");
    assert_eq!(js(&mut engine, "window.__disconnected"), "1");
    assert_eq!(js(&mut engine, "window.__wd"), "1");
    assert_eq!(
        js(&mut engine, "customElements.get('my-el') === window.MyEl"),
        "true"
    );
    // whenDefined on an already-defined name resolves; the .then job
    // runs when the eval ends, so read the flag in a later eval.
    js(
        &mut engine,
        "customElements.whenDefined('my-el').then(function(){ window.__wd2 = 1; });",
    );
    assert_eq!(js(&mut engine, "window.__wd2 || 0"), "1");
}

// --- 6. shadow DOM --------------------------------------------------------------

#[test]
fn attach_shadow_renders_shadow_content() {
    let mut engine = engine_with(
        "<html><body><div id=\"host\"></div></body></html>",
    );
    js(
        &mut engine,
        "const host = document.getElementById('host'); \
         const sr = host.attachShadow({mode: 'open'}); \
         sr.innerHTML = '<p>Shadow hello</p>'; \
         window.__shadowText = host.shadowRoot.textContent; \
         window.__rootText = host.shadowRoot.querySelector('p').getRootNode().textContent; \
         window.__hostTag = host.shadowRoot.host.tagName;",
    );
    assert_eq!(js(&mut engine, "window.__shadowText"), "Shadow hello");
    assert_eq!(js(&mut engine, "window.__rootText"), "Shadow hello");
    assert_eq!(js(&mut engine, "window.__hostTag"), "DIV");
    // Shadow content is real DOM: the host's shadow tree holds the text.
    assert_eq!(
        js(&mut engine, "document.getElementById('host').shadowRoot.innerHTML"),
        "<p>Shadow hello</p>"
    );
    // And it renders: layout uses dom::render_children, so shadow text
    // contributes to content height exactly like light-DOM text.
    let before = engine.content_height();
    let mut engine2 = engine_with(
        "<html><body><div id=\"host\"></div></body></html>",
    );
    let h_empty = engine2.content_height();
    js(
        &mut engine2,
        "const sr = document.getElementById('host').attachShadow({mode: 'open'});          sr.innerHTML = '<p>Shadow hello</p>';",
    );
    assert!(
        engine2.content_height() > h_empty,
        "shadow text must add height: empty={h_empty}, shadow={}",
        engine2.content_height()
    );
    let _ = before;
}
