use chrono::{DateTime, TimeZone, Utc};
use std::collections::BTreeMap;
use std::time::Duration;
use url::Url;

/// Remaining primary rate-limit threshold at which adaptive backoff activates proactively.
pub const LOW_RATE_LIMIT_THRESHOLD: u32 = 25;
pub const DEFAULT_BASE_BACKOFF_MS: u64 = 500;
pub const MAX_ADAPTIVE_BACKOFF_SECONDS: u64 = 120;
/// Default page size used by GitHub REST list endpoints when `per_page` is omitted.
pub const DEFAULT_GITHUB_REST_PER_PAGE: usize = 30;

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RateLimitInfo {
    pub remaining: Option<u32>,
    pub reset_at: Option<DateTime<Utc>>,
    pub retry_after_seconds: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParsedHttpResponse {
    pub status_code: u16,
    pub headers: BTreeMap<String, String>,
    pub body: String,
    pub etag: Option<String>,
    pub server_date: Option<DateTime<Utc>>,
    pub rate_limit: RateLimitInfo,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HttpParseError {
    #[error("missing HTTP status line in gh api response")]
    MissingStatusLine,

    #[error("invalid HTTP status line: '{0}'")]
    InvalidStatusLine(String),
}

/// Validated `rel="next"` target parsed from one or more RFC 8288 HTTP `Link` headers.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ValidatedNextLink {
    /// Canonical absolute URL (fragment stripped) validated against the configured API base URL.
    pub url: String,
    /// Path relative to the configured API base path, plus optional query string (for `gh api`).
    pub endpoint: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HttpLinkError {
    #[error("empty rel=\"next\" URL in Link header")]
    EmptyNextUrl,

    #[error("invalid configured GitHub API base URL '{base_url}': {detail}")]
    InvalidApiBaseUrl { base_url: String, detail: String },

    #[error("configured GitHub API base URL '{0}' must be an http(s) URL with a host")]
    UnsupportedApiBaseUrl(String),

    #[error("rejected protocol-relative pagination Link URL '{0}'")]
    ProtocolRelativeUrl(String),

    #[error("invalid relative pagination Link URL '{url}': {detail}")]
    InvalidRelativeUrl { url: String, detail: String },

    #[error("invalid pagination Link URL '{url}': {detail}")]
    InvalidUrl { url: String, detail: String },

    #[error(
        "rejected cross-host or mismatched-origin pagination Link URL (expected origin '{expected_origin}')"
    )]
    OriginMismatch { expected_origin: String },

    #[error("rejected pagination Link URL outside configured API base path '{base_prefix}'")]
    OutsideBasePath { base_prefix: String },
}

/// Parses `gh api --include` raw stdout containing HTTP response headers and body.
/// Handles CRLF or LF delimiters, intermediate `100 Continue` / proxy headers,
/// `ETag`, `Date`, `X-RateLimit-Remaining`, `X-RateLimit-Reset`, and `Retry-After`.
///
/// `fallback_now` is used only when `Retry-After` is an HTTP-date and no `Date` header was
/// present in the response, keeping this Contract function free of system-clock I/O.
pub fn parse_gh_api_include_output(
    raw: &str,
    fallback_now: Option<DateTime<Utc>>,
) -> Result<ParsedHttpResponse, HttpParseError> {
    let mut remainder = raw;

    loop {
        let (header_block, body) = split_headers_and_body(remainder);
        let mut lines = header_block.lines();
        let status_line = lines
            .next()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .ok_or(HttpParseError::MissingStatusLine)?;

        let status_code = parse_status_code(status_line)?;

        // Skip interim 1xx status blocks or proxy CONNECT blocks if another HTTP block follows.
        if (100..200).contains(&status_code) && body.starts_with("HTTP/") {
            remainder = body;
            continue;
        }

        let mut headers = BTreeMap::new();
        for line in lines {
            let trimmed = line.trim_end_matches('\r');
            if let Some((name, val)) = trimmed.split_once(':') {
                let key = name.trim().to_ascii_lowercase();
                let value = val.trim().to_string();
                if key == "link" {
                    headers
                        .entry(key)
                        .and_modify(|existing: &mut String| {
                            existing.push_str(", ");
                            existing.push_str(&value);
                        })
                        .or_insert(value);
                } else {
                    headers.insert(key, value);
                }
            }
        }

        let etag = headers.get("etag").cloned();
        let server_date = headers.get("date").and_then(|d| parse_http_date(d));
        let remaining = headers
            .get("x-ratelimit-remaining")
            .and_then(|v| v.parse::<u32>().ok());
        let reset_at = headers
            .get("x-ratelimit-reset")
            .and_then(|v| v.parse::<i64>().ok())
            .and_then(|ts| Utc.timestamp_opt(ts, 0).single());
        let retry_after_seconds = headers
            .get("retry-after")
            .and_then(|v| parse_retry_after(v, server_date.or(fallback_now)));

        return Ok(ParsedHttpResponse {
            status_code,
            headers,
            body: body.to_string(),
            etag,
            server_date,
            rate_limit: RateLimitInfo {
                remaining,
                reset_at,
                retry_after_seconds,
            },
        });
    }
}

fn split_headers_and_body(raw: &str) -> (&str, &str) {
    if let Some(idx) = raw.find("\r\n\r\n") {
        (&raw[..idx], &raw[idx + 4..])
    } else if let Some(idx) = raw.find("\n\n") {
        (&raw[..idx], &raw[idx + 2..])
    } else {
        (raw, "")
    }
}

fn parse_status_code(status_line: &str) -> Result<u16, HttpParseError> {
    let mut parts = status_line.split_whitespace();
    let proto = parts.next().unwrap_or_default();
    if !proto.starts_with("HTTP/") {
        return Err(HttpParseError::InvalidStatusLine(status_line.to_string()));
    }
    parts
        .next()
        .and_then(|code| code.parse::<u16>().ok())
        .ok_or_else(|| HttpParseError::InvalidStatusLine(status_line.to_string()))
}

/// Parses an RFC 2822 / `IMF-fixdate` HTTP `Date` header (for example `Thu, 10 Dec 2026 21:00:00 GMT`).
pub fn parse_http_date(value: &str) -> Option<DateTime<Utc>> {
    let trimmed = value.trim();
    if let Ok(dt) = DateTime::parse_from_rfc2822(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(dt) = DateTime::parse_from_rfc3339(trimmed) {
        return Some(dt.with_timezone(&Utc));
    }
    // RFC 7231 IMF-fixdate with explicit GMT suffix if RFC2822 rejects anything
    if let Some(stripped) = trimmed.strip_suffix(" GMT") {
        let rfc2822 = format!("{stripped} +0000");
        if let Ok(dt) = DateTime::parse_from_rfc2822(&rfc2822) {
            return Some(dt.with_timezone(&Utc));
        }
    }
    None
}

fn parse_retry_after(value: &str, reference_now: Option<DateTime<Utc>>) -> Option<u64> {
    let trimmed = value.trim();
    if let Ok(secs) = trimmed.parse::<u64>() {
        return Some(secs);
    }
    let target = parse_http_date(trimmed)?;
    let now = reference_now?;
    let delta = target.signed_duration_since(now).num_seconds();
    Some(u64::try_from(delta.max(0)).unwrap_or(0))
}

/// Computes an adaptive jittered backoff duration when GitHub indicates rate limiting or low quota.
///
/// `jitter_unit` must be in `[0.0, 1.0)` (clamped defensively).
/// Returns `Some(delay)` if the caller should sleep before retrying or next poll.
pub fn compute_rate_limit_backoff(
    status_code: u16,
    rate_limit: &RateLimitInfo,
    now: DateTime<Utc>,
    attempt: u32,
    jitter_unit: f64,
) -> Option<Duration> {
    let jitter_milli = scale_jitter_ms(1000, jitter_unit);

    // 1. Explicit Retry-After always takes precedence (secondary or primary rate limit).
    if let Some(retry_after) = rate_limit.retry_after_seconds {
        let capped = retry_after.min(MAX_ADAPTIVE_BACKOFF_SECONDS);
        return Some(Duration::from_secs(capped) + Duration::from_millis(jitter_milli));
    }

    // 2. A secondary limit can return 429 while primary quota is still available.
    if rate_limit.remaining == Some(0) || status_code == 429 {
        if rate_limit.remaining.is_none_or(|remaining| remaining == 0)
            && let Some(reset_at) = rate_limit.reset_at
        {
            let until_reset = reset_at.signed_duration_since(now).num_seconds().max(1);
            let capped = u64::try_from(until_reset)
                .unwrap_or(MAX_ADAPTIVE_BACKOFF_SECONDS)
                .min(MAX_ADAPTIVE_BACKOFF_SECONDS);
            return Some(Duration::from_secs(capped) + Duration::from_millis(jitter_milli));
        }

        // Exponential equal-jitter backoff when the primary reset does not apply.
        let exp_ms = DEFAULT_BASE_BACKOFF_MS
            .saturating_mul(1u64 << attempt.min(8))
            .min(MAX_ADAPTIVE_BACKOFF_SECONDS * 1000);
        let half = exp_ms / 2;
        let extra = scale_jitter_ms(half, jitter_unit);
        return Some(Duration::from_millis(half + extra));
    }

    // 3. Proactive adaptive pacing when remaining quota drops below threshold.
    if let Some(remaining) = rate_limit.remaining
        && remaining <= LOW_RATE_LIMIT_THRESHOLD
    {
        let base_ms = if let Some(reset_at) = rate_limit.reset_at {
            let until_reset_ms = reset_at
                .signed_duration_since(now)
                .num_milliseconds()
                .max(1000);
            let per_req =
                u64::try_from(until_reset_ms).unwrap_or(1000) / u64::from(remaining.max(1));
            per_req.clamp(250, MAX_ADAPTIVE_BACKOFF_SECONDS * 1000)
        } else {
            let pressure = u64::from(LOW_RATE_LIMIT_THRESHOLD - remaining + 1);
            (DEFAULT_BASE_BACKOFF_MS * pressure).min(15_000)
        };
        let half = base_ms / 2;
        let extra = scale_jitter_ms(half, jitter_unit);
        return Some(Duration::from_millis(half + extra));
    }

    None
}

#[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
fn scale_jitter_ms(max_ms: u64, jitter_unit: f64) -> u64 {
    let clamped = jitter_unit.clamp(0.0, 0.999_999);
    let basis_points = (clamped * 10_000.0).floor() as u64;
    max_ms.saturating_mul(basis_points) / 10_000
}

fn split_link_header_entries(header: &str) -> Vec<&str> {
    let mut entries = Vec::new();
    let mut start = 0;
    let mut in_angle = false;
    let mut in_quotes = false;
    let mut escaped = false;

    for (idx, ch) in header.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            match ch {
                '\\' => escaped = true,
                '"' => in_quotes = false,
                _ => {}
            }
            continue;
        }
        match ch {
            '<' => in_angle = true,
            '>' if in_angle => in_angle = false,
            '"' if !in_angle => in_quotes = true,
            ',' if !in_angle => {
                entries.push(&header[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    entries.push(&header[start..]);
    entries
}

fn split_link_params(params: &str) -> Vec<&str> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut in_quotes = false;
    let mut escaped = false;

    for (idx, ch) in params.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        if in_quotes {
            match ch {
                '\\' => escaped = true,
                '"' => in_quotes = false,
                _ => {}
            }
            continue;
        }
        match ch {
            '"' => in_quotes = true,
            ';' => {
                parts.push(&params[start..idx]);
                start = idx + 1;
            }
            _ => {}
        }
    }
    parts.push(&params[start..]);
    parts
}

fn link_entry_target_and_is_next(entry: &str) -> Option<(&str, bool)> {
    let trimmed = entry.trim();
    let rest = trimmed.strip_prefix('<')?;
    let (target, params) = rest.split_once('>')?;
    let mut is_next = false;
    for param in split_link_params(params) {
        let Some((name, val)) = param.split_once('=') else {
            continue;
        };
        if !name.trim().eq_ignore_ascii_case("rel") {
            continue;
        }
        let val_trimmed = val.trim();
        let unquoted = val_trimmed
            .strip_prefix('"')
            .and_then(|v| v.strip_suffix('"'))
            .unwrap_or(val_trimmed);
        if unquoted
            .split_ascii_whitespace()
            .any(|token| token.eq_ignore_ascii_case("next"))
        {
            is_next = true;
            break;
        }
    }
    Some((target.trim(), is_next))
}

/// Returns `true` if `link_header` contains an RFC 8288 link entry whose `rel` parameter includes
/// the `next` relation token (quoted, unquoted, or space-separated).
#[must_use]
pub fn link_header_has_next_rel(link_header: &str) -> bool {
    split_link_header_entries(link_header)
        .into_iter()
        .filter_map(link_entry_target_and_is_next)
        .any(|(_, is_next)| is_next)
}

/// Extracts the requested `per_page` query parameter from a REST URL or relative endpoint,
/// falling back to GitHub's default REST page size (`30`) when absent or unparseable.
#[must_use]
pub fn requested_per_page(url_or_endpoint: &str) -> usize {
    let Some((_, query)) = url_or_endpoint.split_once('?') else {
        return DEFAULT_GITHUB_REST_PER_PAGE;
    };
    let query = query.split('#').next().unwrap_or(query);
    query
        .split('&')
        .filter_map(|pair| pair.split_once('='))
        .filter(|(k, _)| *k == "per_page")
        .filter_map(|(_, v)| v.parse::<usize>().ok())
        .next_back()
        .unwrap_or(DEFAULT_GITHUB_REST_PER_PAGE)
}

/// Parses an RFC 8288 `Link` header value (possibly comma-combined from multiple `Link` headers),
/// locates the first `rel="next"` entry, and validates that its target shares `api_base_url`'s
/// scheme, host, port, empty userinfo, and API base path prefix.
pub fn parse_next_link(
    link_header: &str,
    api_base_url: &str,
) -> Result<Option<ValidatedNextLink>, HttpLinkError> {
    let next_target = split_link_header_entries(link_header)
        .into_iter()
        .filter_map(link_entry_target_and_is_next)
        .find_map(|(target, is_next)| is_next.then_some(target));

    let Some(raw_url) = next_target else {
        return Ok(None);
    };
    if raw_url.is_empty() {
        return Err(HttpLinkError::EmptyNextUrl);
    }

    let base = Url::parse(api_base_url).map_err(|e| HttpLinkError::InvalidApiBaseUrl {
        base_url: api_base_url.to_string(),
        detail: e.to_string(),
    })?;
    if !matches!(base.scheme(), "http" | "https") || base.host_str().is_none() {
        return Err(HttpLinkError::UnsupportedApiBaseUrl(
            api_base_url.to_string(),
        ));
    }

    if raw_url.starts_with("//") {
        return Err(HttpLinkError::ProtocolRelativeUrl(raw_url.to_string()));
    }

    let mut candidate = if raw_url.starts_with('/') {
        base.join(raw_url)
            .map_err(|e| HttpLinkError::InvalidRelativeUrl {
                url: raw_url.to_string(),
                detail: e.to_string(),
            })?
    } else {
        Url::parse(raw_url).map_err(|e| HttpLinkError::InvalidUrl {
            url: raw_url.to_string(),
            detail: e.to_string(),
        })?
    };

    if candidate.scheme() != base.scheme()
        || candidate.host_str() != base.host_str()
        || candidate.port_or_known_default() != base.port_or_known_default()
        || !candidate.username().is_empty()
        || candidate.password().is_some()
    {
        return Err(HttpLinkError::OriginMismatch {
            expected_origin: base.origin().ascii_serialization(),
        });
    }

    candidate.set_fragment(None);

    let base_prefix = base.path().trim_end_matches('/');
    let rel_path = if base_prefix.is_empty() {
        candidate.path()
    } else if candidate.path() == base_prefix {
        "/"
    } else if candidate.path().starts_with(&format!("{base_prefix}/")) {
        &candidate.path()[base_prefix.len()..]
    } else {
        return Err(HttpLinkError::OutsideBasePath {
            base_prefix: base_prefix.to_string(),
        });
    };

    let endpoint = match candidate.query() {
        Some(query) => format!("{rel_path}?{query}"),
        None => rel_path.to_string(),
    };

    Ok(Some(ValidatedNextLink {
        url: candidate.to_string(),
        endpoint,
    }))
}

/// Parses and validates a `rel="next"` `Link` header target, returning the relative API endpoint
/// (path relative to `api_base_url` plus optional query string).
pub fn parse_next_link_endpoint(
    link_header: &str,
    api_base_url: &str,
) -> Result<Option<String>, HttpLinkError> {
    Ok(parse_next_link(link_header, api_base_url)?.map(|next| next.endpoint))
}

/// Parses and validates a `rel="next"` `Link` header target, returning the canonical absolute URL.
pub fn parse_next_link_url(
    link_header: &str,
    api_base_url: &str,
) -> Result<Option<String>, HttpLinkError> {
    Ok(parse_next_link(link_header, api_base_url)?.map(|next| next.url))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_gh_api_include_with_etag_date_and_rate_limit_headers() {
        let raw = "HTTP/2.0 200 OK\r\n\
Date: Thu, 10 Dec 2026 21:15:30 GMT\r\n\
ETag: W/\"abc123\"\r\n\
X-RateLimit-Remaining: 4992\r\n\
X-RateLimit-Reset: 1796940930\r\n\
Content-Type: application/json\r\n\
\r\n\
{\"login\":\"agent-adam\"}";

        let parsed = parse_gh_api_include_output(raw, None).unwrap();
        assert_eq!(parsed.status_code, 200);
        assert_eq!(parsed.etag.as_deref(), Some("W/\"abc123\""));
        assert_eq!(
            parsed.server_date,
            Some(Utc.with_ymd_and_hms(2026, 12, 10, 21, 15, 30).unwrap())
        );
        assert_eq!(parsed.rate_limit.remaining, Some(4992));
        assert_eq!(
            parsed.rate_limit.reset_at,
            Some(Utc.timestamp_opt(1_796_940_930, 0).unwrap())
        );
        assert_eq!(parsed.body, "{\"login\":\"agent-adam\"}");
    }

    #[test]
    fn parses_304_not_modified_and_100_continue() {
        let raw = "HTTP/1.1 100 Continue\r\n\r\nHTTP/2.0 304 Not Modified\r\n\
Date: Thu, 10 Dec 2026 21:20:00 GMT\r\n\
ETag: \"v2\"\r\n\
X-RateLimit-Remaining: 4992\r\n\
\r\n";

        let parsed = parse_gh_api_include_output(raw, None).unwrap();
        assert_eq!(parsed.status_code, 304);
        assert_eq!(parsed.etag.as_deref(), Some("\"v2\""));
        assert!(parsed.server_date.is_some());
        assert_eq!(parsed.body, "");
    }

    #[test]
    fn combines_multiple_link_headers() {
        let raw = "HTTP/2.0 200 OK\r\n\
Link: <https://api.github.com/repos/o/r/issues?page=2>; rel=\"next\"\r\n\
Link: <https://api.github.com/repos/o/r/issues?page=5>; rel=\"last\"\r\n\
\r\n\
[]";
        let parsed = parse_gh_api_include_output(raw, None).unwrap();
        assert_eq!(
            parsed.headers.get("link").map(String::as_str),
            Some(
                "<https://api.github.com/repos/o/r/issues?page=2>; rel=\"next\", <https://api.github.com/repos/o/r/issues?page=5>; rel=\"last\""
            )
        );
    }

    #[test]
    fn computes_adaptive_jittered_backoff_for_retry_after_and_low_quota() {
        let now = Utc.with_ymd_and_hms(2026, 12, 10, 21, 0, 0).unwrap();

        let retry_after = RateLimitInfo {
            remaining: Some(100),
            reset_at: Some(now + chrono::Duration::hours(1)),
            retry_after_seconds: Some(15),
        };
        let d = compute_rate_limit_backoff(429, &retry_after, now, 0, 0.5).unwrap();
        assert_eq!(d, Duration::from_millis(15_500));

        let exhausted = RateLimitInfo {
            remaining: Some(0),
            reset_at: Some(now + chrono::Duration::seconds(40)),
            retry_after_seconds: None,
        };
        let d2 = compute_rate_limit_backoff(403, &exhausted, now, 1, 0.25).unwrap();
        assert_eq!(d2, Duration::from_millis(40_250));

        let low = RateLimitInfo {
            remaining: Some(10),
            reset_at: Some(now + chrono::Duration::seconds(20)),
            retry_after_seconds: None,
        };
        let d3 = compute_rate_limit_backoff(200, &low, now, 0, 0.5).unwrap();
        // 20s / 10 = 2000ms -> equal jitter half (1000ms) + 0.5 * 1000ms = 1500ms
        assert_eq!(d3, Duration::from_millis(1500));

        let healthy = RateLimitInfo {
            remaining: Some(4500),
            reset_at: Some(now + chrono::Duration::seconds(3600)),
            retry_after_seconds: None,
        };
        assert_eq!(compute_rate_limit_backoff(200, &healthy, now, 0, 0.5), None);
    }

    #[test]
    fn backoff_for_429_ignores_primary_reset_while_quota_remains() {
        let now = DateTime::UNIX_EPOCH;
        let limit = RateLimitInfo {
            remaining: Some(4990),
            reset_at: Some(now + chrono::Duration::hours(1)),
            retry_after_seconds: None,
        };
        for (attempt, expected_ms) in [(0, 375), (1, 750), (2, 1500)] {
            assert_eq!(
                compute_rate_limit_backoff(429, &limit, now, attempt, 0.5),
                Some(Duration::from_millis(expected_ms))
            );
        }
    }

    #[test]
    fn backoff_for_429_waits_for_reset_when_quota_is_exhausted_or_unknown() {
        let now = DateTime::UNIX_EPOCH;
        for remaining in [Some(0), None] {
            let limit = RateLimitInfo {
                remaining,
                reset_at: Some(now + chrono::Duration::seconds(40)),
                retry_after_seconds: None,
            };
            assert_eq!(
                compute_rate_limit_backoff(429, &limit, now, 0, 0.5),
                Some(Duration::from_millis(40_500))
            );
        }
    }

    #[test]
    fn parses_rfc8288_link_headers_with_commas_unquoted_and_multitoken_rels() {
        let base = "https://api.github.com";

        // Comma-bearing query parameter and quoted semicolon inside another parameter.
        let header = "<https://api.github.com/repos/o/r/issues?page=1>; rel=\"prev\", \
                      <https://api.github.com/repos/o/r/issues?labels=a,b&page=2#frag>; title=\"p2; rel=last\"; rel=\"collection next\"";
        assert!(link_header_has_next_rel(header));
        let parsed = parse_next_link(header, base).unwrap().unwrap();
        assert_eq!(
            parsed.url,
            "https://api.github.com/repos/o/r/issues?labels=a,b&page=2"
        );
        assert_eq!(parsed.endpoint, "/repos/o/r/issues?labels=a,b&page=2");

        // Unquoted rel=next.
        let unquoted = "<https://api.github.com/repos/o/r/issues?page=3>; rel=next";
        assert!(link_header_has_next_rel(unquoted));
        assert_eq!(
            parse_next_link_url(unquoted, base).unwrap().as_deref(),
            Some("https://api.github.com/repos/o/r/issues?page=3")
        );

        // Quoted parameter containing `rel=next` must not falsely trigger next relation.
        let deceptive_title = "<https://api.github.com/repos/o/r/issues?page=9>; title=\"foo; rel=next; bar\"; rel=\"last\"";
        assert!(!link_header_has_next_rel(deceptive_title));
        assert_eq!(parse_next_link(deceptive_title, base).unwrap(), None);

        // Relative path under GHE base path prefix.
        let ghe_base = "https://ghe.example.com/api/v3";
        let ghe_rel = "</api/v3/repos/o/r/issues?labels=x,y&page=2>; rel=\"next\"";
        let ghe_parsed = parse_next_link(ghe_rel, ghe_base).unwrap().unwrap();
        assert_eq!(
            ghe_parsed.url,
            "https://ghe.example.com/api/v3/repos/o/r/issues?labels=x,y&page=2"
        );
        assert_eq!(ghe_parsed.endpoint, "/repos/o/r/issues?labels=x,y&page=2");
    }

    #[test]
    fn rejects_unsafe_or_out_of_scope_next_links() {
        let base = "https://api.github.com";

        assert!(matches!(
            parse_next_link(
                "<https://evil.example.com/repos/o/r/issues?page=2>; rel=\"next\"",
                base
            ),
            Err(HttpLinkError::OriginMismatch { .. })
        ));
        assert!(matches!(
            parse_next_link(
                "<http://api.github.com/repos/o/r/issues?page=2>; rel=\"next\"",
                base
            ),
            Err(HttpLinkError::OriginMismatch { .. })
        ));
        assert!(matches!(
            parse_next_link(
                "<https://api.github.com:8443/repos/o/r/issues?page=2>; rel=\"next\"",
                base
            ),
            Err(HttpLinkError::OriginMismatch { .. })
        ));
        assert!(matches!(
            parse_next_link(
                "<https://attacker@api.github.com/repos/o/r/issues?page=2>; rel=\"next\"",
                base
            ),
            Err(HttpLinkError::OriginMismatch { .. })
        ));
        assert!(matches!(
            parse_next_link(
                "<//evil.example.com/repos/o/r/issues?page=2>; rel=\"next\"",
                base
            ),
            Err(HttpLinkError::ProtocolRelativeUrl(_))
        ));
        assert!(matches!(
            parse_next_link("<>; rel=\"next\"", base),
            Err(HttpLinkError::EmptyNextUrl)
        ));
        assert!(matches!(
            parse_next_link(
                "<https://ghe.example.com/repos/o/r/issues?page=2>; rel=\"next\"",
                "https://ghe.example.com/api/v3"
            ),
            Err(HttpLinkError::OutsideBasePath { .. })
        ));
        assert!(matches!(
            parse_next_link(
                "<https://ghe.example.com/api/v30/repos/o/r/issues?page=2>; rel=\"next\"",
                "https://ghe.example.com/api/v3"
            ),
            Err(HttpLinkError::OutsideBasePath { .. })
        ));
    }

    #[test]
    fn requested_per_page_parses_urls_and_endpoints_with_github_default() {
        assert_eq!(
            requested_per_page("/repos/o/r/issues/45/timeline?per_page=100"),
            100
        );
        assert_eq!(
            requested_per_page(
                "https://api.github.com/repos/o/r/issues?state=all&per_page=50&page=2#top"
            ),
            50
        );
        assert_eq!(
            requested_per_page("https://api.github.com/repos/o/r/issues?per_page=20&per_page=75"),
            75
        );
        assert_eq!(
            requested_per_page("/repos/o/r/issues"),
            DEFAULT_GITHUB_REST_PER_PAGE
        );
    }
}
