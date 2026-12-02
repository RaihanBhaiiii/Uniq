//! Networking for the Uniq engine: HTTP(S) fetching with a cookie jar.
//!
//! The fetcher is what the engine (and JS `fetch` / `XMLHttpRequest`)
//! use to load pages, stylesheets, scripts and images. It is deliberately
//! small: `ureq` does TLS, redirects and gzip; we add cookie storage
//! (RFC 6265, the parts that matter: `Set-Cookie` parsing, domain/path
//! matching, expiry, `document.cookie` interop) and a single
//! browser-like `User-Agent`.

use std::collections::HashMap;
use std::time::{Duration, SystemTime};

use url::Url;
use ureq::ResponseExt;

/// The engine's User-Agent. Identifies us as Uniq; real sites serve
/// their normal desktop pages to this string.
pub const USER_AGENT: &str =
    "Mozilla/5.0 (Linux; Android 7.0; Uniq/0.2.0) AppleWebKit/537.36 (KHTML, like Gecko) Uniq/0.2.0 Chrome/120.0 Safari/537.36";

/// One stored cookie.
#[derive(Clone, Debug)]
pub struct Cookie {
    pub name: String,
    pub value: String,
    /// Lower-cased host the cookie belongs to (empty = host-only, set
    /// from the response URL).
    pub domain: String,
    /// True when the `Domain=` attribute was present (cookie is sent to
    /// subdomains too).
    pub domain_attr: bool,
    pub path: String,
    pub expires: Option<SystemTime>,
    pub secure: bool,
    pub http_only: bool,
}

impl Cookie {
    /// Should this cookie be sent with a request to `url`?
    pub fn matches(&self, url: &Url) -> bool {
        let host = url.host_str().unwrap_or("").to_ascii_lowercase();
        if self.secure && url.scheme() != "https" {
            return false;
        }
        if let Some(exp) = self.expires {
            if SystemTime::now() >= exp {
                return false;
            }
        }
        // Domain match: exact host, or (Domain attr) a suffix match.
        if self.domain_attr {
            if host != self.domain && !host.ends_with(&format!(".{}", self.domain)) {
                return false;
            }
        } else if host != self.domain {
            return false;
        }
        // Path match: request path starts with the cookie path.
        let req_path = url.path();
        if !req_path.starts_with(&self.path) {
            return false;
        }
        true
    }
}

/// Parse one `Set-Cookie` header value into a cookie, given the URL it
/// came from (for the default domain/path). Returns `None` if the
/// header is malformed.
pub fn parse_set_cookie(header: &str, from_url: &Url) -> Option<Cookie> {
    let mut parts = header.split(';');
    let first = parts.next()?.trim();
    let (name, value) = first.split_once('=')?;
    let name = name.trim().to_string();
    let value = value.trim().to_string();
    if name.is_empty() {
        return None;
    }
    let host = from_url.host_str().unwrap_or("").to_ascii_lowercase();
    let mut cookie = Cookie {
        name,
        value,
        domain: host,
        domain_attr: false,
        path: default_path(from_url.path()),
        expires: None,
        secure: false,
        http_only: false,
    };
    for attr in parts {
        let attr = attr.trim();
        let (k, v) = match attr.split_once('=') {
            Some((k, v)) => (k.trim().to_ascii_lowercase(), Some(v.trim())),
            None => (attr.to_ascii_lowercase(), None),
        };
        match (k.as_str(), v) {
            ("domain", Some(d)) => {
                cookie.domain = d.trim_start_matches('.').to_ascii_lowercase();
                cookie.domain_attr = true;
            }
            ("path", Some(p)) => {
                if p.starts_with('/') {
                    cookie.path = p.to_string();
                }
            }
            ("max-age", Some(s)) => {
                if let Ok(secs) = s.parse::<i64>() {
                    if secs <= 0 {
                        // Already expired: keep it with a past expiry so
                        // the jar deletes it.
                        cookie.expires =
                            Some(SystemTime::now() - Duration::from_secs(1));
                    } else {
                        cookie.expires = Some(
                            SystemTime::now() + Duration::from_secs(secs as u64),
                        );
                    }
                }
            }
            ("expires", Some(_)) => {
                // Full HTTP-date parsing is overkill here; Max-Age is
                // what modern sites use. An Expires-only cookie is
                // treated as a session cookie (kept until engine close).
            }
            ("secure", _) => cookie.secure = true,
            ("httponly", _) => cookie.http_only = true,
            _ => {}
        }
    }
    Some(cookie)
}

/// Default cookie path: the request path up to the last `/`.
fn default_path(path: &str) -> String {
    match path.rfind('/') {
        Some(0) => "/".to_string(),
        Some(i) => path[..i].to_string(),
        None => "/".to_string(),
    }
}

/// A cookie jar: cookies keyed by (domain, path, name).
#[derive(Clone, Debug, Default)]
pub struct CookieJar {
    cookies: Vec<Cookie>,
}

impl CookieJar {
    pub fn new() -> Self {
        CookieJar::default()
    }

    /// Store cookies from `Set-Cookie` response headers.
    pub fn store_from_headers(&mut self, headers: &[(String, String)], from_url: &Url) {
        for (name, value) in headers {
            if name.eq_ignore_ascii_case("set-cookie") {
                if let Some(cookie) = parse_set_cookie(value, from_url) {
                    self.set(cookie);
                }
            }
        }
    }

    /// Add/replace one cookie (an expired one deletes the match).
    pub fn set(&mut self, cookie: Cookie) {
        self.cookies.retain(|c| {
            !(c.name == cookie.name && c.domain == cookie.domain && c.path == cookie.path)
        });
        let expired = cookie
            .expires
            .map(|e| SystemTime::now() >= e)
            .unwrap_or(false);
        if !expired {
            self.cookies.push(cookie);
        }
    }

    /// The `Cookie:` header value for `url`, or `None` if no cookies match.
    pub fn header_for(&self, url: &Url) -> Option<String> {
        let mut parts = Vec::new();
        for c in &self.cookies {
            if c.matches(url) {
                parts.push(format!("{}={}", c.name, c.value));
            }
        }
        if parts.is_empty() {
            None
        } else {
            Some(parts.join("; "))
        }
    }

    /// Cookies visible to JS (`document.cookie`): name=value pairs for
    /// this origin, excluding `HttpOnly` ones.
    pub fn document_cookie(&self, url: &Url) -> String {
        let mut parts = Vec::new();
        for c in &self.cookies {
            if !c.http_only && c.matches(url) {
                parts.push(format!("{}={}", c.name, c.value));
            }
        }
        parts.join("; ")
    }

    /// `document.cookie = "name=value; path=/..."` — store one cookie
    /// from JS (no `HttpOnly` from JS, per spec).
    pub fn set_document_cookie(&mut self, value: &str, url: &Url) {
        if let Some(mut cookie) = parse_set_cookie(value, url) {
            cookie.http_only = false;
            self.set(cookie);
        }
    }

    pub fn count(&self) -> usize {
        self.cookies.len()
    }
}

/// An HTTP response: status, headers, body.
#[derive(Clone, Debug)]
pub struct FetchResponse {
    pub url: String,
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl FetchResponse {
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(n, _)| n.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn is_ok(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// The engine's HTTP client: one `ureq` agent + the shared cookie jar.
pub struct Fetcher {
    agent: ureq::Agent,
    pub jar: CookieJar,
}

impl Fetcher {
    pub fn new() -> Self {
        // PlatformVerifier = the OS trust store (Android system CAs,
        // /etc/ssl/certs, SSL_CERT_FILE) instead of only Mozilla's
        // webpki roots — a real browser trusts the platform store, and
        // sandboxes / corporate networks MITM with a local CA.
        let tls = ureq::tls::TlsConfig::builder()
            .root_certs(ureq::tls::RootCerts::PlatformVerifier)
            .build();
        let config = ureq::Agent::config_builder()
            .http_status_as_error(false)
            .timeout_global(Some(Duration::from_secs(30)))
            .tls_config(tls)
            .build();
        Fetcher {
            agent: ureq::Agent::new_with_config(config),
            jar: CookieJar::new(),
        }
    }

    /// `GET` a URL. Redirects are followed by ureq; the final URL is in
    /// `response.url`.
    pub fn get(&mut self, url: &str) -> Result<FetchResponse, String> {
        self.request("GET", url, &[], &[])
    }

    /// One request: `method` + `url`, extra headers, optional body.
    /// Cookies are sent from the jar and `Set-Cookie` is stored.
    pub fn request(
        &mut self,
        method: &str,
        url: &str,
        headers: &[(String, String)],
        body: &[u8],
    ) -> Result<FetchResponse, String> {
        let parsed = Url::parse(url).map_err(|e| format!("bad url {url}: {e}"))?;
        // ureq 3 has no generic `Agent::request(method, url)` — build an
        // `http::Request` by hand and run it through the agent.
        let method_parsed = ureq::http::Method::from_bytes(method.as_bytes())
            .map_err(|e| format!("bad method {method}: {e}"))?;
        let mut builder = ureq::http::Request::builder()
            .method(method_parsed)
            .uri(url)
            .header("User-Agent", USER_AGENT)
            .header("Accept", "*/*")
            .header("Accept-Language", "en-US,en;q=0.9");
        if let Some(cookie) = self.jar.header_for(&parsed) {
            builder = builder.header("Cookie", cookie);
        }
        for (name, value) in headers {
            builder = builder.header(name.as_str(), value.as_str());
        }
        let request = builder
            .body(body.to_vec())
            .map_err(|e| format!("bad request {url}: {e}"))?;
        let mut response = self
            .agent
            .run(request)
            .map_err(|e| format!("{method} {url}: {e}"))?;
        let status = response.status().as_u16();
        let mut resp_headers: Vec<(String, String)> = Vec::new();
        for (name, value) in response.headers() {
            resp_headers.push((
                name.to_string(),
                value.to_str().unwrap_or("").to_string(),
            ));
        }
        let final_url = response.get_uri().to_string();
        let body_bytes = response
            .body_mut()
            .read_to_vec()
            .map_err(|e| format!("read body {url}: {e}"))?;
        let final_parsed =
            Url::parse(&final_url).unwrap_or_else(|_| parsed.clone());
        self.jar.store_from_headers(&resp_headers, &final_parsed);
        Ok(FetchResponse {
            url: final_url,
            status,
            headers: resp_headers,
            body: body_bytes,
        })
    }
}

/// Split a `Cookie:` header value into (name, value) pairs.
pub fn parse_cookie_header(value: &str) -> Vec<(String, String)> {
    value
        .split(';')
        .filter_map(|p| {
            let (n, v) = p.trim().split_once('=')?;
            Some((n.trim().to_string(), v.trim().to_string()))
        })
        .collect()
}

/// Extra request headers that are useful on real sites (fetch/XHR
/// default headers). Kept here so JS and the engine agree.
pub fn default_headers_for(url: &str) -> HashMap<String, String> {
    let mut h = HashMap::new();
    h.insert("Accept".to_string(), "*/*".to_string());
    if let Ok(u) = Url::parse(url) {
        h.insert("Origin".to_string(), u.origin().ascii_serialization());
    }
    h
}
