use chrono::{DateTime, TimeZone, Utc};
use std::collections::BTreeMap;
use std::time::Duration;

/// Remaining primary rate-limit threshold at which adaptive backoff activates proactively.
pub const LOW_RATE_LIMIT_THRESHOLD: u32 = 25;
pub const DEFAULT_BASE_BACKOFF_MS: u64 = 500;
pub const MAX_ADAPTIVE_BACKOFF_SECONDS: u64 = 120;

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

    // 2. Primary rate limit exhausted (HTTP 403/429 or remaining == 0).
    let exhausted = rate_limit.remaining == Some(0) || status_code == 429;
    if exhausted {
        if let Some(reset_at) = rate_limit.reset_at {
            let until_reset = reset_at.signed_duration_since(now).num_seconds().max(1);
            let capped = u64::try_from(until_reset)
                .unwrap_or(MAX_ADAPTIVE_BACKOFF_SECONDS)
                .min(MAX_ADAPTIVE_BACKOFF_SECONDS);
            return Some(Duration::from_secs(capped) + Duration::from_millis(jitter_milli));
        }

        // Exponential equal-jitter backoff when no reset timestamp is provided.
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
            reset_at: None,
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
}
