//! Web storage for the Uniq engine: `localStorage` / `sessionStorage`
//! and the `document.cookie` view of the cookie jar.
//!
//! Storage is per-origin, in memory, and lives as long as the `Engine`
//! does (the embedder may persist it — on Android the app would write
//! it to disk). This is the same model as a browser's storage, minus
//! the disk persistence, which is an embedder concern.

use std::collections::HashMap;

/// One origin's key/value store (what the web calls a `Storage` object).
#[derive(Clone, Debug, Default)]
pub struct OriginStorage {
    map: HashMap<String, String>,
}

impl OriginStorage {
    pub fn get(&self, key: &str) -> Option<&str> {
        self.map.get(key).map(|s| s.as_str())
    }

    pub fn set(&mut self, key: &str, value: &str) {
        self.map.insert(key.to_string(), value.to_string());
    }

    pub fn remove(&mut self, key: &str) {
        self.map.remove(key);
    }

    pub fn clear(&mut self) {
        self.map.clear();
    }

    pub fn len(&self) -> usize {
        self.map.len()
    }

    pub fn key(&self, index: usize) -> Option<&str> {
        self.map.keys().nth(index).map(|s| s.as_str())
    }

    pub fn keys(&self) -> Vec<String> {
        self.map.keys().cloned().collect()
    }
}

/// All storage for one engine: `localStorage` (persists across page
/// loads in this engine) and `sessionStorage` (cleared on navigation)
/// per origin.
#[derive(Clone, Debug, Default)]
pub struct Storage {
    local: HashMap<String, OriginStorage>,
    session: HashMap<String, OriginStorage>,
}

impl Storage {
    pub fn new() -> Self {
        Storage::default()
    }

    /// Origin key for a URL: `scheme://host[:port]`.
    pub fn origin_of(url: &str) -> String {
        match url::Url::parse(url) {
            Ok(u) => u.origin().ascii_serialization(),
            Err(_) => url.to_string(),
        }
    }

    fn store_mut(&mut self, origin: &str, session: bool) -> &mut OriginStorage {
        let table = if session {
            &mut self.session
        } else {
            &mut self.local
        };
        table.entry(origin.to_string()).or_default()
    }

    fn store(&self, origin: &str, session: bool) -> Option<&OriginStorage> {
        let table = if session { &self.session } else { &self.local };
        table.get(origin)
    }

    pub fn get(&self, origin: &str, key: &str, session: bool) -> Option<String> {
        self.store(origin, session)
            .and_then(|s| s.get(key))
            .map(|s| s.to_string())
    }

    pub fn set(&mut self, origin: &str, key: &str, value: &str, session: bool) {
        self.store_mut(origin, session).set(key, value);
    }

    pub fn remove(&mut self, origin: &str, key: &str, session: bool) {
        self.store_mut(origin, session).remove(key);
    }

    pub fn clear(&mut self, origin: &str, session: bool) {
        self.store_mut(origin, session).clear();
    }

    pub fn len(&self, origin: &str, session: bool) -> usize {
        self.store(origin, session).map(|s| s.len()).unwrap_or(0)
    }

    pub fn key(&self, origin: &str, index: usize, session: bool) -> Option<String> {
        self.store(origin, session)
            .and_then(|s| s.key(index))
            .map(|s| s.to_string())
    }

    /// Drop the session storage for `origin` (navigation).
    pub fn clear_session(&mut self, origin: &str) {
        self.session.remove(origin);
    }

    /// Drop ALL session storage (top-level navigation).
    pub fn clear_all_session(&mut self) {
        self.session.clear();
    }
}
