//! Secret resolution and log/URL redaction utilities.
//!
//! Secrets must never appear in configuration literals or in logs, database
//! audit rows, or plugin inputs. This module loads secrets exclusively from
//! environment variables or secret files and provides redaction helpers.

use std::collections::BTreeSet;
use std::fmt;
use std::path::Path;

use anyhow::{Context, Result, bail};
use url::Url;

/// A secret string whose [`fmt::Debug`] and [`fmt::Display`] implementations
/// always emit `[REDACTED]`.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretString(String);

impl SecretString {
    /// Creates a new `SecretString`.
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    /// Exposes the raw secret value for outbound authentication attachment only.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// Resolves a secret from either an environment variable or a file path.
///
/// Environment variables take precedence if both are unset/set validation is
/// handled by config validation; if a file is given, trailing newlines are trimmed.
pub fn resolve_secret(
    label: &str,
    env_var: Option<&str>,
    file_path: Option<&Path>,
) -> Result<Option<SecretString>> {
    if let Some(var) = env_var {
        match std::env::var(var) {
            Ok(val) => {
                let trimmed = val.trim().to_owned();
                if trimmed.is_empty() {
                    bail!("secret '{label}' from env var '{var}' is empty");
                }
                return Ok(Some(SecretString::new(trimmed)));
            }
            Err(std::env::VarError::NotPresent) => {
                if file_path.is_none() {
                    bail!("secret '{label}' requires env var '{var}', which is not set");
                }
            }
            Err(err) => {
                bail!("failed to read env var '{var}' for secret '{label}': {err}");
            }
        }
    }

    if let Some(path) = file_path {
        let content = std::fs::read_to_string(path).with_context(|| {
            format!(
                "failed to read secret file '{}' for '{label}'",
                path.display()
            )
        })?;
        let trimmed = content.trim_end_matches(['\r', '\n']).to_owned();
        if trimmed.is_empty() {
            bail!("secret '{label}' from file '{}' is empty", path.display());
        }
        return Ok(Some(SecretString::new(trimmed)));
    }

    Ok(None)
}

/// Stores known secret values and redacts them (along with sensitive query
/// parameters in URLs) before strings hit logs or audit tables.
#[derive(Clone, Default)]
pub struct Redactor {
    secrets: BTreeSet<String>,
}

impl Redactor {
    /// Creates an empty [`Redactor`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a secret so any occurrence in logged text or URLs is masked.
    pub fn register(&mut self, secret: &SecretString) {
        let val = secret.expose();
        if !val.is_empty() {
            self.secrets.insert(val.to_owned());
        }
    }

    /// Registers a raw secret string if non-empty.
    pub fn register_raw(&mut self, value: &str) {
        if !value.is_empty() {
            self.secrets.insert(value.to_owned());
        }
    }

    /// Redacts all registered secret values from an arbitrary string.
    pub fn redact_str(&self, input: &str) -> String {
        let mut out = input.to_owned();
        for secret in self.secrets.iter().rev() {
            if out.contains(secret) {
                out = out.replace(secret, "[REDACTED]");
            }
        }
        out
    }

    /// Redacts sensitive query parameters and registered secret values in a URL.
    pub fn redact_url(&self, raw_url: &str) -> String {
        let mut sanitized = if let Ok(mut parsed) = Url::parse(raw_url) {
            if parsed.password().is_some() {
                let _ = parsed.set_password(Some("REDACTED"));
            }
            let pairs: Vec<(String, String)> = parsed
                .query_pairs()
                .map(|(k, v)| {
                    if is_sensitive_param(&k) {
                        (k.into_owned(), "REDACTED".to_owned())
                    } else {
                        (k.into_owned(), v.into_owned())
                    }
                })
                .collect();
            if !pairs.is_empty() {
                let mut serializer = parsed.query_pairs_mut();
                serializer.clear();
                for (k, v) in pairs {
                    serializer.append_pair(&k, &v);
                }
            }
            parsed.to_string()
        } else {
            raw_url.to_owned()
        };

        sanitized = self.redact_str(&sanitized);
        sanitized
    }
}

fn is_sensitive_param(key: &str) -> bool {
    let lower = key.to_ascii_lowercase();
    matches!(
        lower.as_str(),
        "apikey"
            | "api_key"
            | "token"
            | "access_token"
            | "auth"
            | "key"
            | "password"
            | "passkey"
            | "secret"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_string_debug_and_display_are_redacted() {
        let s = SecretString::new("super-secret-value");
        assert_eq!(format!("{s}"), "[REDACTED]");
        assert_eq!(format!("{s:?}"), "[REDACTED]");
        assert_eq!(s.expose(), "super-secret-value");
    }

    #[test]
    fn redactor_masks_registered_secrets_and_query_keys() {
        let mut redactor = Redactor::new();
        redactor.register(&SecretString::new("tok_123456"));

        let masked = redactor
            .redact_url("https://indexer.example/api?t=tvsearch&apikey=my_secret_key&q=test");
        assert!(!masked.contains("my_secret_key"));
        assert!(masked.contains("apikey=REDACTED"));

        let text = redactor.redact_str("Authorization: Bearer tok_123456 failed");
        assert!(!text.contains("tok_123456"));
        assert!(text.contains("[REDACTED]"));
    }
}
