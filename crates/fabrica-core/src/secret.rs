use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use regex::Regex;
use std::fmt;
use std::sync::LazyLock;
use url::form_urlencoded;
use zeroize::{Zeroize, ZeroizeOnDrop};

pub const REDACTED: &str = "[REDACTED]";

/// Wrapper type enforcing ADR 0003 / ADR 0005 secret hygiene:
/// redacted `Debug`, intentionally no `Display`, and memory zeroized on drop.
#[derive(Clone, PartialEq, Eq, Zeroize, ZeroizeOnDrop)]
pub struct SecretString(String);

impl SecretString {
    pub fn new(value: impl Into<String>) -> Self {
        Self(value.into())
    }

    pub fn expose(&self) -> &str {
        &self.0
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    pub fn len(&self) -> usize {
        self.0.len()
    }
}

impl fmt::Debug for SecretString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(REDACTED)
    }
}

impl From<String> for SecretString {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

impl From<&str> for SecretString {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

static TOKEN_PATTERNS: LazyLock<Vec<Regex>> = LazyLock::new(|| {
    vec![
        // GitHub tokens (classic, OAuth, user-to-server, installation, refresh, fine-grained)
        Regex::new(r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9_]{10,}\b").expect("valid regex"),
        Regex::new(r"\bgithub_pat_[A-Za-z0-9_]{10,}\b").expect("valid regex"),
        // Authorization headers
        Regex::new(r"(?i)(Authorization\s*:\s*(?:Bearer|Basic|token)\s+)[^\s\r\n]+")
            .expect("valid regex"),
        // Embedded URL credentials such as https://x-access-token:<tok>@github.com
        Regex::new(r"(?i)(x-access-token:)[^\s@/\r\n]+").expect("valid regex"),
        // PEM private key blocks
        Regex::new(
            r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
        )
        .expect("valid regex"),
    ]
});

/// Central redactor implementing ADR 0003 Layers 2 & 3:
/// exact/encoded registered secret values plus pattern-based scrubbing.
#[derive(Default, Clone)]
pub struct SecretRedactor {
    needles: Vec<String>,
}

impl fmt::Debug for SecretRedactor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SecretRedactor")
            .field("registered_patterns", &self.needles.len())
            .finish()
    }
}

impl SecretRedactor {
    pub fn new() -> Self {
        Self::default()
    }

    /// Registers a secret string and, when length >= 8, its URL-encoded and base64 forms.
    pub fn register(&mut self, secret: &SecretString) {
        self.register_str(secret.expose());
    }

    /// Registers a raw secret value (empty values are ignored).
    pub fn register_str(&mut self, raw: &str) {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return;
        }
        self.push_unique(trimmed.to_string());

        if trimmed.len() >= 8 {
            let url_encoded: String = form_urlencoded::byte_serialize(trimmed.as_bytes()).collect();
            if url_encoded != trimmed {
                self.push_unique(url_encoded);
            }
            self.push_unique(STANDARD.encode(trimmed.as_bytes()));
            self.push_unique(URL_SAFE.encode(trimmed.as_bytes()));
            self.push_unique(URL_SAFE_NO_PAD.encode(trimmed.as_bytes()));
        }

        // Longest needles first so overlapping substrings don't partially leak.
        self.needles.sort_by_key(|n| std::cmp::Reverse(n.len()));
    }

    /// Registers values from an environment lookup for the standard ADR 0003 secret env vars
    /// plus any repository-configured `observability.extra_secret_env_vars`.
    pub fn register_from_env<F>(&mut self, extra_vars: &[String], mut lookup: F)
    where
        F: FnMut(&str) -> Option<String>,
    {
        const STANDARD_VARS: [&str; 8] = [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "COPILOT_GITHUB_TOKEN",
            "COPILOT_PROVIDER_API_KEY",
            "COPILOT_PROVIDER_BEARER_TOKEN",
            "OTEL_EXPORTER_OTLP_HEADERS",
            "FABRICA_GITHUB_READ_TOKEN",
            "FABRICA_TELEMETRY_INGEST_TOKEN",
        ];

        for var in STANDARD_VARS {
            if let Some(val) = lookup(var) {
                if var == "OTEL_EXPORTER_OTLP_HEADERS" {
                    // OTLP headers are formatted as key=value,key2=value2
                    for pair in val.split(',') {
                        if let Some((_, header_val)) = pair.split_once('=') {
                            self.register_str(header_val);
                        }
                    }
                }
                self.register_str(&val);
            }
        }

        for var in extra_vars {
            if let Some(val) = lookup(var) {
                self.register_str(&val);
            }
        }
    }

    fn push_unique(&mut self, candidate: String) {
        if !candidate.is_empty() && !self.needles.contains(&candidate) {
            self.needles.push(candidate);
        }
    }

    pub fn redact(&self, input: &str) -> String {
        let mut out = input.to_string();

        for needle in &self.needles {
            if out.contains(needle) {
                out = out.replace(needle, REDACTED);
            }
        }

        // Pattern-based scrubbing (Layer 3)
        for (idx, pattern) in TOKEN_PATTERNS.iter().enumerate() {
            match idx {
                2 | 3 => {
                    out = pattern
                        .replace_all(&out, format!("$1{REDACTED}"))
                        .into_owned();
                }
                _ => {
                    out = pattern.replace_all(&out, REDACTED).into_owned();
                }
            }
        }

        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secret_string_debug_is_redacted() {
        let secret = SecretString::new("super-secret-value");
        assert_eq!(format!("{secret:?}"), "[REDACTED]");
        assert_eq!(secret.expose(), "super-secret-value");
    }

    #[test]
    fn redactor_scrubs_exact_encoded_and_pattern_secrets() {
        let mut redactor = SecretRedactor::new();
        let raw = "my+secret/token=12345";
        redactor.register(&SecretString::new(raw));

        let b64 = STANDARD.encode(raw.as_bytes());
        let url_enc: String = form_urlencoded::byte_serialize(raw.as_bytes()).collect();
        let input = format!(
            "raw={raw} b64={b64} url={url_enc} gh=ghp_abcdefghijklmnopqrstuvwxyz123456 \
             pat=github_pat_11AAAAAA_BBBBBBBBBBBBB auth='Authorization: Bearer xyz123' \
             git=https://x-access-token:ghs_secret123456@github.com/o/r \
             key=-----BEGIN RSA PRIVATE KEY-----\nabc\n-----END RSA PRIVATE KEY-----"
        );

        let cleaned = redactor.redact(&input);
        assert!(!cleaned.contains(raw));
        assert!(!cleaned.contains(&b64));
        assert!(!cleaned.contains(&url_enc));
        assert!(!cleaned.contains("ghp_"));
        assert!(!cleaned.contains("github_pat_"));
        assert!(!cleaned.contains("xyz123"));
        assert!(!cleaned.contains("ghs_secret123456"));
        assert!(!cleaned.contains("BEGIN RSA PRIVATE KEY"));
        assert!(cleaned.contains("Authorization: Bearer [REDACTED]"));
        assert!(cleaned.contains("x-access-token:[REDACTED]@github.com"));
    }

    #[test]
    fn register_from_env_includes_telemetry_ingest_token() {
        let mut redactor = SecretRedactor::new();
        redactor.register_from_env(&[], |key| match key {
            "FABRICA_TELEMETRY_INGEST_TOKEN" => Some("ingest-secret-token-xyz".to_string()),
            _ => None,
        });
        let cleaned = redactor.redact("leaked ingest-secret-token-xyz in error");
        assert!(!cleaned.contains("ingest-secret-token-xyz"));
        assert!(cleaned.contains(REDACTED));
    }
}
