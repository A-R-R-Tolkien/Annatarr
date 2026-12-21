//! API key types, generation, SHA-256 hashing, header extraction, and authorization checks.

use std::fmt;
use std::str::FromStr;

use anyhow::{Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const KEY_PREFIX_TAG: &str = "ann_";
const KEY_PREFIX_LEN: usize = 12; // "ann_" + 8 hex chars
const MAX_NAME_LEN: usize = 100;
const MAX_KEY_BYTES: usize = 512;

/// Access scope granted to an API key.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ApiKeyScope {
    /// Permits `GET` and `HEAD` requests only.
    #[default]
    Read,
    /// Permits all API operations except API key management.
    Full,
}

impl ApiKeyScope {
    /// Returns the lowercase string representation stored in SQLite.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Read => "read",
            Self::Full => "full",
        }
    }
}

impl fmt::Display for ApiKeyScope {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ApiKeyScope {
    type Err = anyhow::Error;

    fn from_str(s: &str) -> Result<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "read" => Ok(Self::Read),
            "full" => Ok(Self::Full),
            other => bail!("invalid API key scope '{other}' (expected 'read' or 'full')"),
        }
    }
}

/// Public metadata for a stored API key (never includes the plaintext key or hash).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApiKeyInfo {
    /// Primary key.
    pub id: i64,
    /// Human-readable label.
    pub name: String,
    /// Short non-secret prefix (e.g. `ann_1a2b3c4d`) for identification.
    pub key_prefix: String,
    /// Granted scope (`read` or `full`).
    pub scope: ApiKeyScope,
    /// RFC 3339 creation timestamp.
    pub created_at: String,
    /// RFC 3339 timestamp of the most recent successful authentication.
    pub last_used_at: Option<String>,
    /// RFC 3339 timestamp when revoked, if revoked.
    pub revoked_at: Option<String>,
}

/// Response returned once when creating a new API key, including its plaintext secret.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreatedApiKey {
    /// Stored metadata for the newly created key.
    #[serde(flatten)]
    pub key: ApiKeyInfo,
    /// Plaintext API key (shown once and never stored).
    pub secret: String,
}

/// Request payload for `POST /api/v1/api-keys`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateApiKeyRequest {
    /// Human-readable label.
    pub name: String,
    /// Access scope (`read` by default).
    #[serde(default)]
    pub scope: ApiKeyScope,
}

/// Request payload for `POST /api/v1/api-keys/verify`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyApiKeyRequest {
    /// Candidate plaintext API key to verify.
    pub key: String,
}

/// Verification result returned by `POST /api/v1/api-keys/verify`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct VerifyApiKeyResponse {
    /// Whether the key matched an active (non-revoked) record.
    pub valid: bool,
    /// Key ID when valid.
    pub id: Option<i64>,
    /// Key name when valid.
    pub name: Option<String>,
    /// Key scope when valid.
    pub scope: Option<ApiKeyScope>,
}

impl VerifyApiKeyResponse {
    /// Builds an invalid verification result.
    pub fn invalid() -> Self {
        Self {
            valid: false,
            id: None,
            name: None,
            scope: None,
        }
    }
}

/// Trims and validates an API key display name.
pub fn validate_key_name(name: &str) -> Result<String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        bail!("API key name must not be empty");
    }
    if trimmed.chars().count() > MAX_NAME_LEN {
        bail!("API key name must be at most {MAX_NAME_LEN} characters");
    }
    if trimmed.chars().any(char::is_control) {
        bail!("API key name must not contain control characters");
    }
    Ok(trimmed.to_owned())
}

/// Generates a new `(full_secret, key_prefix, sha256_hash)` tuple.
pub fn generate_api_key() -> (String, String, String) {
    let raw = rand::random::<[u8; 32]>();
    let full = format!("{KEY_PREFIX_TAG}{}", hex::encode(raw));
    let prefix = full[..KEY_PREFIX_LEN].to_owned();
    let hash = hash_api_key(&full);
    (full, prefix, hash)
}

/// Computes the lowercase hex SHA-256 digest of a plaintext API key.
pub fn hash_api_key(raw: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(raw.as_bytes());
    hex::encode(hasher.finalize())
}

/// Checks whether a candidate key string is within acceptable length bounds.
pub fn is_valid_key_length(raw: &str) -> bool {
    !raw.is_empty() && raw.len() <= MAX_KEY_BYTES
}

/// Extracts a bearer or `X-Api-Key` token from request headers.
///
/// Query parameters are intentionally ignored so API keys are never logged in URLs.
pub fn extract_api_key<'a>(
    authorization: Option<&'a str>,
    x_api_key: Option<&'a str>,
) -> Option<&'a str> {
    if let Some(auth) = authorization {
        let trimmed = auth.trim();
        if trimmed.len() >= 7 && trimmed[..7].eq_ignore_ascii_case("bearer ") {
            let token = trimmed[7..].trim();
            if !token.is_empty() {
                return Some(token);
            }
        }
    }
    if let Some(key) = x_api_key {
        let trimmed = key.trim();
        if !trimmed.is_empty() {
            return Some(trimmed);
        }
    }
    None
}

/// Returns `true` if `path` targets the API key management endpoints.
pub fn is_key_management_path(path: &str) -> bool {
    path == "/api/v1/api-keys" || path.starts_with("/api/v1/api-keys/")
}

/// Authorizes an API-key-authenticated request against its scope and target path.
pub fn authorize_api_key_request(
    scope: ApiKeyScope,
    method: &str,
    path: &str,
) -> std::result::Result<(), (u16, &'static str)> {
    if is_key_management_path(path) {
        return Err((
            403,
            "API key management requires local or web session authentication",
        ));
    }
    if scope == ApiKeyScope::Read && !matches!(method, "GET" | "HEAD") {
        return Err((403, "insufficient scope: read-only API key"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn generated_key_has_expected_format_and_hash() {
        let (secret, prefix, hash) = generate_api_key();
        assert!(secret.starts_with("ann_"));
        assert_eq!(secret.len(), 68);
        assert_eq!(prefix, &secret[..12]);
        assert_eq!(hash.len(), 64);
        assert_eq!(hash, hash_api_key(&secret));
        assert!(secret[4..].bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()));
    }

    #[test]
    fn validate_key_name_checks_bounds_and_control_chars() {
        assert_eq!(validate_key_name("  Home Assistant  ").unwrap(), "Home Assistant");
        assert!(validate_key_name("").is_err());
        assert!(validate_key_name("   ").is_err());
        assert!(validate_key_name("bad\nname").is_err());
        assert!(validate_key_name(&"a".repeat(101)).is_err());
        assert!(validate_key_name(&"a".repeat(100)).is_ok());
    }

    #[test]
    fn extract_api_key_prefers_bearer_then_x_api_key() {
        assert_eq!(
            extract_api_key(Some("Bearer ann_abc"), Some("ann_other")),
            Some("ann_abc")
        );
        assert_eq!(
            extract_api_key(Some("bearer   ann_lower  "), None),
            Some("ann_lower")
        );
        assert_eq!(extract_api_key(None, Some("  ann_hdr  ")), Some("ann_hdr"));
        assert_eq!(
            extract_api_key(Some("Basic dXNlcjpwYXNz"), Some("ann_fallback")),
            Some("ann_fallback")
        );
        assert_eq!(extract_api_key(Some("Bearer   "), None), None);
        assert_eq!(extract_api_key(None, Some("   ")), None);
        assert_eq!(extract_api_key(None, None), None);
    }

    #[test]
    fn authorize_enforces_scope_and_blocks_key_management() {
        assert!(authorize_api_key_request(ApiKeyScope::Read, "GET", "/api/v1/health").is_ok());
        assert!(authorize_api_key_request(ApiKeyScope::Read, "HEAD", "/api/v1/media").is_ok());
        assert_eq!(
            authorize_api_key_request(ApiKeyScope::Read, "POST", "/api/v1/media")
                .unwrap_err()
                .0,
            403
        );
        assert!(authorize_api_key_request(ApiKeyScope::Full, "POST", "/api/v1/media").is_ok());
        assert!(authorize_api_key_request(ApiKeyScope::Full, "DELETE", "/api/v1/media/1").is_ok());
        for path in [
            "/api/v1/api-keys",
            "/api/v1/api-keys/",
            "/api/v1/api-keys/1/revoke",
            "/api/v1/api-keys/verify",
        ] {
            assert_eq!(
                authorize_api_key_request(ApiKeyScope::Full, "GET", path)
                    .unwrap_err()
                    .0,
                403
            );
        }
    }

    #[test]
    fn scope_parsing_and_display() {
        assert_eq!("read".parse::<ApiKeyScope>().unwrap(), ApiKeyScope::Read);
        assert_eq!("FULL".parse::<ApiKeyScope>().unwrap(), ApiKeyScope::Full);
        assert_eq!(ApiKeyScope::Read.to_string(), "read");
        assert_eq!(ApiKeyScope::Full.to_string(), "full");
        assert!("admin".parse::<ApiKeyScope>().is_err());
    }
}
