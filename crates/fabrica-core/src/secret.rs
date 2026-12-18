use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD};
use regex::Regex;
use std::fmt;
use std::sync::LazyLock;
use url::form_urlencoded;
use zeroize::{Zeroize, ZeroizeOnDrop};

pub const REDACTED: &str = "[REDACTED]";
pub const TELEMETRY_READ_TOKEN_ENV: &str = "FABRICA_TELEMETRY_READ_TOKEN";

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

static TOKEN_PATTERNS: LazyLock<Vec<(Regex, String)>> = LazyLock::new(|| {
    let keep_group1 = format!("${{1}}{REDACTED}");
    let keep_group1_at = format!("${{1}}{REDACTED}@");
    vec![
        // GitHub tokens (classic, OAuth, user-to-server, installation, refresh, fine-grained)
        (
            Regex::new(r"\b(?:ghp|gho|ghu|ghs|ghr)_[A-Za-z0-9_]{10,}\b").expect("valid regex"),
            REDACTED.to_string(),
        ),
        (
            Regex::new(r"\bgithub_pat_[A-Za-z0-9_]{10,}\b").expect("valid regex"),
            REDACTED.to_string(),
        ),
        // Authorization headers
        (
            Regex::new(r"(?i)(Authorization\s*:\s*(?:Bearer|Basic|token)\s+)[^\s\r\n]+")
                .expect("valid regex"),
            keep_group1.clone(),
        ),
        // Embedded URL credentials such as https://x-access-token:<tok>@github.com (and bare form)
        (
            Regex::new(r"(?i)(x-access-token:)[^\s@/\r\n]+").expect("valid regex"),
            keep_group1.clone(),
        ),
        // Generic URL userinfo credentials across database and HTTP schemes (scheme://user:pass@)
        (
            Regex::new(r#"(?i)([a-z][a-z0-9+.-]*://[^/\s:@?#"'<>]*:)[^\s/?#"'<>]+@"#)
                .expect("valid regex"),
            keep_group1_at,
        ),
        // URL password query parameter (e.g., postgres://user@host/db?password=secret)
        (
            Regex::new(r#"(?i)([a-z][a-z0-9+.-]*://[^\s"'<>#]*[?&]password=)[^&\s"'<>#]+"#)
                .expect("valid regex"),
            keep_group1,
        ),
        // PEM private key blocks
        (
            Regex::new(
                r"(?s)-----BEGIN [A-Z0-9 ]*PRIVATE KEY-----.*?-----END [A-Z0-9 ]*PRIVATE KEY-----",
            )
            .expect("valid regex"),
            REDACTED.to_string(),
        ),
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

    /// Extracts and registers embedded credentials (userinfo password and `password`
    /// query parameter) from a URL such as a PostgreSQL or HTTP DSN.
    ///
    /// Registers both raw (as written in the URL) and percent-decoded password values so
    /// driver errors echoing either form are redacted. Non-URL paths and URLs without
    /// embedded passwords are ignored.
    pub fn register_url_credentials(&mut self, raw_url: &str) {
        let trimmed = raw_url.trim();
        if trimmed.is_empty() || !trimmed.contains("://") {
            return;
        }

        let mut found_userinfo_password = false;
        if let Ok(parsed) = url::Url::parse(trimmed) {
            if let Some(password) = parsed.password() {
                found_userinfo_password = true;
                self.register_url_password(password);
            }
            for (key, value) in parsed.query_pairs() {
                if key.eq_ignore_ascii_case("password") {
                    self.register_str(&value);
                }
            }
        }

        // Fallback extraction for malformed URLs (e.g., invalid port, empty host, or
        // unescaped '@' in the password) where `url::Url::parse` fails or cannot parse userinfo.
        if !found_userinfo_password && let Some((_, rest)) = trimmed.split_once("://") {
            let authority = rest.split(['/', '?', '#']).next().unwrap_or("");
            if let Some((userinfo, _)) = authority.rsplit_once('@')
                && let Some((_, password)) = userinfo.split_once(':')
            {
                self.register_url_password(password);
            }
            if let Some((_, after_q)) = rest.split_once('?') {
                let query = after_q.split('#').next().unwrap_or("");
                for (key, value) in form_urlencoded::parse(query.as_bytes()) {
                    if key.eq_ignore_ascii_case("password") {
                        self.register_str(&value);
                    }
                }
            }
        }
    }

    fn register_url_password(&mut self, raw_password: &str) {
        self.register_str(raw_password);
        if let Some(decoded) = percent_decode_utf8(raw_password)
            && decoded != raw_password
        {
            self.register_str(&decoded);
        }
    }

    /// Registers values from an environment lookup for the standard ADR 0003 secret env vars
    /// plus any repository-configured `observability.extra_secret_env_vars`.
    pub fn register_from_env<F>(&mut self, extra_vars: &[String], mut lookup: F)
    where
        F: FnMut(&str) -> Option<String>,
    {
        const STANDARD_VARS: [&str; 9] = [
            "GH_TOKEN",
            "GITHUB_TOKEN",
            "COPILOT_GITHUB_TOKEN",
            "COPILOT_PROVIDER_API_KEY",
            "COPILOT_PROVIDER_BEARER_TOKEN",
            "OTEL_EXPORTER_OTLP_HEADERS",
            "FABRICA_GITHUB_READ_TOKEN",
            "FABRICA_TELEMETRY_INGEST_TOKEN",
            TELEMETRY_READ_TOKEN_ENV,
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

        if let Some(val) = lookup("FABRICA_TELEMETRY_DATABASE_URL") {
            self.register_url_credentials(&val);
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
        for (pattern, replacement) in TOKEN_PATTERNS.iter() {
            out = pattern.replace_all(&out, replacement.as_str()).into_owned();
        }

        out
    }
}

fn percent_decode_utf8(input: &str) -> Option<String> {
    if !input.contains('%') {
        return None;
    }
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%'
            && i + 2 < bytes.len()
            && let (Some(hi), Some(lo)) = (hex_nibble(bytes[i + 1]), hex_nibble(bytes[i + 2]))
        {
            out.push((hi << 4) | lo);
            i += 3;
            continue;
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8(out).ok()
}

const fn hex_nibble(byte: u8) -> Option<u8> {
    match byte {
        b'0'..=b'9' => Some(byte - b'0'),
        b'a'..=b'f' => Some(byte - b'a' + 10),
        b'A'..=b'F' => Some(byte - b'A' + 10),
        _ => None,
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

    #[test]
    fn redactor_scrubs_database_and_http_url_userinfo_credentials() {
        let redactor = SecretRedactor::new();
        let cases = [
            (
                "postgres://admin:pg-secret-123@db.example.com:5432/telemetry",
                "postgres://admin:[REDACTED]@db.example.com:5432/telemetry",
                "pg-secret-123",
            ),
            (
                "postgresql://svc:p%40ss%2Fword@db.internal:5432/fabrica?sslmode=require",
                "postgresql://svc:[REDACTED]@db.internal:5432/fabrica?sslmode=require",
                "p%40ss%2Fword",
            ),
            (
                "https://alice:http-secret-456@api.example.com/v1/resource",
                "https://alice:[REDACTED]@api.example.com/v1/resource",
                "http-secret-456",
            ),
            (
                "http://bot:pass:with:colons@127.0.0.1:8080/health",
                "http://bot:[REDACTED]@127.0.0.1:8080/health",
                "pass:with:colons",
            ),
            (
                "postgres://admin:p@ssword@db.example.com:5432/telemetry",
                "postgres://admin:[REDACTED]@db.example.com:5432/telemetry",
                "p@ssword",
            ),
            (
                "redis://:redis-secret-789@cache.internal:6379/0",
                "redis://:[REDACTED]@cache.internal:6379/0",
                "redis-secret-789",
            ),
            (
                "mongodb+srv://app:mongo-secret@cluster0.example.net/fabrica",
                "mongodb+srv://app:[REDACTED]@cluster0.example.net/fabrica",
                "mongo-secret",
            ),
            (
                "postgres://admin@db.example.com:5432/telemetry?sslmode=require&password=query-secret-999&connect_timeout=5",
                "postgres://admin@db.example.com:5432/telemetry?sslmode=require&password=[REDACTED]&connect_timeout=5",
                "query-secret-999",
            ),
        ];

        for (input, expected, secret) in cases {
            let cleaned = redactor.redact(input);
            assert!(
                !cleaned.contains(secret),
                "secret '{secret}' leaked in '{cleaned}' for input '{input}'"
            );
            assert_eq!(cleaned, expected, "unexpected output for '{input}'");
            assert_eq!(
                redactor.redact(&cleaned),
                cleaned,
                "redaction must be idempotent for '{input}'"
            );
        }

        // URLs without embedded passwords must remain intact.
        for benign in [
            "http://127.0.0.1:8080/v1/health",
            "https://example.com:8443/users/alice@example.com",
            "https://example.com:8443?email=alice@example.com",
            "postgres://admin@db.example.com:5432/telemetry",
            "sqlite:///var/lib/fabrica/telemetry.db",
        ] {
            assert_eq!(
                redactor.redact(benign),
                benign,
                "benign URL should not be modified: '{benign}'"
            );
        }
    }

    #[test]
    fn register_url_credentials_scrubs_raw_decoded_malformed_and_query_passwords() {
        let mut redactor = SecretRedactor::new();
        redactor.register_url_credentials(
            "postgresql://svc:p%40ss%2Fword%2B1@db.example.com:5432/telemetry",
        );
        redactor.register_url_credentials(
            "postgres://admin:malformed-pg-pw@db.example.com:notaport/telemetry",
        );
        redactor.register_url_credentials(
            "postgres://admin@db.example.com:5432/telemetry?sslmode=require&password=query-pg-secret",
        );
        // Benign paths and passwordless URLs must not register false-positive needles.
        redactor.register_url_credentials("./fabrica-telemetry.db");
        redactor.register_url_credentials("sqlite:///tmp/telemetry.db");
        redactor.register_url_credentials("postgres://admin@db.example.com:5432/telemetry");

        let msg = "driver echoed p%40ss%2Fword%2B1 and p@ss/word+1 and malformed-pg-pw and query-pg-secret for admin on ./fabrica-telemetry.db";
        let cleaned = redactor.redact(msg);
        assert!(!cleaned.contains("p%40ss%2Fword%2B1"));
        assert!(!cleaned.contains("p@ss/word+1"));
        assert!(!cleaned.contains("malformed-pg-pw"));
        assert!(!cleaned.contains("query-pg-secret"));
        assert!(cleaned.contains("admin"));
        assert!(cleaned.contains("./fabrica-telemetry.db"));
    }

    #[test]
    fn register_from_env_includes_read_token_and_database_url_password() {
        let mut redactor = SecretRedactor::new();
        redactor.register_from_env(&[], |key| match key {
            "FABRICA_TELEMETRY_READ_TOKEN" => Some("read-secret-token-abc".to_string()),
            "FABRICA_TELEMETRY_DATABASE_URL" => {
                Some("postgres://admin:env-db-secret-999@db.example.com:5432/telemetry".to_string())
            }
            _ => None,
        });
        let cleaned = redactor.redact(
            "auth failed read-secret-token-abc db password env-db-secret-999 for user admin",
        );
        assert!(!cleaned.contains("read-secret-token-abc"));
        assert!(!cleaned.contains("env-db-secret-999"));
        assert!(cleaned.contains("admin"));
    }
}
