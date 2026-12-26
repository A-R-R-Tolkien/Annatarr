//! Local caching proxy for validated TMDB poster images.
//!
//! Serves posters under `/posters/{file}` with immutable browser caching so
//! page refreshes never re-fetch external images from TMDB.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::header::{CACHE_CONTROL, CONTENT_TYPE, X_CONTENT_TYPE_OPTIONS};
use axum::http::{HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use tokio::sync::Notify;

use crate::{WebState, random_hex};

const DEFAULT_UPSTREAM_BASE: &str = "https://image.tmdb.org/t/p/w500";
const MAX_ENTRIES: usize = 512;
const MAX_TOTAL_BYTES: usize = 64 * 1024 * 1024;
const MAX_POSTER_BYTES: usize = 5 * 1024 * 1024;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(5);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_WAIT_ATTEMPTS: usize = 2;

/// Validates a TMDB poster filename and returns its canonical image MIME type.
pub(crate) fn validate_filename(file: &str) -> Option<&'static str> {
    let (name, ext) = file.rsplit_once('.')?;
    if name.is_empty()
        || name.len() > 128
        || !name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    {
        return None;
    }
    match ext {
        "jpg" | "jpeg" => Some("image/jpeg"),
        "png" => Some("image/png"),
        "webp" => Some("image/webp"),
        _ => None,
    }
}

/// Validates a nested relative image path (such as TVmaze or TVDB artwork paths)
/// and returns its canonical image MIME type.
pub(crate) fn validate_nested_path(path: &str) -> Option<&'static str> {
    if path.is_empty()
        || path.len() > 240
        || path.starts_with('/')
        || path.contains("..")
        || path.contains("//")
    {
        return None;
    }
    let mut parts = path.split('/').peekable();
    while let Some(part) = parts.next() {
        if parts.peek().is_none() {
            return validate_filename(part);
        }
        if part.is_empty()
            || !part
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
        {
            return None;
        }
    }
    None
}

/// Validates a TVmaze image path (relative to `https://static.tvmaze.com/uploads/images/`)
/// and returns its canonical image MIME type.
pub(crate) fn validate_tvmaze_path(path: &str) -> Option<&'static str> {
    if path.len() > 160 {
        return None;
    }
    validate_nested_path(path)
}

#[derive(Debug)]
pub(crate) enum PosterError {
    Http(reqwest::Error),
    UpstreamStatus(reqwest::StatusCode),
    TooLarge,
}

impl std::fmt::Display for PosterError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(err) => write!(f, "poster fetch failed: {err}"),
            Self::UpstreamStatus(status) => write!(f, "poster upstream returned {status}"),
            Self::TooLarge => write!(f, "poster exceeded {MAX_POSTER_BYTES} byte limit"),
        }
    }
}

impl std::error::Error for PosterError {}

struct CacheEntry {
    bytes: Bytes,
    last_used: Instant,
}

struct MemCache {
    entries: HashMap<String, CacheEntry>,
    total_bytes: usize,
}

impl MemCache {
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
            total_bytes: 0,
        }
    }

    fn get(&mut self, key: &str) -> Option<Bytes> {
        let entry = self.entries.get_mut(key)?;
        entry.last_used = Instant::now();
        Some(entry.bytes.clone())
    }

    fn insert(&mut self, key: String, bytes: Bytes) {
        let size = bytes.len();
        if size > MAX_TOTAL_BYTES {
            return;
        }
        if let Some(prev) = self.entries.remove(&key) {
            self.total_bytes = self.total_bytes.saturating_sub(prev.bytes.len());
        }
        while !self.entries.is_empty()
            && (self.entries.len() >= MAX_ENTRIES || self.total_bytes + size > MAX_TOTAL_BYTES)
        {
            let Some(oldest_key) = self
                .entries
                .iter()
                .min_by_key(|(_, entry)| entry.last_used)
                .map(|(k, _)| k.clone())
            else {
                break;
            };
            if let Some(evicted) = self.entries.remove(&oldest_key) {
                self.total_bytes = self.total_bytes.saturating_sub(evicted.bytes.len());
            }
        }
        self.total_bytes += size;
        self.entries.insert(
            key,
            CacheEntry {
                bytes,
                last_used: Instant::now(),
            },
        );
    }
}

struct InflightGuard<'a> {
    inflight: &'a Mutex<HashMap<String, Arc<Notify>>>,
    key: String,
    notify: Arc<Notify>,
}

impl Drop for InflightGuard<'_> {
    fn drop(&mut self) {
        if let Ok(mut map) = self.inflight.lock()
            && map
                .get(&self.key)
                .is_some_and(|existing| Arc::ptr_eq(existing, &self.notify))
        {
            map.remove(&self.key);
        }
        self.notify.notify_waiters();
    }
}

pub(crate) struct PosterCache {
    http: reqwest::Client,
    upstream_base: String,
    disk_dir: Option<PathBuf>,
    mem: Mutex<MemCache>,
    inflight: Mutex<HashMap<String, Arc<Notify>>>,
}

impl PosterCache {
    pub(crate) fn new(disk_dir: Option<PathBuf>) -> Self {
        Self::with_base(DEFAULT_UPSTREAM_BASE.to_owned(), disk_dir)
    }

    pub(crate) fn backdrops(disk_dir: Option<PathBuf>) -> Self {
        Self::with_base("https://image.tmdb.org/t/p/w1280".to_owned(), disk_dir)
    }

    pub(crate) fn tvmaze(disk_dir: Option<PathBuf>) -> Self {
        Self::with_base("https://static.tvmaze.com/uploads/images".to_owned(), disk_dir)
    }

    pub(crate) fn tvdb(disk_dir: Option<PathBuf>) -> Self {
        Self::with_base("https://artworks.thetvdb.com".to_owned(), disk_dir)
    }

    #[cfg(test)]
    pub(crate) fn with_upstream(upstream_base: String, disk_dir: Option<PathBuf>) -> Self {
        Self::with_base(upstream_base, disk_dir)
    }

    fn with_base(upstream_base: String, disk_dir: Option<PathBuf>) -> Self {
        let http = reqwest::Client::builder()
            .connect_timeout(CONNECT_TIMEOUT)
            .timeout(REQUEST_TIMEOUT)
            .user_agent("annatarr-web")
            .build()
            .expect("building reqwest client for poster proxy");
        Self {
            http,
            upstream_base,
            disk_dir,
            mem: Mutex::new(MemCache::new()),
            inflight: Mutex::new(HashMap::new()),
        }
    }

    fn mem_get(&self, file: &str) -> Option<Bytes> {
        self.mem.lock().ok()?.get(file)
    }

    fn mem_insert(&self, file: &str, bytes: Bytes) {
        if let Ok(mut cache) = self.mem.lock() {
            cache.insert(file.to_owned(), bytes);
        }
    }

    pub(crate) async fn get(&self, file: &str) -> Result<Option<Bytes>, PosterError> {
        self.get_path(file, file).await
    }

    pub(crate) async fn get_path(
        &self,
        upstream_path: &str,
        cache_key: &str,
    ) -> Result<Option<Bytes>, PosterError> {
        let mut waited = 0;
        let _guard = loop {
            if let Some(bytes) = self.mem_get(cache_key) {
                return Ok(Some(bytes));
            }
            if let Some(dir) = &self.disk_dir
                && let Ok(vec) = tokio::fs::read(dir.join(cache_key)).await
                && vec.len() <= MAX_POSTER_BYTES
            {
                let bytes = Bytes::from(vec);
                self.mem_insert(cache_key, bytes.clone());
                return Ok(Some(bytes));
            }
            let wait_for = {
                let mut map = match self.inflight.lock() {
                    Ok(m) => m,
                    Err(e) => e.into_inner(),
                };
                if let Some(notify) = map.get(cache_key) {
                    if waited < MAX_WAIT_ATTEMPTS {
                        Some(notify.clone().notified_owned())
                    } else {
                        // Leader repeatedly failed; bypass waiting and attempt fetch directly.
                        break None;
                    }
                } else {
                    let notify = Arc::new(Notify::new());
                    map.insert(cache_key.to_owned(), notify.clone());
                    break Some(InflightGuard {
                        inflight: &self.inflight,
                        key: cache_key.to_owned(),
                        notify,
                    });
                }
            };
            if let Some(notified) = wait_for {
                waited += 1;
                notified.await;
            }
        };

        // Re-check memory cache after acquiring leadership in case another task just populated it.
        if let Some(bytes) = self.mem_get(cache_key) {
            return Ok(Some(bytes));
        }

        let url = format!("{}/{}", self.upstream_base.trim_end_matches('/'), upstream_path);
        let mut resp = self.http.get(&url).send().await.map_err(PosterError::Http)?;
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Ok(None);
        }
        if !resp.status().is_success() {
            return Err(PosterError::UpstreamStatus(resp.status()));
        }
        if resp
            .content_length()
            .is_some_and(|n| n > MAX_POSTER_BYTES as u64)
        {
            return Err(PosterError::TooLarge);
        }

        let mut buf = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(PosterError::Http)? {
            if buf.len().saturating_add(chunk.len()) > MAX_POSTER_BYTES {
                return Err(PosterError::TooLarge);
            }
            buf.extend_from_slice(&chunk);
        }

        let bytes = Bytes::from(buf);
        self.mem_insert(cache_key, bytes.clone());

        if let Some(dir) = &self.disk_dir {
            self.write_disk(dir, cache_key, &bytes).await;
        }

        Ok(Some(bytes))
    }

    async fn write_disk(&self, dir: &std::path::Path, file: &str, bytes: &[u8]) {
        if let Err(err) = tokio::fs::create_dir_all(dir).await {
            tracing::warn!(dir = %dir.display(), error = %err, "failed to create poster cache directory");
            return;
        }
        let tmp_path = dir.join(format!(".{file}.{}.tmp", random_hex(8)));
        let final_path = dir.join(file);
        if let Err(err) = tokio::fs::write(&tmp_path, bytes).await {
            tracing::warn!(path = %tmp_path.display(), error = %err, "failed to write temp poster cache file");
            return;
        }
        if let Err(err) = tokio::fs::rename(&tmp_path, &final_path).await {
            let _ = tokio::fs::remove_file(&tmp_path).await;
            tracing::warn!(path = %final_path.display(), error = %err, "failed to move poster cache file into place");
        }
    }
}

pub(super) async fn serve<const BACKDROP: bool>(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(file): Path<String>,
) -> Response {
    if state.validate_session(&headers).is_none() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(content_type) = validate_filename(&file) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let cache = if BACKDROP { &state.backdrops } else { &state.posters };
    match cache.get(&file).await {
        Ok(Some(bytes)) => (
            StatusCode::OK,
            [
                (CONTENT_TYPE, content_type),
                (CACHE_CONTROL, "private, max-age=31536000, immutable"),
                (X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            bytes,
        )
            .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(err) => {
            tracing::warn!(file = %file, error = %err, "failed to proxy poster");
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

pub(super) async fn serve_tvmaze(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(path): Path<String>,
) -> Response {
    if state.validate_session(&headers).is_none() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(content_type) = validate_tvmaze_path(&path) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let cache_key = path.replace('/', "_");
    match state.tvmaze_posters.get_path(&path, &cache_key).await {
        Ok(Some(bytes)) => (
            StatusCode::OK,
            [
                (CONTENT_TYPE, content_type),
                (CACHE_CONTROL, "private, max-age=31536000, immutable"),
                (X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            bytes,
        )
            .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(err) => {
            tracing::warn!(path = %path, error = %err, "failed to proxy tvmaze poster");
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

pub(super) async fn serve_tvdb(
    State(state): State<WebState>,
    headers: HeaderMap,
    Path(path): Path<String>,
) -> Response {
    if state.validate_session(&headers).is_none() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let Some(content_type) = validate_nested_path(&path) else {
        return StatusCode::BAD_REQUEST.into_response();
    };
    let cache_key = path.replace('/', "_");
    match state.tvdb_posters.get_path(&path, &cache_key).await {
        Ok(Some(bytes)) => (
            StatusCode::OK,
            [
                (CONTENT_TYPE, content_type),
                (CACHE_CONTROL, "private, max-age=31536000, immutable"),
                (X_CONTENT_TYPE_OPTIONS, "nosniff"),
            ],
            bytes,
        )
            .into_response(),
        Ok(None) => StatusCode::NOT_FOUND.into_response(),
        Err(err) => {
            tracing::warn!(path = %path, error = %err, "failed to proxy tvdb poster");
            StatusCode::BAD_GATEWAY.into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Router;
    use axum::routing::get;
    use std::sync::atomic::{AtomicUsize, Ordering};

    async fn mock_upstream(
        body: Vec<u8>,
        delay: Duration,
    ) -> (String, Arc<AtomicUsize>, tokio::task::JoinHandle<()>) {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_clone = Arc::clone(&hits);
        let app = Router::new().route(
            "/{file}",
            get(move |Path(file): Path<String>| {
                let hits = Arc::clone(&hits_clone);
                let body = body.clone();
                async move {
                    hits.fetch_add(1, Ordering::SeqCst);
                    if !delay.is_zero() {
                        tokio::time::sleep(delay).await;
                    }
                    if file == "missing.jpg" {
                        return StatusCode::NOT_FOUND.into_response();
                    }
                    (StatusCode::OK, [(CONTENT_TYPE, "image/jpeg")], body).into_response()
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind");
        let addr = listener.local_addr().expect("addr");
        let handle = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        (format!("http://{addr}"), hits, handle)
    }

    #[test]
    fn validate_filename_accepts_only_safe_images() {
        assert_eq!(validate_filename("abc.jpg"), Some("image/jpeg"));
        assert_eq!(validate_filename("a_b-1.jpeg"), Some("image/jpeg"));
        assert_eq!(validate_filename("poster.png"), Some("image/png"));
        assert_eq!(validate_filename("poster.webp"), Some("image/webp"));
        for bad in ["bad.svg", "../a.jpg", "a.jpg?x", "a/b.jpg", ".jpg", ""] {
            assert!(validate_filename(bad).is_none(), "should reject {bad:?}");
        }
        let too_long = format!("{}.jpg", "a".repeat(129));
        assert!(validate_filename(&too_long).is_none());
        assert_eq!(
            validate_nested_path("banners/v4/series/76290/posters/61f2a1.jpg"),
            Some("image/jpeg")
        );
        for bad in ["../a.jpg", "/banners/a.jpg", "banners//a.jpg", "banners/a.svg"] {
            assert!(validate_nested_path(bad).is_none(), "should reject {bad:?}");
        }
    }

    #[tokio::test]
    async fn mem_disk_coalesce_and_not_found() {
        let payload = b"jpeg-bytes-123".to_vec();
        let (base, hits, server) = mock_upstream(payload.clone(), Duration::from_millis(40)).await;
        let dir = tempfile::tempdir().expect("tempdir");

        // Concurrent uncached requests coalesce into one upstream request.
        let cache = Arc::new(PosterCache::with_upstream(
            base.clone(),
            Some(dir.path().to_path_buf()),
        ));
        let mut tasks = Vec::new();
        for _ in 0..5 {
            let c = Arc::clone(&cache);
            tasks.push(tokio::spawn(async move { c.get("abc.jpg").await }));
        }
        for t in tasks {
            let res = t.await.expect("join").expect("ok").expect("some");
            assert_eq!(res.as_ref(), payload.as_slice());
        }
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Second request hits memory cache.
        let res = cache.get("abc.jpg").await.expect("ok").expect("some");
        assert_eq!(res.as_ref(), payload.as_slice());
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // New cache sharing the same disk dir serves from disk with 0 upstream requests.
        let fresh = PosterCache::with_upstream(base.clone(), Some(dir.path().to_path_buf()));
        let res = fresh.get("abc.jpg").await.expect("ok").expect("some");
        assert_eq!(res.as_ref(), payload.as_slice());
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        // Upstream 404 returns Ok(None).
        let missing = cache.get("missing.jpg").await.expect("ok");
        assert!(missing.is_none());
        assert_eq!(hits.load(Ordering::SeqCst), 2);

        server.abort();
    }
}
