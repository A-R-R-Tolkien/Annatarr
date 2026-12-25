//! Safe outbound HTTP fetcher — the single IO choke point for all external requests.
//!
//! No other module in `annatarr-core` uses `reqwest` directly. All feed polls,
//! `.torrent`/`.nzb` payload downloads, sans-IO plugin enrichment requests, and
//! local download-client HTTP calls go through this module.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use async_trait::async_trait;
use reqwest::header::{AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, LOCATION};
use reqwest::redirect::Policy;
use tokio::sync::Mutex as AsyncMutex;
use url::{Host, Url};

use crate::db::Database;
use crate::plugin::{
    CredentialAttachment, EffectivePolicy, FetchError, HttpMethod, HttpRequest, HttpResponse,
    MAX_POST_BODY_BYTES,
};
use crate::secrets::{Redactor, SecretString};

const MAX_REDIRECTS: usize = 5;
const DEFAULT_FEED_MAX_BYTES: usize = 5 * 1024 * 1024;
const DEFAULT_PAYLOAD_MAX_BYTES: usize = 10 * 1024 * 1024;
const DEFAULT_CACHE_TTL: Duration = Duration::from_secs(300);
const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

/// Result of fetching or passing through a release download link.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GrabPayload {
    /// Magnet URI passed straight through to a torrent client.
    Magnet(String),
    /// Verified `.torrent` bencoded payload bytes.
    Torrent {
        /// Original redacted filename/label.
        filename: String,
        /// Raw `.torrent` file bytes.
        bytes: Vec<u8>,
    },
    /// Verified `.nzb` XML payload bytes.
    Nzb {
        /// Original redacted filename/label.
        filename: String,
        /// Raw `.nzb` XML bytes.
        bytes: Vec<u8>,
    },
}

/// Internal DNS resolution hook (overridden only in unit tests).
#[async_trait]
trait DnsResolver: Send + Sync {
    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>>;
}

struct SystemDnsResolver;

#[async_trait]
impl DnsResolver for SystemDnsResolver {
    async fn resolve(&self, host: &str, port: u16) -> Result<Vec<SocketAddr>> {
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host, port))
            .await
            .with_context(|| format!("DNS lookup failed for '{host}:{port}'"))?
            .collect();
        Ok(addrs)
    }
}

/// Raw HTTP wire response before size/policy processing.
struct RawHttpResponse {
    status: u16,
    location: Option<String>,
    content_length: Option<u64>,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// Internal HTTP transport hook (overridden only in unit tests).
#[async_trait]
trait HttpTransport: Send + Sync {
    async fn request_pinned(
        &self,
        method: reqwest::Method,
        url: &Url,
        pinned_addrs: &[SocketAddr],
        headers: &HeaderMap,
        body: Option<&[u8]>,
        max_bytes: usize,
        timeout: Duration,
    ) -> std::result::Result<RawHttpResponse, FetchError>;
}

const DEFAULT_USER_AGENT: &str = concat!("Annatarr/", env!("CARGO_PKG_VERSION"));

struct ReqwestTransport;

#[async_trait]
impl HttpTransport for ReqwestTransport {
    async fn request_pinned(
        &self,
        method: reqwest::Method,
        url: &Url,
        pinned_addrs: &[SocketAddr],
        headers: &HeaderMap,
        body: Option<&[u8]>,
        max_bytes: usize,
        timeout: Duration,
    ) -> std::result::Result<RawHttpResponse, FetchError> {
        let host = url.host_str().ok_or(FetchError::Blocked)?;
        let client = reqwest::Client::builder()
            .user_agent(DEFAULT_USER_AGENT)
            .redirect(Policy::none())
            .timeout(timeout)
            .resolve_to_addrs(host, pinned_addrs)
            .build()
            .map_err(|_| FetchError::Network)?;

        let mut req_builder = client
            .request(method, url.as_str())
            .headers(headers.clone());
        if let Some(payload) = body {
            req_builder = req_builder.body(payload.to_vec());
        }
        let mut resp = req_builder
            .send()
            .await
            .map_err(|err| {
                if err.is_timeout() {
                    FetchError::Timeout
                } else {
                    FetchError::Network
                }
            })?;

        let status = resp.status().as_u16();
        let location = resp
            .headers()
            .get(LOCATION)
            .and_then(|v| v.to_str().ok())
            .map(|s| s.to_owned());
        let headers = resp
            .headers()
            .iter()
            .take(64)
            .filter_map(|(k, v)| {
                v.to_str()
                    .ok()
                    .map(|val| (k.as_str().to_ascii_lowercase(), val.to_owned()))
            })
            .collect();
        let content_length = resp.content_length();
        if let Some(len) = content_length
            && len as usize > max_bytes
        {
            return Err(FetchError::TooLarge);
        }

        let mut body = Vec::new();
        while let Some(chunk) = resp.chunk().await.map_err(|err| {
            if err.is_timeout() {
                FetchError::Timeout
            } else {
                FetchError::Network
            }
        })? {
            if body.len().saturating_add(chunk.len()) > max_bytes {
                return Err(FetchError::TooLarge);
            }
            body.extend_from_slice(&chunk);
        }

        Ok(RawHttpResponse {
            status,
            location,
            content_length,
            headers,
            body,
        })
    }
}

#[derive(Clone)]
struct CachedEntry {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    expires_at: Instant,
}

struct TokenBucket {
    tokens: f64,
    capacity: f64,
    refill_per_sec: f64,
    last_refill: Instant,
}

impl TokenBucket {
    fn new(capacity: f64, refill_per_sec: f64) -> Self {
        Self {
            tokens: capacity,
            capacity,
            refill_per_sec,
            last_refill: Instant::now(),
        }
    }

    fn take_or_wait(&mut self) -> Duration {
        let now = Instant::now();
        let elapsed = now.duration_since(self.last_refill).as_secs_f64();
        self.tokens = (self.tokens + elapsed * self.refill_per_sec).min(self.capacity);
        self.last_refill = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            Duration::ZERO
        } else {
            let needed = (1.0 - self.tokens) / self.refill_per_sec;
            self.tokens = 0.0;
            Duration::from_secs_f64(needed)
        }
    }
}

/// Safe HTTP fetcher enforcing SSRF guards, allowlists, rate limits, caching,
/// credential attachment/redaction, and SQLite audit logging.
pub struct SafeHttpFetcher {
    db: Database,
    redactor: Arc<Mutex<Redactor>>,
    resolver: Arc<dyn DnsResolver>,
    transport: Arc<dyn HttpTransport>,
    cache: AsyncMutex<HashMap<(String, Option<String>), CachedEntry>>,
    buckets: AsyncMutex<HashMap<String, TokenBucket>>,
    cache_ttl: Duration,
    request_timeout: Duration,
    retry_base_delay: Duration,
}

impl SafeHttpFetcher {
    /// Creates a production [`SafeHttpFetcher`] backed by system DNS and pinned `reqwest`.
    pub fn new(db: Database, redactor: Redactor) -> Self {
        Self {
            db,
            redactor: Arc::new(Mutex::new(redactor)),
            resolver: Arc::new(SystemDnsResolver),
            transport: Arc::new(ReqwestTransport),
            cache: AsyncMutex::new(HashMap::new()),
            buckets: AsyncMutex::new(HashMap::new()),
            cache_ttl: DEFAULT_CACHE_TTL,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            retry_base_delay: Duration::from_millis(150),
        }
    }

    /// Registers an additional secret in the fetcher's log/audit redactor.
    pub fn register_secret(&self, secret: &SecretString) {
        if let Ok(mut guard) = self.redactor.lock() {
            guard.register(secret);
        }
    }

    /// Redacts sensitive query params and registered secrets from a URL string.
    pub fn redact_url(&self, url: &str) -> String {
        self.redactor
            .lock()
            .map(|r| r.redact_url(url))
            .unwrap_or_else(|_| url.to_owned())
    }

    /// Redacts registered secrets from an arbitrary string.
    pub fn redact_str(&self, input: &str) -> String {
        self.redactor
            .lock()
            .map(|r| r.redact_str(input))
            .unwrap_or_else(|_| input.to_owned())
    }

    /// Executes a batch of plugin enrichment requests under `policy`.
    pub async fn execute_all(
        &self,
        policy: &EffectivePolicy,
        requests: Vec<HttpRequest>,
    ) -> Vec<HttpResponse> {
        let mut out = Vec::with_capacity(requests.len());
        for req in requests.into_iter().take(policy.max_requests_per_step) {
            let resp = self.execute_plugin_request(policy, req, true).await;
            out.push(resp);
        }
        out
    }

    /// Fetches an external HTTPS RSS/Atom/Torznab feed body safely.
    pub async fn fetch_feed(&self, source_name: &str, raw_url: &str) -> Result<Vec<u8>> {
        let url = Url::parse(raw_url).with_context(|| format!("invalid feed URL '{raw_url}'"))?;
        let resp = self
            .execute_checked_get(
                source_name,
                url,
                None,
                HeaderMap::new(),
                None,
                DEFAULT_FEED_MAX_BYTES,
                false,
            )
            .await;

        if let Some(err) = resp.error {
            bail!(
                "feed fetch for '{source_name}' failed ({:?}) for {}",
                err,
                self.redact_url(raw_url)
            );
        }
        if resp.status >= 400 {
            bail!(
                "feed fetch for '{source_name}' returned HTTP {} for {}",
                resp.status,
                self.redact_url(raw_url)
            );
        }
        tracing::debug!(
            source = %source_name,
            url = %self.redact_url(raw_url),
            status = resp.status,
            bytes = resp.body.len(),
            "fetched feed"
        );
        Ok(resp.body)
    }

    /// Resolves a release download link: passes `magnet:` URIs through directly,
    /// or fetches and sniffs `.torrent` / `.nzb` files over HTTPS with SSRF protection.
    pub async fn fetch_payload(&self, source_name: &str, link: &str) -> Result<GrabPayload> {
        if link.starts_with("magnet:") {
            tracing::debug!(
                source = %source_name,
                url = %self.redact_url(link),
                kind = "magnet",
                "using magnet release link"
            );
            return Ok(GrabPayload::Magnet(link.to_owned()));
        }

        let url = Url::parse(link)
            .with_context(|| format!("invalid release link '{}'", self.redact_url(link)))?;
        let resp = self
            .execute_checked_get(
                source_name,
                url,
                None,
                HeaderMap::new(),
                None,
                DEFAULT_PAYLOAD_MAX_BYTES,
                false,
            )
            .await;

        if let Some(err) = resp.error {
            bail!(
                "payload fetch failed ({:?}) for {}",
                err,
                self.redact_url(link)
            );
        }
        if resp.status >= 400 {
            bail!(
                "payload fetch returned HTTP {} for {}",
                resp.status,
                self.redact_url(link)
            );
        }

        let payload = sniff_payload_bytes(link, resp.body)?;
        let kind = match &payload {
            GrabPayload::Magnet(_) => "magnet",
            GrabPayload::Torrent { .. } => "torrent",
            GrabPayload::Nzb { .. } => "nzb",
        };
        tracing::debug!(
            source = %source_name,
            url = %self.redact_url(link),
            kind,
            "fetched and sniffed grab payload"
        );
        Ok(payload)
    }

    /// Check the supplied TMDB credential without reusing cached responses.
    pub(crate) async fn test_tmdb(&self, credential: crate::plugin::EffectiveCredential) -> u16 {
        let policy = EffectivePolicy {
            plugin_name: "metadata".into(),
            allow_hosts: [crate::metadata::HOST.to_owned()].into(),
            credentials: [("tmdb".to_owned(), credential)].into(),
            max_response_bytes: 16384,
            ..Default::default()
        };
        let req = HttpRequest {
            id: 1,
            method: HttpMethod::Get,
            url: "https://api.themoviedb.org/3/authentication".into(),
            headers: vec![],
            body: None,
            credential: Some("tmdb".into()),
            extra_credentials: vec![],
            session_bearer: None,
            cookies: vec![],
        };
        let response = self.execute_plugin_request(&policy, req, false).await;
        if response.status == 200
            && !serde_json::from_slice::<serde_json::Value>(&response.body)
                .is_ok_and(|v| v["success"] == true)
        {
            return 0;
        }
        response.status
    }

    async fn execute_plugin_request(
        &self,
        policy: &EffectivePolicy,
        req: HttpRequest,
        mut use_cache: bool,
    ) -> HttpResponse {
        let redacted_req_url = self.redact_url(&req.url);
        let parsed_url = match Url::parse(&req.url) {
            Ok(u) => u,
            Err(_) => {
                tracing::warn!(
                    plugin = %policy.plugin_name,
                    url = %redacted_req_url,
                    reason = "invalid URL",
                    "blocked plugin HTTP request"
                );
                return HttpResponse {
                    id: req.id,
                    status: 0,
                    headers: vec![],
                    body: Vec::new(),
                    error: Some(FetchError::Blocked),
                };
            }
        };

        let plugin_name = policy.plugin_name.clone();
        let blocked = move |reason: &'static str| {
            tracing::warn!(
                plugin = %plugin_name,
                url = %redacted_req_url,
                reason,
                "blocked plugin HTTP request"
            );
            HttpResponse {
                id: req.id,
                status: 0,
                headers: vec![],
                body: vec![],
                error: Some(FetchError::Blocked),
            }
        };
        // Enforce method/body limits and disable caching for POST requests.
        match req.method {
            HttpMethod::Get if req.body.is_some() => {
                return blocked("request body not allowed on GET");
            }
            HttpMethod::Post => {
                if req
                    .body
                    .as_ref()
                    .is_some_and(|b| b.len() > MAX_POST_BODY_BYTES)
                {
                    return blocked("POST request body exceeds size limit");
                }
                use_cache = false;
            }
            HttpMethod::Get => {}
        }

        let mut req = req;
        let host = parsed_url.host_str();
        let scoped;
        let (policy, parsed_url) = if host == Some(crate::metadata::PROXY) {
            let Some(base) = &policy.proxy_url else {
                return blocked("proxy not configured");
            };
            if req.credential.is_some() || !parsed_url.path().starts_with("/v1/") {
                return blocked("invalid proxy request");
            }
            let Ok(mut target) = base.join(&parsed_url.path()[1..]) else {
                return blocked("invalid proxy target URL");
            };
            target.set_query(parsed_url.query());
            if target.origin() != base.origin() || !target.path().starts_with(base.path()) {
                return blocked("proxy target outside configured base path");
            }
            scoped = EffectivePolicy {
                allow_hosts: [base.host_str().unwrap().to_owned()].into(),
                ..policy.clone()
            };
            if scoped.credentials.contains_key("proxy") {
                req.credential = Some("proxy".into());
            }
            use_cache = false;
            (&scoped, target)
        } else {
            if req.credential.as_deref() == Some("proxy")
                || (req.credential.as_deref() == Some("tmdb")
                    && (host != Some(crate::metadata::HOST) || parsed_url.port().is_some()))
            {
                return blocked("credential scope violation");
            }
            (policy, parsed_url)
        };
        if parsed_url.scheme() != "https"
            || !policy
                .allow_hosts
                .contains(parsed_url.host_str().unwrap_or(""))
        {
            return blocked("disallowed scheme or host");
        }
        // Header hygiene: reject forbidden auth/proxy/cookie headers from plugins.
        let mut header_map = HeaderMap::new();
        for (name, value) in &req.headers {
            if is_forbidden_plugin_header(name) {
                tracing::warn!(
                    plugin = %policy.plugin_name,
                    header = %name,
                    "blocked forbidden plugin header"
                );
                return HttpResponse {
                    id: req.id,
                    status: 0,
                    headers: vec![],
                    body: Vec::new(),
                    error: Some(FetchError::Blocked),
                };
            }
            let Ok(hname) = HeaderName::from_bytes(name.as_bytes()) else {
                tracing::warn!(
                    plugin = %policy.plugin_name,
                    header = %name,
                    reason = "invalid header name",
                    "blocked plugin HTTP request"
                );
                return HttpResponse {
                    id: req.id,
                    status: 0,
                    headers: vec![],
                    body: Vec::new(),
                    error: Some(FetchError::Blocked),
                };
            };
            let Ok(hval) = HeaderValue::from_str(value) else {
                tracing::warn!(
                    plugin = %policy.plugin_name,
                    header = %name,
                    reason = "invalid header value",
                    "blocked plugin HTTP request"
                );
                return HttpResponse {
                    id: req.id,
                    status: 0,
                    headers: vec![],
                    body: Vec::new(),
                    error: Some(FetchError::Blocked),
                };
            };
            header_map.insert(hname, hval);
        }

        let mut final_url = parsed_url;
        let mut req_body = req.body;
        let mut cred_names: Vec<String> = Vec::new();
        if let Some(primary) = &req.credential {
            cred_names.push(primary.clone());
        }
        for extra in &req.extra_credentials {
            if !cred_names.contains(extra) {
                cred_names.push(extra.clone());
            }
        }
        if cred_names.len() > 8 {
            return blocked("too many credentials on request");
        }

        let mut auth_marker: Option<String> = req.credential.clone();
        for cred_name in &cred_names {
            if (cred_name == "proxy"
                && !policy.allow_hosts.contains(crate::metadata::PROXY)
                && final_url.host_str() != policy.proxy_url.as_ref().and_then(|u| u.host_str()))
                || (cred_name == "tmdb"
                    && (final_url.host_str() != Some(crate::metadata::HOST)
                        || final_url.port().is_some()))
            {
                return blocked("credential scope violation");
            }
            let Some(cred) = policy.credentials.get(cred_name) else {
                tracing::warn!(
                    plugin = %policy.plugin_name,
                    credential = %cred_name,
                    "blocked ungranted credential request"
                );
                return HttpResponse {
                    id: req.id,
                    status: 0,
                    headers: vec![],
                    body: Vec::new(),
                    error: Some(FetchError::Blocked),
                };
            };
            if auth_marker.is_none() {
                auth_marker = Some(cred_name.clone());
            }
            self.register_secret(&cred.secret);
            match &cred.attach {
                CredentialAttachment::Bearer => {
                    let val = format!("Bearer {}", cred.secret.expose());
                    if let Ok(hv) = HeaderValue::from_str(&val) {
                        header_map.insert(AUTHORIZATION, hv);
                    } else {
                        return HttpResponse {
                            id: req.id,
                            status: 0,
                            headers: vec![],
                            body: Vec::new(),
                            error: Some(FetchError::Blocked),
                        };
                    }
                }
                CredentialAttachment::QueryParam(param) => {
                    // Never retain URLs containing credentials in the cache.
                    use_cache = false;
                    final_url
                        .query_pairs_mut()
                        .append_pair(param, cred.secret.expose());
                }
                CredentialAttachment::Header(hname) => {
                    if let (Ok(hn), Ok(hv)) = (
                        HeaderName::from_bytes(hname.as_bytes()),
                        HeaderValue::from_str(cred.secret.expose()),
                    ) {
                        header_map.insert(hn, hv);
                    } else {
                        return HttpResponse {
                            id: req.id,
                            status: 0,
                            headers: vec![],
                            body: Vec::new(),
                            error: Some(FetchError::Blocked),
                        };
                    }
                }
                CredentialAttachment::JsonField(key) => {
                    if req.method != HttpMethod::Post {
                        return blocked("json-field credential requires POST");
                    }
                    use_cache = false;
                    let mut obj = match req_body.take() {
                        None => serde_json::Map::new(),
                        Some(bytes) if bytes.is_empty() => serde_json::Map::new(),
                        Some(bytes) => {
                            let Ok(serde_json::Value::Object(map)) =
                                serde_json::from_slice::<serde_json::Value>(&bytes)
                            else {
                                return blocked("json-field credential requires JSON object body");
                            };
                            map
                        }
                    };
                    obj.insert(
                        key.clone(),
                        serde_json::Value::String(cred.secret.expose().to_owned()),
                    );
                    let Ok(encoded) = serde_json::to_vec(&obj) else {
                        return blocked("failed to encode JSON body with credential");
                    };
                    if encoded.len() > MAX_POST_BODY_BYTES {
                        return blocked("POST body with credential exceeds size limit");
                    }
                    req_body = Some(encoded);
                }
                CredentialAttachment::FormField(key) => {
                    if req.method != HttpMethod::Post {
                        return blocked("form-field credential requires POST");
                    }
                    use_cache = false;
                    let existing = req_body.take().unwrap_or_default();
                    let Ok(mut form_str) = String::from_utf8(existing) else {
                        return blocked("form-field credential requires UTF-8 body");
                    };
                    let mut serializer = url::form_urlencoded::Serializer::new(String::new());
                    serializer.append_pair(key, cred.secret.expose());
                    let pair = serializer.finish();
                    if !form_str.is_empty() && !form_str.ends_with('&') {
                        form_str.push('&');
                    }
                    form_str.push_str(&pair);
                    let encoded = form_str.into_bytes();
                    if encoded.len() > MAX_POST_BODY_BYTES {
                        return blocked("POST body with credential exceeds size limit");
                    }
                    req_body = Some(encoded);
                }
            }
        }

        if let Some(tok) = &req.session_bearer {
            if tok.is_empty() || tok.len() > 4096 || tok.contains('\r') || tok.contains('\n') {
                return blocked("invalid session bearer token");
            }
            use_cache = false;
            auth_marker.get_or_insert_with(|| "session-bearer".into());
            self.register_secret(&SecretString::new(tok.clone()));
            let val = format!("Bearer {tok}");
            let Ok(hv) = HeaderValue::from_str(&val) else {
                return blocked("invalid session bearer header value");
            };
            header_map.insert(AUTHORIZATION, hv);
        }

        if !req.cookies.is_empty() {
            if req.cookies.len() > 32 {
                return blocked("too many cookies on request");
            }
            use_cache = false;
            auth_marker.get_or_insert_with(|| "cookies".into());
            let mut pairs = Vec::with_capacity(req.cookies.len());
            for (k, v) in &req.cookies {
                if k.is_empty()
                    || k.len() > 256
                    || v.len() > 4096
                    || k.contains('\r')
                    || k.contains('\n')
                    || k.contains(';')
                    || k.contains('=')
                    || v.contains('\r')
                    || v.contains('\n')
                    || v.contains(';')
                {
                    return blocked("invalid cookie name or value");
                }
                pairs.push(format!("{k}={v}"));
            }
            let cookie_val = pairs.join("; ");
            let Ok(hv) = HeaderValue::from_str(&cookie_val) else {
                return blocked("invalid cookie header value");
            };
            header_map.insert(reqwest::header::COOKIE, hv);
        }

        let mut resp = self
            .execute_checked_request(
                &policy.plugin_name,
                req.method,
                final_url,
                Some(policy),
                header_map,
                req_body,
                auth_marker,
                policy.max_response_bytes,
                use_cache,
            )
            .await;
        resp.id = req.id;
        resp
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_checked_get(
        &self,
        actor: &str,
        initial_url: Url,
        policy: Option<&EffectivePolicy>,
        headers: HeaderMap,
        credential_name: Option<String>,
        max_bytes: usize,
        use_cache: bool,
    ) -> HttpResponse {
        self.execute_checked_request(
            actor,
            HttpMethod::Get,
            initial_url,
            policy,
            headers,
            None,
            credential_name,
            max_bytes,
            use_cache,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn execute_checked_request(
        &self,
        actor: &str,
        mut method: HttpMethod,
        initial_url: Url,
        policy: Option<&EffectivePolicy>,
        headers: HeaderMap,
        mut body: Option<Vec<u8>>,
        credential_name: Option<String>,
        max_bytes: usize,
        mut use_cache: bool,
    ) -> HttpResponse {
        if method == HttpMethod::Post {
            use_cache = false;
        }
        let cache_key = (initial_url.to_string(), credential_name.clone());
        let redacted_initial = self.redact_url(initial_url.as_str());

        if use_cache {
            let mut cache = self.cache.lock().await;
            if let Some(entry) = cache.get(&cache_key) {
                if Instant::now() < entry.expires_at {
                    tracing::debug!(
                        actor = %actor,
                        url = %redacted_initial,
                        status = entry.status,
                        bytes = entry.body.len(),
                        "HTTP cache hit"
                    );
                    let _ = self
                        .db
                        .record_http_audit(
                            actor,
                            &redacted_initial,
                            Some(entry.status as i64),
                            Some(entry.body.len() as i64),
                            true,
                        )
                        .await;
                    return HttpResponse {
                        id: 0,
                        status: entry.status,
                        headers: entry.headers.clone(),
                        body: entry.body.clone(),
                        error: None,
                    };
                } else {
                    cache.remove(&cache_key);
                }
            }
        }

        let mut current_url = initial_url;
        for _hop in 0..=MAX_REDIRECTS {
            let pinned_addrs = match self.validate_and_pin_url(&current_url, policy).await {
                Ok(addrs) => addrs,
                Err(err) => {
                    tracing::warn!(
                        actor = %actor,
                        url = %self.redact_url(current_url.as_str()),
                        error = %err,
                        "HTTP request blocked by policy/SSRF guard"
                    );
                    let _ = self
                        .db
                        .record_http_audit(
                            actor,
                            &self.redact_url(current_url.as_str()),
                            None,
                            None,
                            false,
                        )
                        .await;
                    return HttpResponse {
                        id: 0,
                        status: 0,
                        headers: vec![],
                        body: Vec::new(),
                        error: Some(FetchError::Blocked),
                    };
                }
            };

            let host_key = current_url
                .host_str()
                .unwrap_or_default()
                .to_ascii_lowercase();
            self.wait_rate_limit(&host_key).await;

            let req_method = match method {
                HttpMethod::Get => reqwest::Method::GET,
                HttpMethod::Post => reqwest::Method::POST,
            };
            let mut attempt = 0;
            let raw_res = loop {
                match self
                    .transport
                    .request_pinned(
                        req_method.clone(),
                        &current_url,
                        &pinned_addrs,
                        &headers,
                        body.as_deref(),
                        max_bytes,
                        self.request_timeout,
                    )
                    .await
                {
                    Ok(resp) if (resp.status == 429 || resp.status >= 500) && attempt < 2 => {
                        attempt += 1;
                        let backoff = self.retry_base_delay * (1 << (attempt - 1));
                        tracing::warn!(
                            actor = %actor,
                            url = %self.redact_url(current_url.as_str()),
                            status = resp.status,
                            attempt,
                            backoff_ms = backoff.as_millis() as u64,
                            "retrying HTTP request"
                        );
                        tokio::time::sleep(backoff).await;
                    }
                    other => break other,
                }
            };

            let raw = match raw_res {
                Ok(r) => r,
                Err(fetch_err) => {
                    tracing::warn!(
                        actor = %actor,
                        url = %self.redact_url(current_url.as_str()),
                        error = ?fetch_err,
                        "HTTP request failed"
                    );
                    let _ = self
                        .db
                        .record_http_audit(
                            actor,
                            &self.redact_url(current_url.as_str()),
                            None,
                            None,
                            false,
                        )
                        .await;
                    return HttpResponse {
                        id: 0,
                        status: 0,
                        headers: vec![],
                        body: Vec::new(),
                        error: Some(fetch_err),
                    };
                }
            };

            if let Some(cl) = raw.content_length
                && cl as usize > max_bytes
            {
                tracing::warn!(
                    actor = %actor,
                    url = %self.redact_url(current_url.as_str()),
                    content_length = cl,
                    max_bytes,
                    "HTTP response exceeded size cap"
                );
                return HttpResponse {
                    id: 0,
                    status: raw.status,
                    headers: vec![],
                    body: Vec::new(),
                    error: Some(FetchError::TooLarge),
                };
            }

            if is_redirect_status(raw.status) {
                let Some(loc) = raw.location else {
                    tracing::warn!(
                        actor = %actor,
                        url = %self.redact_url(current_url.as_str()),
                        status = raw.status,
                        "blocked HTTP redirect missing Location header"
                    );
                    return HttpResponse {
                        id: 0,
                        status: raw.status,
                        headers: vec![],
                        body: Vec::new(),
                        error: Some(FetchError::Blocked),
                    };
                };
                let Ok(next_url) = current_url.join(&loc) else {
                    tracing::warn!(
                        actor = %actor,
                        url = %self.redact_url(current_url.as_str()),
                        status = raw.status,
                        "blocked HTTP redirect with invalid Location URL"
                    );
                    return HttpResponse {
                        id: 0,
                        status: 0,
                        headers: vec![],
                        body: Vec::new(),
                        error: Some(FetchError::Blocked),
                    };
                };
                if credential_name.is_some() && next_url.origin() != current_url.origin() {
                    tracing::warn!(
                        actor = %actor,
                        from = %self.redact_url(current_url.as_str()),
                        to = %self.redact_url(next_url.as_str()),
                        "blocked cross-origin HTTP redirect carrying credential"
                    );
                    return HttpResponse {
                        id: 0,
                        status: 0,
                        headers: vec![],
                        body: vec![],
                        error: Some(FetchError::Blocked),
                    };
                }
                if method == HttpMethod::Post {
                    match raw.status {
                        303 => {
                            method = HttpMethod::Get;
                            body = None;
                        }
                        307 | 308 => {
                            // Never replay a POST body to a different origin.
                            if next_url.origin() != current_url.origin() {
                                tracing::warn!(
                                    actor = %actor,
                                    from = %self.redact_url(current_url.as_str()),
                                    to = %self.redact_url(next_url.as_str()),
                                    status = raw.status,
                                    "blocked cross-origin redirect replaying POST body"
                                );
                                return HttpResponse {
                                    id: 0,
                                    status: 0,
                                    headers: vec![],
                                    body: vec![],
                                    error: Some(FetchError::Blocked),
                                };
                            }
                        }
                        _ => {
                            // For 301/302 on POST, downgrade to GET without body per common HTTP client behavior.
                            method = HttpMethod::Get;
                            body = None;
                        }
                    }
                }
                tracing::debug!(
                    actor = %actor,
                    hop = _hop,
                    status = raw.status,
                    from = %self.redact_url(current_url.as_str()),
                    to = %self.redact_url(next_url.as_str()),
                    "following HTTP redirect"
                );
                current_url = next_url;
                continue;
            }

            let redacted_final = self.redact_url(current_url.as_str());
            let _ = self
                .db
                .record_http_audit(
                    actor,
                    &redacted_final,
                    Some(raw.status as i64),
                    Some(raw.body.len() as i64),
                    false,
                )
                .await;

            let cached = use_cache && raw.status == 200;
            if cached {
                let mut cache = self.cache.lock().await;
                cache.insert(
                    cache_key,
                    CachedEntry {
                        status: raw.status,
                        headers: raw.headers.clone(),
                        body: raw.body.clone(),
                        expires_at: Instant::now() + self.cache_ttl,
                    },
                );
            }

            tracing::debug!(
                actor = %actor,
                url = %redacted_final,
                status = raw.status,
                bytes = raw.body.len(),
                cached,
                "completed HTTP GET"
            );

            return HttpResponse {
                id: 0,
                status: raw.status,
                headers: raw.headers,
                body: raw.body,
                error: None,
            };
        }

        tracing::warn!(
            actor = %actor,
            url = %self.redact_url(current_url.as_str()),
            max_redirects = MAX_REDIRECTS,
            "HTTP request exceeded redirect limit"
        );
        HttpResponse {
            id: 0,
            status: 0,
            headers: vec![],
            body: Vec::new(),
            error: Some(FetchError::Blocked),
        }
    }

    async fn validate_and_pin_url(
        &self,
        url: &Url,
        policy: Option<&EffectivePolicy>,
    ) -> Result<Vec<SocketAddr>> {
        if url.scheme() != "https" {
            bail!("only https scheme is permitted (got '{}')", url.scheme());
        }
        let host = url.host().context("URL has no host")?;
        let host_str = url.host_str().context("URL has no host string")?;

        if let Some(pol) = policy {
            let lower = host_str.to_ascii_lowercase();
            if !pol.allow_hosts.contains(&lower) {
                bail!("host '{lower}' is not in plugin effective allow_hosts");
            }
        }

        let port = url.port_or_known_default().unwrap_or(443);
        match host {
            Host::Ipv4(ip) => {
                if is_forbidden_ip(IpAddr::V4(ip)) {
                    bail!("SSRF guard rejected forbidden IPv4 literal {ip}");
                }
                Ok(vec![SocketAddr::new(IpAddr::V4(ip), port)])
            }
            Host::Ipv6(ip) => {
                if is_forbidden_ip(IpAddr::V6(ip)) {
                    bail!("SSRF guard rejected forbidden IPv6 literal {ip}");
                }
                Ok(vec![SocketAddr::new(IpAddr::V6(ip), port)])
            }
            Host::Domain(domain) => {
                let lower = domain.to_ascii_lowercase();
                if lower == "localhost"
                    || lower.ends_with(".localhost")
                    || lower.ends_with(".local")
                {
                    bail!("SSRF guard rejected local hostname '{domain}'");
                }
                let addrs = self.resolver.resolve(domain, port).await?;
                if addrs.is_empty() {
                    bail!("DNS returned zero addresses for '{domain}'");
                }
                for addr in &addrs {
                    if is_forbidden_ip(addr.ip()) {
                        bail!(
                            "SSRF guard rejected resolved address {} for '{domain}'",
                            addr.ip()
                        );
                    }
                }
                Ok(addrs)
            }
        }
    }

    async fn wait_rate_limit(&self, host: &str) {
        let wait = {
            let mut map = self.buckets.lock().await;
            let bucket = map
                .entry(host.to_owned())
                .or_insert_with(|| TokenBucket::new(10.0, 5.0));
            bucket.take_or_wait()
        };
        if !wait.is_zero() {
            tracing::trace!(
                host = %host,
                wait_ms = wait.as_millis() as u64,
                "rate-limiting outbound HTTP request"
            );
            tokio::time::sleep(wait).await;
        }
    }
}

/// Returns `true` if `ip` is private, loopback, link-local, CGNAT, multicast,
/// unspecified, documentation, or an IPv4-mapped IPv6 address wrapping one.
pub fn is_forbidden_ip(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_forbidden_ipv4(v4),
        IpAddr::V6(v6) => {
            if let Some(mapped) = v6.to_ipv4_mapped() {
                return is_forbidden_ipv4(mapped);
            }
            let seg = v6.segments();
            let is_unique_local = (seg[0] & 0xfe00) == 0xfc00;
            let is_link_local = (seg[0] & 0xffc0) == 0xfe80;
            v6.is_loopback()
                || v6.is_unspecified()
                || v6.is_multicast()
                || is_unique_local
                || is_link_local
        }
    }
}

fn is_forbidden_ipv4(v4: Ipv4Addr) -> bool {
    let o = v4.octets();
    let is_cgnat = o[0] == 100 && (o[1] & 0xc0) == 64;
    let is_this_net = o[0] == 0;
    let is_benchmark = o[0] == 198 && (o[1] == 18 || o[1] == 19);
    v4.is_private()
        || v4.is_loopback()
        || v4.is_link_local()
        || v4.is_broadcast()
        || v4.is_unspecified()
        || v4.is_multicast()
        || v4.is_documentation()
        || is_cgnat
        || is_this_net
        || is_benchmark
}

/// Returns `true` for authentication, cookie, proxy, or framing headers that
/// plugins are never allowed to supply directly.
pub fn is_forbidden_plugin_header(name: &str) -> bool {
    let lower = name.trim().to_ascii_lowercase();
    if lower.starts_with("proxy-") {
        return true;
    }
    matches!(
        lower.as_str(),
        "authorization"
            | "cookie"
            | "set-cookie"
            | "host"
            | "api-key"
            | "x-api-key"
            | "x-auth-token"
            | "x-forwarded-for"
            | "forwarded"
            | "connection"
            | "transfer-encoding"
            | "content-length"
    )
}

fn is_redirect_status(status: u16) -> bool {
    matches!(status, 301 | 302 | 303 | 307 | 308)
}

/// Content-sniffs downloaded `.torrent` or `.nzb` bytes.
pub fn sniff_payload_bytes(link: &str, bytes: Vec<u8>) -> Result<GrabPayload> {
    let trimmed = skip_ascii_whitespace(&bytes);
    // `.torrent` files are bencoded dictionaries starting with `d` and containing `info`.
    if trimmed.starts_with(b"d") && bytes.windows(4).any(|w| w == b"info") {
        return Ok(GrabPayload::Torrent {
            filename: safe_payload_name(link, "release.torrent"),
            bytes,
        });
    }
    // `.nzb` files are XML documents containing an `<nzb` root tag.
    let preview_len = trimmed.len().min(4096);
    if let Ok(head) = std::str::from_utf8(&trimmed[..preview_len]) {
        let lower = head.to_ascii_lowercase();
        if lower.contains("<nzb") {
            return Ok(GrabPayload::Nzb {
                filename: safe_payload_name(link, "release.nzb"),
                bytes,
            });
        }
    }
    bail!("downloaded payload failed content sniffing (expected bencoded torrent or NZB XML)")
}

fn skip_ascii_whitespace(bytes: &[u8]) -> &[u8] {
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_whitespace() {
        i += 1;
    }
    &bytes[i..]
}

fn safe_payload_name(link: &str, fallback: &str) -> String {
    Url::parse(link)
        .ok()
        .and_then(|u| {
            u.path_segments()
                .and_then(|mut s| s.next_back())
                .map(|s| s.to_owned())
        })
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| fallback.to_owned())
}

/// Shared local-network HTTP client wrapper for trusted user-configured download
/// clients (qBittorrent / SABnzbd), keeping `reqwest` contained inside `crate::http`.
#[derive(Clone)]
pub struct LocalClientHttp {
    client: reqwest::Client,
}

impl LocalClientHttp {
    /// Creates a cookie-enabled local HTTP client for download client APIs.
    pub fn new() -> Result<Self> {
        Self::build(None)
    }

    /// Creates a cookie-enabled local HTTP client that sends matching `Origin`
    /// and `Referer` headers derived from `base_url` (required by qBittorrent
    /// WebUI CSRF protection).
    pub fn with_origin(base_url: &str) -> Result<Self> {
        Self::build(Some(base_url))
    }

    fn build(origin_base_url: Option<&str>) -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .user_agent(DEFAULT_USER_AGENT)
            .cookie_store(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(15));
        if let Some(base) = origin_base_url
            && let Ok(parsed) = Url::parse(base)
            && matches!(parsed.scheme(), "http" | "https")
        {
            let mut headers = HeaderMap::new();
            let origin = parsed.origin().ascii_serialization();
            if origin != "null"
                && let Ok(val) = HeaderValue::from_str(&origin)
            {
                headers.insert(reqwest::header::ORIGIN, val);
            }
            let referer = format!("{}/", base.trim_end_matches('/'));
            if let Ok(val) = HeaderValue::from_str(&referer) {
                headers.insert(reqwest::header::REFERER, val);
            }
            if !headers.is_empty() {
                builder = builder.default_headers(headers);
            }
        }
        let client = builder
            .build()
            .context("failed to initialize download client HTTP transport")?;
        Ok(Self { client })
    }

    /// Sends a GET request with optional query pairs.
    pub async fn get_text(&self, url: &str, query: &[(&str, &str)]) -> Result<(u16, String)> {
        let resp = self
            .client
            .get(url)
            .query(query)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("download client GET failed")?;
        let status = resp.status().as_u16();
        let text = resp
            .text()
            .await
            .context("failed reading client response")?;
        Ok((status, text))
    }

    /// Sends a form-urlencoded POST request.
    pub async fn post_form(&self, url: &str, form: &[(&str, &str)]) -> Result<(u16, String)> {
        let resp = self
            .client
            .post(url)
            .form(form)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("download client POST form failed")?;
        let status = resp.status().as_u16();
        let text = resp
            .text()
            .await
            .context("failed reading client response")?;
        Ok((status, text))
    }

    /// Sends a multipart file upload POST request for `.torrent` or `.nzb` payloads.
    pub async fn post_multipart_file(
        &self,
        url: &str,
        query: &[(&str, &str)],
        field_name: &str,
        filename: String,
        bytes: Vec<u8>,
        extra_fields: Vec<(String, String)>,
    ) -> Result<(u16, String)> {
        let part = reqwest::multipart::Part::bytes(bytes).file_name(filename);
        let mut form = reqwest::multipart::Form::new().part(field_name.to_owned(), part);
        for (k, v) in extra_fields {
            form = form.text(k, v);
        }
        let resp = self
            .client
            .post(url)
            .query(query)
            .multipart(form)
            .send()
            .await
            .map_err(reqwest::Error::without_url)
            .context("download client multipart upload failed")?;
        let status = resp.status().as_u16();
        let text = resp
            .text()
            .await
            .context("failed reading client response")?;
        Ok((status, text))
    }
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet, VecDeque};

    use super::*;
    use crate::plugin::EffectiveCredential;

    struct ScriptedResolver {
        map: Mutex<HashMap<String, VecDeque<Vec<SocketAddr>>>>,
    }

    impl ScriptedResolver {
        fn new(entries: Vec<(&str, Vec<SocketAddr>)>) -> Self {
            let mut map = HashMap::new();
            for (host, addrs) in entries {
                map.entry(host.to_owned())
                    .or_insert_with(VecDeque::new)
                    .push_back(addrs);
            }
            Self {
                map: Mutex::new(map),
            }
        }

        fn push(&self, host: &str, addrs: Vec<SocketAddr>) {
            let mut map = self.map.lock().expect("resolver mutex");
            map.entry(host.to_owned())
                .or_insert_with(VecDeque::new)
                .push_back(addrs);
        }
    }

    #[async_trait]
    impl DnsResolver for ScriptedResolver {
        async fn resolve(&self, host: &str, _port: u16) -> Result<Vec<SocketAddr>> {
            let mut map = self.map.lock().expect("resolver mutex");
            let queue = map.get_mut(host).context("unmapped test host")?;
            if queue.len() > 1 {
                Ok(queue.pop_front().expect("non-empty"))
            } else {
                Ok(queue.front().cloned().unwrap_or_default())
            }
        }
    }

    struct RecordedCall {
        method: reqwest::Method,
        #[allow(dead_code)]
        url: String,
        pinned: Vec<SocketAddr>,
        headers: HeaderMap,
        body: Option<Vec<u8>>,
    }

    struct ScriptedTransport {
        block_next: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
        responses: Mutex<VecDeque<std::result::Result<RawHttpResponse, FetchError>>>,
        calls: Mutex<Vec<RecordedCall>>,
    }

    impl ScriptedTransport {
        fn new(responses: Vec<std::result::Result<RawHttpResponse, FetchError>>) -> Self {
            Self {
                block_next: Mutex::new(None),
                responses: Mutex::new(VecDeque::from(responses)),
                calls: Mutex::new(Vec::new()),
            }
        }
    }

    #[async_trait]
    impl HttpTransport for ScriptedTransport {
        async fn request_pinned(
            &self,
            method: reqwest::Method,
            url: &Url,
            pinned_addrs: &[SocketAddr],
            headers: &HeaderMap,
            body: Option<&[u8]>,
            max_bytes: usize,
            _timeout: Duration,
        ) -> std::result::Result<RawHttpResponse, FetchError> {
            let blocked = self.block_next.lock().unwrap().take();
            if let Some(started) = blocked {
                let _ = started.send(());
                return std::future::pending().await;
            }
            self.calls.lock().expect("calls mutex").push(RecordedCall {
                method,
                url: url.to_string(),
                pinned: pinned_addrs.to_vec(),
                headers: headers.clone(),
                body: body.map(|b| b.to_vec()),
            });
            let next = self
                .responses
                .lock()
                .expect("resp mutex")
                .pop_front()
                .expect("scripted response missing");
            if let Ok(ref resp) = next
                && resp.body.len() > max_bytes
            {
                return Err(FetchError::TooLarge);
            }
            next
        }
    }

    fn public_addr() -> SocketAddr {
        "93.184.216.34:443".parse().expect("valid public ip")
    }

    fn test_policy(host: &str) -> EffectivePolicy {
        let mut allow_hosts = BTreeSet::new();
        allow_hosts.insert(host.to_owned());
        let mut credentials = BTreeMap::new();
        credentials.insert(
            "tmdb".to_owned(),
            EffectiveCredential {
                attach: CredentialAttachment::Bearer,
                secret: SecretString::new("secret-tmdb-token"),
            },
        );
        EffectivePolicy {
            plugin_name: "kino".to_owned(),
            proxy_url: None,
            allow_hosts,
            max_rounds: 4,
            max_requests_per_step: 5,
            max_response_bytes: 1024,
            credentials,
        }
    }

    async fn test_fetcher(
        resolver: Arc<dyn DnsResolver>,
        transport: Arc<dyn HttpTransport>,
    ) -> SafeHttpFetcher {
        let db = Database::open_in_memory().await.expect("in-memory db");
        SafeHttpFetcher {
            db,
            redactor: Arc::new(Mutex::new(Redactor::new())),
            resolver,
            transport,
            cache: AsyncMutex::new(HashMap::new()),
            buckets: AsyncMutex::new(HashMap::new()),
            cache_ttl: Duration::from_secs(60),
            request_timeout: Duration::from_secs(5),
            retry_base_delay: Duration::from_millis(1),
        }
    }

    #[cfg(feature = "torznab")]
    #[tokio::test]
    async fn connection_indexer_caps_and_live_search() -> Result<()> {
        use crate::{
            api::{
                ApiService,
                service::{
                    connections::{Request, Spec},
                    search,
                },
            },
            config::Config,
            daemon::AppContext,
        };
        let dir = tempfile::tempdir()?;
        let mut cfg = Config::default();
        cfg.app.data_dir = dir.path().to_owned();
        let ctx = AppContext::initialize(cfg.clone()).await?;
        let caps = include_bytes!("../../../../tests/fixtures/torznab_caps.xml");
        let feed = include_bytes!("../../../../tests/fixtures/torznab_search.xml");
        let resolver = Arc::new(ScriptedResolver::new(vec![(
            "indexer.example.org",
            vec![public_addr()],
        )]));
        let transport = Arc::new(ScriptedTransport::new(
            [caps.as_slice(), feed, feed]
                .into_iter()
                .map(|xml| {
                    Ok(RawHttpResponse {
                        status: 200,
                        location: None,
                        content_length: None,
                        headers: vec![],
                        body: xml.to_vec(),
                    })
                })
                .collect(),
        ));
        let fetcher = Arc::new(test_fetcher(resolver, transport.clone()).await);
        let api = ApiService::new(
            cfg,
            ctx.db,
            ctx.runtime,
            fetcher,
            ctx.grabber,
            ctx.pipeline,
            vec![],
            Default::default(),
        );
        let spec = Spec {
            name: "demo".into(),
            kind: "newznab".into(),
            url: "https://indexer.example.org/api".into(),
            username: String::new(),
            category: "2000".into(),
            enabled: true,
            interval: 900,
            import_options: Default::default(),
            priority: 5,
        };
        let reply = api
            .connections(Request::Save {
                spec,
                key: "secret123".into(),
                editing: false,
            })
            .await;
        assert!(reply.success, "{}", reply.message);
        assert_eq!(reply.categories.len(), 2);
        let result = api
            .search(search::Request::Query {
                indexer: "demo".into(),
                query: "test".into(),
                category: None,
            })
            .await?;
        assert!(matches!(result,search::Reply::Results{items} if items.len()==1));
        let calls = transport.calls.lock().unwrap();
        assert!(calls[2].url.contains("cat=2000") && calls[2].url.contains("apikey=secret123"));
        Ok(())
    }

    #[tokio::test]
    async fn metadata_credentials_stay_with_their_provider() {
        let resolver = Arc::new(ScriptedResolver::new(vec![
            ("proxy.example.org", vec![public_addr()]),
            ("api.themoviedb.org", vec![public_addr()]),
        ]));
        let transport = Arc::new(ScriptedTransport::new(vec![
            Ok(RawHttpResponse {
                status: 302,
                location: Some("https://api.tvmaze.com/shows/1".into()),
                content_length: None,
                headers: vec![],
                body: vec![],
            }),
            Ok(RawHttpResponse {
                status: 200,
                location: None,
                content_length: None,
                headers: vec![],
                body: vec![],
            }),
        ]));
        let fetcher = test_fetcher(resolver, transport.clone()).await;
        let mut policy = test_policy("api.themoviedb.org");
        policy.allow_hosts.insert("api.tvmaze.com".into());
        policy.proxy_url =
            Some(crate::metadata::proxy_base("https://proxy.example.org/meta").unwrap());
        policy.credentials.insert(
            "proxy".into(),
            EffectiveCredential {
                attach: CredentialAttachment::Bearer,
                secret: SecretString::new("custom-token"),
            },
        );
        let req = |url: &str, credential: Option<&str>| HttpRequest {
            id: 1,
            method: HttpMethod::Get,
            url: url.into(),
            headers: vec![],
            body: None,
            credential: credential.map(str::to_owned),
            extra_credentials: vec![],
            session_bearer: None,
            cookies: vec![],
        };
        let results = fetcher
            .execute_all(
                &policy,
                vec![
                    req("https://api.tvmaze.com/shows/1", Some("tmdb")),
                    req("https://api.themoviedb.org/3/movie/1", Some("tmdb")),
                    req("https://metadata-proxy.invalid/v1/movie/1", None),
                    req("https://api.tvmaze.com/shows/1", Some("proxy")),
                ],
            )
            .await;
        for i in [0, 1, 3] {
            assert_eq!(results[i].error, Some(FetchError::Blocked));
        }
        assert_eq!(results[2].status, 200);
        let calls = transport.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[1].url, "https://proxy.example.org/meta/v1/movie/1");
        assert_eq!(calls[1].headers["authorization"], "Bearer custom-token");
    }

    #[tokio::test]
    async fn discovery_requires_active_media_and_uses_host_credentials() -> anyhow::Result<()> {
        use crate::{
            api::service::ApiService,
            config::{Config, PluginConfig},
            daemon::AppContext,
            plugin::discovery::Page,
        };
        let dir = tempfile::tempdir()?;
        let mut config = Config::from_toml_str(include_str!("../../../../config.example.toml"))?;
        config.app.data_dir = dir.path().into();
        config.clients = Default::default();
        config.indexers.clear();
        config.library.clear();
        config.feeds.clear();
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut movie: PluginConfig = config.plugins.iter()
            .find(|p| p.name == "kino").unwrap().clone();
        movie.path = root.join(&movie.path);
        config.plugins.retain(|p| p.name == "discovery");
        let provider = &mut config.plugins[0];
        provider.path = root.join(&provider.path);
        let secret = dir.path().join("credential");
        std::fs::write(&secret, "test-token")?;
        provider.grants.credentials.insert("tmdb".into(), crate::config::CredentialGrantConfig {
            secret_file: Some(secret),
            ..Default::default()
        });
        let resolver = Arc::new(ScriptedResolver::new(vec![("api.themoviedb.org", vec![public_addr()])]));
        let transport = Arc::new(ScriptedTransport::new(vec![Ok(RawHttpResponse {
            status: 200,
            location: None,
            content_length: None,
            headers: vec![],
            body: br#"{"results":[{"id":3,"title":"Three"},{"id":3,"title":"Three"}],"total_pages":1}"#.to_vec(),
        })]));
        let fetcher = Arc::new(test_fetcher(resolver, transport.clone()).await);
        let ctx = AppContext::with_database(config.clone(), fetcher.db.clone()).await?;
        let api = ApiService::new(config, ctx.db, ctx.runtime.clone(), fetcher, ctx.grabber,
            ctx.pipeline, vec![], Default::default());
        let path = "/api/v1/discovery?plugin=discovery&feed=popular";
        assert!(!api.library_summary().await?.has_discovery);
        assert_eq!(api.dispatch("GET", path, &[]).await.status, 404);
        assert!(transport.calls.lock().unwrap().is_empty());
        ctx.runtime.load_plugin(&movie, &BTreeMap::new()).await?;
        assert!(api.library_summary().await?.has_discovery);
        let response = api.dispatch("GET", path, &[]).await;
        assert_eq!(response.status, 200);
        let page: Page = serde_json::from_slice(&response.body)?;
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].title, "Three");
        let calls = transport.calls.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].headers["authorization"], "Bearer test-token");
        Ok(())
    }

    #[tokio::test]
    async fn discovery_gates_movie_and_show_feeds_independently() -> anyhow::Result<()> {
        use crate::{
            api::service::ApiService,
            config::{Config, PluginConfig},
            daemon::AppContext,
            plugin::discovery::{Page, Source},
        };
        let dir = tempfile::tempdir()?;
        let mut config = Config::from_toml_str(include_str!("../../../../config.example.toml"))?;
        config.app.data_dir = dir.path().into();
        config.clients = Default::default();
        config.indexers.clear();
        config.library.clear();
        config.feeds.clear();
        let root = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../..");
        let mut movie: PluginConfig = config.plugins.iter().find(|p| p.name == "kino").unwrap().clone();
        movie.path = root.join(&movie.path);
        let mut show: PluginConfig = config.plugins.iter().find(|p| p.name == "saga").unwrap().clone();
        show.path = root.join(&show.path);
        config.plugins.retain(|p| p.name == "discovery");
        let provider = &mut config.plugins[0];
        provider.path = root.join(&provider.path);
        let secret = dir.path().join("credential");
        std::fs::write(&secret, "test-token")?;
        provider.grants.credentials.insert(
            "tmdb".into(),
            crate::config::CredentialGrantConfig {
                secret_file: Some(secret),
                ..Default::default()
            },
        );
        let resolver = Arc::new(ScriptedResolver::new(vec![(
            "api.themoviedb.org",
            vec![public_addr()],
        )]));
        let transport = Arc::new(ScriptedTransport::new(vec![
            Ok(RawHttpResponse {
                status: 200,
                location: None,
                content_length: None,
                headers: vec![],
                body: br#"{"results":[{"id":3,"title":"Movie Three"}],"total_pages":1}"#.to_vec(),
            }),
            Ok(RawHttpResponse {
                status: 200,
                location: None,
                content_length: None,
                headers: vec![],
                body: br#"{"results":[{"id":9,"name":"Show Nine","first_air_date":"2024-01-01"}],"total_pages":1}"#.to_vec(),
            }),
        ]));
        let fetcher = Arc::new(test_fetcher(resolver, transport.clone()).await);
        let ctx = AppContext::with_database(config.clone(), fetcher.db.clone()).await?;
        let api = ApiService::new(
            config,
            ctx.db,
            ctx.runtime.clone(),
            fetcher,
            ctx.grabber,
            ctx.pipeline,
            vec![],
            Default::default(),
        );
        let movie_path = "/api/v1/discovery?plugin=discovery&feed=popular";
        let show_path = "/api/v1/discovery?plugin=discovery&feed=tv-popular";

        // Neither movie nor show plugin loaded.
        assert!(!api.library_summary().await?.has_discovery);
        let feeds: Vec<Source> = serde_json::from_slice(&api.dispatch("GET", "/api/v1/discovery/feeds", &[]).await.body)?;
        assert!(feeds.is_empty());
        assert_eq!(api.dispatch("GET", movie_path, &[]).await.status, 404);
        assert_eq!(api.dispatch("GET", show_path, &[]).await.status, 404);

        // Only movie plugin loaded.
        ctx.runtime.load_plugin(&movie, &BTreeMap::new()).await?;
        let feeds: Vec<Source> = serde_json::from_slice(&api.dispatch("GET", "/api/v1/discovery/feeds", &[]).await.body)?;
        assert!(!feeds.is_empty());
        assert!(feeds.iter().all(|s| s.feed.media_type == "movie"));
        assert_eq!(api.dispatch("GET", movie_path, &[]).await.status, 200);
        assert_eq!(api.dispatch("GET", show_path, &[]).await.status, 404);

        // Only show plugin loaded.
        ctx.runtime.unload_plugin("kino");
        ctx.runtime.load_plugin(&show, &BTreeMap::new()).await?;
        let feeds: Vec<Source> = serde_json::from_slice(&api.dispatch("GET", "/api/v1/discovery/feeds", &[]).await.body)?;
        assert!(!feeds.is_empty());
        assert!(feeds.iter().all(|s| s.feed.media_type == "show"));
        assert_eq!(api.dispatch("GET", movie_path, &[]).await.status, 404);
        let resp = api.dispatch("GET", show_path, &[]).await;
        assert_eq!(resp.status, 200);
        let page: Page = serde_json::from_slice(&resp.body)?;
        assert_eq!(page.items.len(), 1);
        assert_eq!(page.items[0].title, "Show Nine");
        Ok(())
    }

    #[tokio::test]
    async fn metadata_credential_lifecycle() -> anyhow::Result<()> {
        use crate::{
            api::ApiService,
            config::{Config, PluginConfig, PluginGrantsConfig},
            daemon::AppContext,
            metadata::TmdbResult,
        };
        let dir = tempfile::tempdir()?;
        let mut config = Config::default();
        config.app.data_dir = dir.path().into();
        let host = "api.themoviedb.org";
        let fallback = dir.path().join("external");
        std::fs::write(&fallback, "external-credential")?;
        config.plugins = ["saga", "kino"]
            .into_iter()
            .map(|name| PluginConfig {
                name: name.to_owned(),
                enabled: true,
                settings: Default::default(),
                path: std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                    .join(format!("../../plugins/{name}/{name}.wasm")),
                grants: PluginGrantsConfig {
                    proxy_url: None,
                    http_hosts: vec![
                        host.into(),
                        "api.tvmaze.com".into(),
                        "api.radarr.video".into(),
                    ],
                    credentials: BTreeMap::from([(
                        "tmdb".into(),
                        crate::config::CredentialGrantConfig {
                            secret_file: Some(fallback.clone()),
                            ..Default::default()
                        },
                    )]),
                },
            })
            .collect();
        let resolver = Arc::new(ScriptedResolver::new(vec![(host, vec![public_addr()])]));
        let transport = Arc::new(ScriptedTransport::new(
            [200, 401, 200]
                .into_iter()
                .map(|status| {
                    Ok(RawHttpResponse {
                        status,
                        location: None,
                        content_length: None,
                        headers: vec![],
                        body: br#"{"success":true}"#.to_vec(),
                    })
                })
                .collect(),
        ));
        let fetcher = Arc::new(test_fetcher(resolver, transport.clone()).await);
        let ctx = AppContext::with_database(config.clone(), fetcher.db.clone()).await?;
        let api = ApiService::new(
            config.clone(),
            ctx.db.clone(),
            ctx.runtime.clone(),
            fetcher.clone(),
            ctx.grabber,
            ctx.pipeline,
            vec![],
            Default::default(),
        );
        let key = "aaabbbcccdddeeefff1234567890abcd";
        let token = "fixture-access-token";
        assert_eq!(api.tmdb_status()?.consumers.len(), 2);
        assert_eq!(api.update_tmdb(Some(token)).await?, TmdbResult::Saved);
        assert_eq!(
            api.update_tmdb(Some("invalid-credential")).await?,
            TmdbResult::Rejected
        );
        assert_eq!(
            crate::metadata::read(dir.path())?.unwrap().secret.expose(),
            token
        );
        let response = api.dispatch("GET", "/api/v1/metadata/tmdb", &[]).await;
        assert!(!String::from_utf8(response.body)?.contains(token));
        assert_eq!(api.update_tmdb(Some(key)).await?, TmdbResult::Saved);
        {
            let calls = transport.calls.lock().unwrap();
            assert_eq!(
                calls[0].headers["authorization"],
                "Bearer fixture-access-token"
            );
            assert!(calls[2].url.ends_with(&format!("?api_key={key}")));
            assert!(!fetcher.redact_url(&calls[2].url).contains(key));
        }
        let restarted = AppContext::with_database(config, ctx.db).await?;
        for runtime in [&ctx.runtime, &restarted.runtime] {
            for plugin in ["kino", "saga"] {
                let (_, policy) = runtime.get_loaded(plugin).unwrap();
                assert_eq!(policy.credentials["tmdb"].secret.expose(), key);
            }
        }
        assert_eq!(restarted.api.update_tmdb(None).await?, TmdbResult::Removed);
        assert!(!restarted.api.tmdb_status()?.saved);
        assert_eq!(
            restarted
                .runtime
                .get_loaded("saga")
                .unwrap()
                .1
                .credentials["tmdb"]
                .secret
                .expose(),
            "external-credential"
        );
        Ok(())
    }

    #[tokio::test]
    async fn movie_lookup_reads_choices_without_persisting_a_guess() -> anyhow::Result<()> {
        use crate::{
            config::{PluginConfig, PluginGrantsConfig},
            movies::{MovieRequest, execute},
            plugin::{PluginRuntime, wasmtime_runtime::WasmtimeRuntime},
        };
        let host = "api.radarr.video";
        let resolver = Arc::new(ScriptedResolver::new(vec![(host, vec![public_addr()])]));
        let replies = [
            r#"[{"TmdbId":841,"Title":"Dune","Year":1984},{"TmdbId":438631,"Title":"Dune","Year":2021}]"#,
            r#"{"TmdbId":438631,"Title":"Dune","Year":2021,"Runtime":155}"#,
        ];
        let transport = Arc::new(ScriptedTransport::new(
            replies
                .into_iter()
                .map(|body| {
                    Ok(RawHttpResponse {
                        status: 200,
                        location: None,
                        content_length: None,
                        headers: vec![],
                        body: body.as_bytes().to_vec(),
                    })
                })
                .collect(),
        ));
        let fetcher = test_fetcher(resolver, transport).await;
        let db = &fetcher.db;
        let runtime = WasmtimeRuntime::new()?;
        let plugin = "kino".to_owned();
        let cfg = PluginConfig {
            name: plugin.clone(),
            enabled: true,
            settings: BTreeMap::from([("metadata_provider".into(), "radarr".into())]),
            path: std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../plugins/kino/kino.wasm"),
            grants: PluginGrantsConfig {
                http_hosts: vec![host.into()],
                ..Default::default()
            },
        };
        runtime.load_plugin(&cfg, &BTreeMap::new()).await?;
        let results = execute(
            db,
            &runtime,
            &fetcher,
            MovieRequest::Search {
                plugin: plugin.clone(),
                title: "Dune".into(),
            },
        )
        .await?;
        assert_eq!(results[0]["year"], 1984);
        assert_eq!(results[1]["year"], 2021);
        let preview = execute(
            db,
            &runtime,
            &fetcher,
            MovieRequest::Preview { plugin, id: 438631 },
        )
        .await?;
        assert_eq!(preview["runtime"], 155);
        assert!(db.list_media_items(None).await?.is_empty());
        Ok(())
    }

    #[tokio::test]
    async fn tv_refresh_uses_host_auth_and_preserves_monitoring() -> anyhow::Result<()> {
        use crate::{
            config::{PluginConfig, PluginGrantsConfig},
            plugin::{PluginRuntime, wasmtime_runtime::WasmtimeRuntime},
        };
        let host = "api.themoviedb.org";
        let resolver = Arc::new(ScriptedResolver::new(vec![(host, vec![public_addr()])]));
        let replies = [
            r#"{"results":[{"id":42,"name":"Test Show"}]}"#,
            r#"{"id":42,"status":"Ended","overview":"A test","external_ids":{"tvdb_id":123},"seasons":[{"season_number":1}]}"#,
            r#"{"season_number":1,"episodes":[{"episode_number":1,"name":"Pilot","air_date":"2024-01-01"},{"episode_number":2,"name":"Finale","air_date":null}]}"#,
        ];
        let transport = Arc::new(ScriptedTransport::new(
            replies
                .into_iter()
                .map(|body| {
                    Ok(RawHttpResponse {
                        status: 200,
                        location: None,
                        content_length: None,
                        headers: vec![],
                        body: body.as_bytes().to_vec(),
                    })
                })
                .collect(),
        ));
        let fetcher = test_fetcher(resolver, transport.clone()).await;
        let db = &fetcher.db;
        let runtime = WasmtimeRuntime::new()?;
        let cfg = PluginConfig {
            name: "saga".into(),
            enabled: true,
            settings: Default::default(),
            path: std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../../plugins/saga/saga.wasm"),
            grants: PluginGrantsConfig {
                proxy_url: None,
                http_hosts: vec![host.into()],
                credentials: BTreeMap::from([("tmdb".into(), Default::default())]),
            },
        };
        runtime
            .load_plugin(
                &cfg,
                &BTreeMap::from([("tmdb".into(), SecretString::new("fixture-token"))]),
            )
            .await?;
        let item = db
            .insert_media_item(
                "saga",
                "show",
                "Test Show",
                true,
                r#"{"notes":"keep"}"#,
            )
            .await?;
        let refresh = || crate::enrich::run_enrichment(db, &runtime, &fetcher, item.id);
        let row = refresh().await?;
        let props: serde_json::Value = serde_json::from_str(&row.properties_json)?;
        assert_eq!(props["tmdb_id"], "42");
        assert_eq!(props["notes"], "keep");
        assert!(props.get("entity_metadata").is_none());
        let nodes = db.media_entities(item.id).await?;
        assert_eq!(nodes.len(), 4);
        assert_eq!(nodes[2].title.as_deref(), Some("Pilot"));
        assert_eq!(nodes[2].air_date.as_deref(), Some("2024-01-01"));
        db.monitor_entity(item.id, nodes[2].id, false).await?;
        refresh().await?;
        let updated = db.media_entities(item.id).await?;
        assert_eq!(updated.len(), 4);
        assert!(!updated[2].monitored);
        let calls = transport.calls.lock().unwrap();
        assert!(calls[0].url.ends_with("/search/tv?query=Test%20Show"));
        assert!(calls[2].url.ends_with("/tv/42/season/1"));
        assert!(
            calls
                .iter()
                .all(|c| c.headers["authorization"] == "Bearer fixture-token")
        );
        Ok(())
    }

    #[test]
    fn forbidden_ip_ranges_are_rejected() {
        let bad_ips = [
            "127.0.0.1",
            "10.0.0.1",
            "172.16.5.10",
            "192.168.1.1",
            "169.254.169.254",
            "100.64.0.1",
            "0.0.0.1",
            "::1",
            "fc00::1",
            "fd12:3456::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.5",
        ];
        for ip in bad_ips {
            let parsed: IpAddr = ip.parse().expect("valid ip");
            assert!(is_forbidden_ip(parsed), "expected forbidden IP {ip}");
        }
        assert!(!is_forbidden_ip("93.184.216.34".parse().expect("ip")));
        assert!(!is_forbidden_ip(
            "2606:2800:220:1:248:1893:25c8:1946".parse().expect("ip")
        ));
    }

    #[tokio::test]
    async fn blocks_private_ips_non_https_and_forbidden_headers() {
        let resolver = Arc::new(ScriptedResolver::new(vec![
            ("api.themoviedb.org", vec![public_addr()]),
            (
                "rebind.example",
                vec!["169.254.169.254:443".parse().expect("ip")],
            ),
        ]));
        let transport = Arc::new(ScriptedTransport::new(vec![]));
        let fetcher = test_fetcher(resolver, transport).await;
        let policy = test_policy("api.themoviedb.org");

        // 1. Non-https scheme blocked
        let res = fetcher
            .execute_all(
                &policy,
                vec![HttpRequest {
                    id: 1,
                    method: HttpMethod::Get,
                    url: "http://api.themoviedb.org/3/movie/1".to_owned(),
                    headers: vec![],
                    body: None,
                    credential: None,
                    extra_credentials: vec![],
                    session_bearer: None,
                    cookies: vec![],
                }],
            )
            .await;
        assert_eq!(res[0].error, Some(FetchError::Blocked));

        // 2. Host not in allowlist blocked
        let res = fetcher
            .execute_all(
                &policy,
                vec![HttpRequest {
                    id: 2,
                    method: HttpMethod::Get,
                    url: "https://evil.example/data".to_owned(),
                    headers: vec![],
                    body: None,
                    credential: None,
                    extra_credentials: vec![],
                    session_bearer: None,
                    cookies: vec![],
                }],
            )
            .await;
        assert_eq!(res[0].error, Some(FetchError::Blocked));

        // 3. Forbidden plugin header blocked
        let res = fetcher
            .execute_all(
                &policy,
                vec![HttpRequest {
                    id: 3,
                    method: HttpMethod::Get,
                    url: "https://api.themoviedb.org/3/movie/1".to_owned(),
                    headers: vec![("Authorization".to_owned(), "Bearer hijacked".to_owned())],
                    body: None,
                    credential: None,
                    extra_credentials: vec![],
                    session_bearer: None,
                    cookies: vec![],
                }],
            )
            .await;
        assert_eq!(res[0].error, Some(FetchError::Blocked));

        // 4. DNS resolving to metadata/link-local IP blocked on feed fetch
        let feed_err = fetcher
            .fetch_feed("evil-feed", "https://rebind.example/rss")
            .await;
        assert!(feed_err.is_err());
    }

    #[tokio::test]
    async fn redirect_rechecks_allowlist_and_dns_rebinding() {
        let resolver = Arc::new(ScriptedResolver::new(vec![(
            "api.themoviedb.org",
            vec![public_addr()],
        )]));
        // Hop 1 redirects to disallowed host -> must be blocked without making second transport call.
        let transport = Arc::new(ScriptedTransport::new(vec![Ok(RawHttpResponse {
            status: 302,
            location: Some("https://169.254.169.254/latest/meta-data".to_owned()),
            content_length: Some(0),
            headers: vec![],
            body: Vec::new(),
        })]));
        let fetcher = test_fetcher(resolver.clone(), transport.clone()).await;
        let policy = test_policy("api.themoviedb.org");

        let res = fetcher
            .execute_all(
                &policy,
                vec![HttpRequest {
                    id: 10,
                    method: HttpMethod::Get,
                    url: "https://api.themoviedb.org/3/search".to_owned(),
                    headers: vec![],
                    body: None,
                    credential: None,
                    extra_credentials: vec![],
                    session_bearer: None,
                    cookies: vec![],
                }],
            )
            .await;
        assert_eq!(res[0].error, Some(FetchError::Blocked));
        assert_eq!(transport.calls.lock().expect("calls").len(), 1);

        // Now test same-host redirect where second DNS lookup rebinds to loopback!
        let resolver2 = Arc::new(ScriptedResolver::new(vec![(
            "api.themoviedb.org",
            vec![public_addr()],
        )]));
        resolver2.push(
            "api.themoviedb.org",
            vec!["127.0.0.1:443".parse().expect("loopback")],
        );
        let transport2 = Arc::new(ScriptedTransport::new(vec![Ok(RawHttpResponse {
            status: 302,
            location: Some("/internal".to_owned()),
            content_length: Some(0),
            headers: vec![],
            body: Vec::new(),
        })]));
        let fetcher2 = test_fetcher(resolver2, transport2.clone()).await;
        let res2 = fetcher2
            .execute_all(
                &policy,
                vec![HttpRequest {
                    id: 11,
                    method: HttpMethod::Get,
                    url: "https://api.themoviedb.org/3/start".to_owned(),
                    headers: vec![],
                    body: None,
                    credential: None,
                    extra_credentials: vec![],
                    session_bearer: None,
                    cookies: vec![],
                }],
            )
            .await;
        assert_eq!(res2[0].error, Some(FetchError::Blocked));
        assert_eq!(transport2.calls.lock().expect("calls").len(), 1);
    }

    #[tokio::test]
    async fn enforces_size_cap_attaches_secret_and_caches() {
        let resolver = Arc::new(ScriptedResolver::new(vec![(
            "api.themoviedb.org",
            vec![public_addr()],
        )]));
        let transport = Arc::new(ScriptedTransport::new(vec![
            Ok(RawHttpResponse {
                status: 200,
                location: None,
                content_length: Some(2048),
                headers: vec![],
                body: vec![b'a'; 2048], // exceeds policy.max_response_bytes = 1024
            }),
            Ok(RawHttpResponse {
                status: 200,
                location: None,
                content_length: Some(15),
                headers: vec![],
                body: br#"{"id":438631}"#.to_vec(),
            }),
        ]));
        let fetcher = test_fetcher(resolver, transport.clone()).await;
        let policy = test_policy("api.themoviedb.org");

        // Oversized response returns TooLarge.
        let r1 = fetcher
            .execute_all(
                &policy,
                vec![HttpRequest {
                    id: 1,
                    method: HttpMethod::Get,
                    url: "https://api.themoviedb.org/3/big".to_owned(),
                    headers: vec![],
                    body: None,
                    credential: Some("tmdb".to_owned()),
                    extra_credentials: vec![],
                    session_bearer: None,
                    cookies: vec![],
                }],
            )
            .await;
        assert_eq!(r1[0].error, Some(FetchError::TooLarge));

        // Valid response attaches host Bearer secret and gets cached.
        let r2 = fetcher
            .execute_all(
                &policy,
                vec![HttpRequest {
                    id: 2,
                    method: HttpMethod::Get,
                    url: "https://api.themoviedb.org/3/movie/438631".to_owned(),
                    headers: vec![],
                    body: None,
                    credential: Some("tmdb".to_owned()),
                    extra_credentials: vec![],
                    session_bearer: None,
                    cookies: vec![],
                }],
            )
            .await;
        assert_eq!(r2[0].status, 200);
        assert!(r2[0].error.is_none());

        // Second identical call hits cache (no extra transport call).
        let r3 = fetcher
            .execute_all(
                &policy,
                vec![HttpRequest {
                    id: 3,
                    method: HttpMethod::Get,
                    url: "https://api.themoviedb.org/3/movie/438631".to_owned(),
                    headers: vec![],
                    body: None,
                    credential: Some("tmdb".to_owned()),
                    extra_credentials: vec![],
                    session_bearer: None,
                    cookies: vec![],
                }],
            )
            .await;
        assert_eq!(r3[0].status, 200);

        let calls = transport.calls.lock().expect("calls");
        assert_eq!(calls.len(), 2);
        assert_eq!(
            calls[1]
                .headers
                .get(AUTHORIZATION)
                .and_then(|v| v.to_str().ok()),
            Some("Bearer secret-tmdb-token")
        );
        // Pinned public IP was passed to transport.
        assert_eq!(calls[1].pinned, vec![public_addr()]);
    }

    #[test]
    fn payload_content_sniffing_works() {
        let torrent = b"d8:announce23:https://tracker/announce4:infod4:name4:teste".to_vec();
        let sniffed =
            sniff_payload_bytes("https://example.com/a.torrent", torrent).expect("valid torrent");
        assert!(matches!(sniffed, GrabPayload::Torrent { .. }));

        let nzb =
            b"<?xml version=\"1.0\"?><nzb xmlns=\"http://www.newzbin.com/DTD/2003/nzb\"></nzb>"
                .to_vec();
        let sniffed_nzb = sniff_payload_bytes("https://example.com/a.nzb", nzb).expect("valid nzb");
        assert!(matches!(sniffed_nzb, GrabPayload::Nzb { .. }));

        let html_error = b"<html><body>403 Forbidden</body></html>".to_vec();
        assert!(sniff_payload_bytes("https://example.com/bad", html_error).is_err());
    }

    #[tokio::test]
    async fn post_support_enforces_body_header_and_cache_rules() {
        let resolver = Arc::new(ScriptedResolver::new(vec![(
            "api.opensubtitles.com",
            vec![public_addr()],
        )]));
        let transport = Arc::new(ScriptedTransport::new(vec![
            Ok(RawHttpResponse {
                status: 200,
                location: None,
                content_length: Some(10),
                headers: vec![],
                body: b"{\"ok\":true}".to_vec(),
            }),
            Ok(RawHttpResponse {
                status: 200,
                location: None,
                content_length: Some(10),
                headers: vec![],
                body: b"{\"ok\":true}".to_vec(),
            }),
        ]));
        let fetcher = test_fetcher(resolver, transport.clone()).await;
        let mut policy = test_policy("api.opensubtitles.com");
        policy.credentials.insert(
            "opensubtitles".into(),
            EffectiveCredential {
                attach: CredentialAttachment::Header("Api-Key".into()),
                secret: SecretString::new("os-secret-key"),
            },
        );

        // GET with body must be blocked.
        let r_bad_get = fetcher
            .execute_all(
                &policy,
                vec![HttpRequest {
                    id: 1,
                    method: HttpMethod::Get,
                    url: "https://api.opensubtitles.com/api/v1/subtitles".into(),
                    headers: vec![],
                    body: Some(b"illegal".to_vec()),
                    credential: None,
                    extra_credentials: vec![],
                    session_bearer: None,
                    cookies: vec![],
                }],
            )
            .await;
        assert_eq!(r_bad_get[0].error, Some(FetchError::Blocked));

        // Plugin supplying Api-Key or Proxy-* header directly must be blocked.
        let r_bad_hdr = fetcher
            .execute_all(
                &policy,
                vec![HttpRequest {
                    id: 2,
                    method: HttpMethod::Post,
                    url: "https://api.opensubtitles.com/api/v1/download".into(),
                    headers: vec![("Api-Key".into(), "spoof".into())],
                    body: Some(br#"{"file_id":1}"#.to_vec()),
                    credential: None,
                    extra_credentials: vec![],
                    session_bearer: None,
                    cookies: vec![],
                }],
            )
            .await;
        assert_eq!(r_bad_hdr[0].error, Some(FetchError::Blocked));

        let r_bad_proxy = fetcher
            .execute_all(
                &policy,
                vec![HttpRequest {
                    id: 3,
                    method: HttpMethod::Post,
                    url: "https://api.opensubtitles.com/api/v1/download".into(),
                    headers: vec![("Proxy-Connection".into(), "keep-alive".into())],
                    body: Some(br#"{"file_id":1}"#.to_vec()),
                    credential: None,
                    extra_credentials: vec![],
                    session_bearer: None,
                    cookies: vec![],
                }],
            )
            .await;
        assert_eq!(r_bad_proxy[0].error, Some(FetchError::Blocked));

        // Two identical POSTs must both hit transport (never cached) and carry host-injected Api-Key.
        let post_req = |id| HttpRequest {
            id,
            method: HttpMethod::Post,
            url: "https://api.opensubtitles.com/api/v1/download".into(),
            headers: vec![
                ("Content-Type".into(), "application/json".into()),
                ("Accept".into(), "application/json".into()),
                ("User-Agent".into(), "Annatarr v0.1".into()),
            ],
            body: Some(br#"{"file_id":42}"#.to_vec()),
            credential: Some("opensubtitles".into()),
            extra_credentials: vec![],
            session_bearer: None,
            cookies: vec![],
        };
        let r1 = fetcher.execute_all(&policy, vec![post_req(4)]).await;
        let r2 = fetcher.execute_all(&policy, vec![post_req(5)]).await;
        assert_eq!(r1[0].status, 200);
        assert_eq!(r2[0].status, 200);

        let calls = transport.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].method, reqwest::Method::POST);
        assert_eq!(calls[0].body.as_deref(), Some(br#"{"file_id":42}"#.as_slice()));
        assert_eq!(
            calls[0].headers.get("api-key").and_then(|v| v.to_str().ok()),
            Some("os-secret-key")
        );
        assert_eq!(
            calls[0]
                .headers
                .get("content-type")
                .and_then(|v| v.to_str().ok()),
            Some("application/json")
        );
    }

    #[tokio::test]
    async fn opensubtitles_sidecar_end_to_end() -> anyhow::Result<()> {
        use crate::config::{CredentialGrantConfig, PluginConfig, PluginGrantsConfig};
        use crate::plugin::PluginRuntime;
        use crate::plugin::wasmtime_runtime::WasmtimeRuntime;
        use std::collections::BTreeMap;

        let wasm_path = std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("../../plugins/babel/babel.wasm");
        if !wasm_path.exists() {
            panic!(
                "missing staged plugin '{}' — run `just build-plugins` first",
                wasm_path.display()
            );
        }

        let db = Database::open_in_memory().await?;
        let tmp = std::env::temp_dir().join(format!("annatarr-os-e2e-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&tmp);
        let movies_dir = tmp.join("movies");
        let movie_folder = movies_dir.join("Dune (2021)");
        std::fs::create_dir_all(&movie_folder)?;
        let video_path = movie_folder.join("Dune.2021.1080p.mkv");
        std::fs::write(&video_path, vec![1u8; 70_000])?;

        let media = db
            .insert_media_item(
                "kino",
                "movie",
                "Dune",
                true,
                r#"{"tmdb_id":"438631","imdb_id":"tt1160419"}"#,
            )
            .await?;
        db.upsert_library_file(
            movies_dir.to_str().unwrap(),
            "kino",
            video_path.to_str().unwrap(),
            70_000,
            Some("1080p"),
        )
        .await?;
        let file_id: i64 =
            sqlx::query_scalar("SELECT id FROM library_files WHERE file_path = ?")
                .bind(video_path.to_str().unwrap())
                .fetch_one(db.pool())
                .await?;
        db.link_entity_file(media.id, file_id, &[]).await?;

        let runtime = WasmtimeRuntime::new()?;
        let mut creds_grant = BTreeMap::new();
        creds_grant.insert(
            "opensubtitles".into(),
            CredentialGrantConfig {
                secret: None,
                secret_env: Some("UNUSED_IN_TEST".into()),
                secret_file: None,
            },
        );
        let mut secrets = BTreeMap::new();
        secrets.insert("opensubtitles".into(), SecretString::new("test-api-key"));
        let pcfg = PluginConfig {
            name: "babel".into(),
            path: wasm_path,
            enabled: true,
            settings: BTreeMap::new(),
            grants: PluginGrantsConfig {
                proxy_url: None,
                http_hosts: vec![
                    "api.opensubtitles.com".into(),
                    "dl.opensubtitles.com".into(),
                ],
                credentials: creds_grant,
            },
        };
        runtime.load_plugin(&pcfg, &secrets).await?;

        // Sidecar plugin must appear in sidecar_providers() and NOT in list_loaded().
        assert_eq!(runtime.sidecar_providers().len(), 1);
        assert_eq!(runtime.sidecar_providers()[0].plugin, "babel");
        assert!(runtime.list_loaded().is_empty());
        assert!(runtime.get_loaded("babel").is_none());

        let srt_bytes = b"1\n00:00:01,000 --> 00:00:03,000\nFear is the mind-killer.\n";
        let resolver = Arc::new(ScriptedResolver::new(vec![
            ("api.opensubtitles.com", vec![public_addr()]),
            ("dl.opensubtitles.com", vec![public_addr()]),
        ]));
        let transport = Arc::new(ScriptedTransport::new(vec![
            Ok(RawHttpResponse {
                status: 200,
                location: None,
                content_length: None,
                headers: vec![],
                body: serde_json::json!({
                    "data": [{
                        "attributes": {
                            "language": "en",
                            "download_count": 500,
                            "moviehash_match": true,
                            "hearing_impaired": false,
                            "foreign_parts_only": false,
                            "files": [{ "file_id": 777, "file_name": "Dune.2021.1080p.en.srt" }]
                        }
                    }]
                })
                .to_string()
                .into_bytes(),
            }),
            Ok(RawHttpResponse {
                status: 200,
                location: None,
                content_length: None,
                headers: vec![],
                body: serde_json::json!({
                    "link": "https://dl.opensubtitles.com/en/download/777.srt"
                })
                .to_string()
                .into_bytes(),
            }),
            Ok(RawHttpResponse {
                status: 200,
                location: None,
                content_length: Some(srt_bytes.len() as u64),
                headers: vec![],
                body: srt_bytes.to_vec(),
            }),
        ]));
        let fetcher = SafeHttpFetcher {
            db: db.clone(),
            redactor: Arc::new(Mutex::new(Redactor::new())),
            resolver,
            transport: transport.clone(),
            cache: AsyncMutex::new(HashMap::new()),
            buckets: AsyncMutex::new(HashMap::new()),
            cache_ttl: Duration::from_secs(60),
            request_timeout: Duration::from_secs(5),
            retry_base_delay: Duration::from_millis(1),
        };

        let media_plugin = |name: &str| PluginConfig {
            name: name.into(),
            path: std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("../../plugins/{name}/{name}.wasm")),
            enabled: true,
            settings: BTreeMap::new(),
            grants: Default::default(),
        };
        let kino = media_plugin("kino");
        let saga = media_plugin("saga");
        let check_types = |expected: &[&str]| {
            let providers = runtime.sidecar_providers();
            assert_eq!(providers[0].capability.media_types, ["movie", "show"]);
            assert_eq!(providers[0].effective_media_types, expected);
            let babel = runtime
                .plugin_statuses()
                .into_iter()
                .find(|p| p.name == "babel")
                .unwrap();
            assert_eq!(babel.effective_media_types.unwrap(), expected);
        };
        check_types(&[]);
        runtime.load_plugin(&kino, &BTreeMap::new()).await?;
        runtime.load_plugin(&saga, &BTreeMap::new()).await?;
        check_types(&["movie", "show"]);
        assert!(runtime.unload_plugin("kino"));
        check_types(&["show"]);

        // A second movie plugin must never reactivate Kino's retained records.
        let mut other = kino.clone();
        other.name = "alternate".into();
        other.path = tmp.join("alternate.wasm");
        std::fs::copy(&kino.path, &other.path)?;
        let manifest = std::fs::read_to_string(kino.path.with_file_name("plugin.toml"))?;
        std::fs::write(
            tmp.join("plugin.toml"),
            manifest.replace("kino", "alternate"),
        )?;
        runtime.load_plugin(&other, &BTreeMap::new()).await?;
        check_types(&["movie", "show"]);
        use crate::plugin::sidecar::{fetch_for_library_file, fetch_for_media_item};
        let manual =
            fetch_for_media_item(&db, &runtime, &fetcher, media.id, Some("babel"), &[]).await?;
        let automatic = fetch_for_library_file(&db, &runtime, &fetcher, file_id, None, &[]).await?;
        assert!(manual.is_empty() && automatic.is_empty());
        assert!(transport.calls.lock().unwrap().is_empty());
        assert!(db.list_sidecar_fetches_for_file(file_id).await?.is_empty());

        runtime.load_plugin(&kino, &BTreeMap::new()).await?;
        check_types(&["movie", "show"]);
        // Retire either dependency while the host is waiting on provider HTTP.
        for name in ["kino", "babel"] {
            let (started, ready) = tokio::sync::oneshot::channel();
            *transport.block_next.lock().unwrap() = Some(started);
            let pending = fetch_for_media_item(&db, &runtime, &fetcher, media.id, None, &[]);
            tokio::pin!(pending);
            tokio::select! {
                result = &mut pending => panic!("unexpected early result: {result:?}"),
                result = tokio::time::timeout(Duration::from_secs(10), ready) => result??,
            }
            if name == "kino" {
                assert!(runtime.unload_plugin(name));
                runtime.load_plugin(&kino, &BTreeMap::new()).await?;
            } else {
                runtime.load_plugin(&pcfg, &secrets).await?;
            }
            let result = tokio::time::timeout(Duration::from_secs(1), pending).await?;
            if name == "kino" {
                assert!(result.is_err());
            } else {
                assert!(result?.is_empty());
            }
            assert!(runtime.get_loaded("saga").is_some());
            assert!(db.list_sidecar_fetches_for_file(file_id).await?.is_empty());
            assert!(!movie_folder.join("Dune.2021.1080p.en.srt").exists());
        }
        // Exercise both a denied request and a clean miss using the real
        // component. Neither instance has credentials for OpenSubtitles.
        use crate::intent::{Dispatcher, FetchSubtitles, Target};
        let manifest = std::fs::read_to_string(pcfg.path.with_file_name("plugin.toml"))?;
        for name in ["offline", "unconfigured"] {
            let dir = tmp.join(name);
            std::fs::create_dir_all(&dir)?;
            let mut provider = pcfg.clone();
            provider.name = name.into();
            provider.grants = Default::default();
            if name == "unconfigured" {
                provider.grants.http_hosts = vec!["api.opensubtitles.com".into()];
            }
            provider.path = dir.join("provider.wasm");
            std::fs::copy(&pcfg.path, &provider.path)?;
            std::fs::write(dir.join("plugin.toml"), manifest.replace("babel", name))?;
            runtime.load_plugin(&provider, &BTreeMap::new()).await?;
        }
        let priority = ["disabled", "offline", "unconfigured"].map(String::from);
        let dispatcher = Dispatcher::new(&db, &runtime, &fetcher, &priority);
        let reports = dispatcher
            .dispatch(FetchSubtitles {
                target: Target::Media(media.id),
                plugin: Some("offline"),
                languages: &["en".into()],
            })
            .await?;
        assert_eq!(reports.len(), 1);
        assert_eq!(reports[0].status, "failed");
        assert!(transport.calls.lock().unwrap().is_empty());
        let reports = dispatcher
            .dispatch(FetchSubtitles {
                target: Target::Imported(file_id),
                plugin: None,
                languages: &["en".into()],
            })
            .await?;
        assert_eq!(reports.len(), 3);
        assert_eq!(reports[0].plugin, "offline");
        assert_eq!(reports[0].status, "failed");
        assert_eq!(reports[1].plugin, "unconfigured");
        assert_eq!(reports[1].status, "missing");
        assert_eq!(reports[2].plugin, "babel");
        assert_eq!(reports[2].status, "downloaded");
        assert!(
            dispatcher
                .dispatch(FetchSubtitles {
                    target: Target::Media(media.id),
                    plugin: None,
                    languages: &["EN".into()],
                })
                .await?
                .is_empty()
        );
        let sub_path = movie_folder.join("Dune.2021.1080p.en.srt");
        assert_eq!(std::fs::read(&sub_path)?, srt_bytes);

        let rows = db.list_sidecar_fetches_for_file(file_id).await?;
        assert_eq!(rows.len(), 3);
        assert!(
            rows.iter()
                .any(|r| r.plugin_name == "offline" && r.status == "failed")
        );
        assert!(
            rows.iter()
                .any(|r| r.plugin_name == "unconfigured" && r.status == "missing")
        );
        assert!(
            rows.iter().any(|r| r.plugin_name == "babel"
                && r.status == "downloaded"
                && r.language == "en")
        );

        let calls = transport.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        assert_eq!(calls[0].method, reqwest::Method::GET);
        assert!(calls[0].url.contains("moviehash="));
        assert_eq!(calls[1].method, reqwest::Method::POST);
        assert_eq!(calls[2].method, reqwest::Method::GET);
        assert!(calls[2].headers.get("api-key").is_none());

        let _ = std::fs::remove_dir_all(&tmp);
        Ok(())
    }

    #[tokio::test]
    async fn supports_multi_credentials_json_form_session_bearer_cookies_and_resp_headers() {
        let resolver = Arc::new(ScriptedResolver::new(vec![(
            "api.example.org",
            vec![public_addr()],
        )]));
        let transport = Arc::new(ScriptedTransport::new(vec![
            Ok(RawHttpResponse {
                status: 200,
                location: None,
                content_length: None,
                headers: vec![("set-cookie".into(), "sid=abc123; HttpOnly".into())],
                body: br#"{"token":"jwt-xyz"}"#.to_vec(),
            }),
            Ok(RawHttpResponse {
                status: 200,
                location: None,
                content_length: None,
                headers: vec![("content-type".into(), "text/plain".into())],
                body: b"ok".to_vec(),
            }),
            Ok(RawHttpResponse {
                status: 200,
                location: None,
                content_length: None,
                headers: vec![],
                body: b"form-ok".to_vec(),
            }),
        ]));
        let fetcher = test_fetcher(resolver, transport.clone()).await;
        let mut policy = test_policy("api.example.org");
        policy.credentials.insert(
            "api_key".into(),
            EffectiveCredential {
                attach: CredentialAttachment::Header("Api-Key".into()),
                secret: SecretString::new("k-1"),
            },
        );
        policy.credentials.insert(
            "user".into(),
            EffectiveCredential {
                attach: CredentialAttachment::JsonField("username".into()),
                secret: SecretString::new("alice"),
            },
        );
        policy.credentials.insert(
            "pass".into(),
            EffectiveCredential {
                attach: CredentialAttachment::JsonField("password".into()),
                secret: SecretString::new("s3cr3t"),
            },
        );
        policy.credentials.insert(
            "form_pass".into(),
            EffectiveCredential {
                attach: CredentialAttachment::FormField("p".into()),
                secret: SecretString::new("a&b"),
            },
        );

        let r1 = fetcher
            .execute_all(
                &policy,
                vec![HttpRequest {
                    id: 1,
                    method: HttpMethod::Post,
                    url: "https://api.example.org/login".into(),
                    headers: vec![("Content-Type".into(), "application/json".into())],
                    body: Some(br#"{"extra":1}"#.to_vec()),
                    credential: Some("api_key".into()),
                    extra_credentials: vec!["user".into(), "pass".into()],
                    session_bearer: None,
                    cookies: vec![],
                }],
            )
            .await;
        assert_eq!(r1[0].status, 200);
        assert_eq!(
            r1[0].headers,
            vec![("set-cookie".into(), "sid=abc123; HttpOnly".into())]
        );

        let r2 = fetcher
            .execute_all(
                &policy,
                vec![HttpRequest {
                    id: 2,
                    method: HttpMethod::Get,
                    url: "https://api.example.org/download".into(),
                    headers: vec![],
                    body: None,
                    credential: None,
                    extra_credentials: vec![],
                    session_bearer: Some("jwt-xyz".into()),
                    cookies: vec![("sid".into(), "abc123".into())],
                }],
            )
            .await;
        assert_eq!(r2[0].status, 200);

        let r3 = fetcher
            .execute_all(
                &policy,
                vec![HttpRequest {
                    id: 3,
                    method: HttpMethod::Post,
                    url: "https://api.example.org/form".into(),
                    headers: vec![],
                    body: Some(b"u=bob".to_vec()),
                    credential: Some("form_pass".into()),
                    extra_credentials: vec![],
                    session_bearer: None,
                    cookies: vec![],
                }],
            )
            .await;
        assert_eq!(r3[0].status, 200);

        let bad_cookie = fetcher
            .execute_all(
                &policy,
                vec![HttpRequest {
                    id: 4,
                    method: HttpMethod::Get,
                    url: "https://api.example.org/bad".into(),
                    headers: vec![],
                    body: None,
                    credential: None,
                    extra_credentials: vec![],
                    session_bearer: None,
                    cookies: vec![("sid".into(), "bad\r\nEvil: 1".into())],
                }],
            )
            .await;
        assert_eq!(bad_cookie[0].error, Some(FetchError::Blocked));

        let calls = transport.calls.lock().unwrap();
        assert_eq!(calls.len(), 3);
        let login_json: serde_json::Value =
            serde_json::from_slice(calls[0].body.as_deref().unwrap()).unwrap();
        assert_eq!(login_json["extra"], 1);
        assert_eq!(login_json["username"], "alice");
        assert_eq!(login_json["password"], "s3cr3t");
        assert_eq!(calls[0].headers["api-key"], "k-1");
        assert_eq!(calls[1].headers[AUTHORIZATION], "Bearer jwt-xyz");
        assert_eq!(calls[1].headers[reqwest::header::COOKIE], "sid=abc123");
        assert_eq!(calls[2].body.as_deref(), Some(b"u=bob&p=a%26b".as_slice()));
    }
}
