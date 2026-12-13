//! Embedded web UI static asset serving, SPA fallback routing, caching, and ADR 0008
//! security headers for the Fabrica Telemetry HTTP server.

use axum::body::Body;
use axum::http::header::{ALLOW, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};
use axum::http::{HeaderName, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use std::borrow::Cow;

/// Exact Content-Security-Policy header mandated by ADR 0008 Section 4.
pub const UI_CONTENT_SECURITY_POLICY: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self' data:; connect-src 'self'; font-src 'self'; frame-ancestors 'none'; base-uri 'none'; form-action 'none'";

/// Exact `X-Content-Type-Options` header mandated by ADR 0008 Section 4.
pub const UI_X_CONTENT_TYPE_OPTIONS: &str = "nosniff";

/// Exact `Referrer-Policy` header mandated by ADR 0008 Section 4.
pub const UI_REFERRER_POLICY: &str = "no-referrer";

/// Exact `Permissions-Policy` header mandated by ADR 0008 Section 4.
pub const UI_PERMISSIONS_POLICY: &str = "camera=(), microphone=(), geolocation=()";

/// Cache-Control header for Vite-hashed `/assets/*` bundles per ADR 0009 Section 3.
pub const UI_CACHE_CONTROL_IMMUTABLE: &str = "public, max-age=31536000, immutable";

/// Cache-Control header for `index.html`, SPA fallback responses, and unhashed root assets.
pub const UI_CACHE_CONTROL_NO_CACHE: &str = "no-cache";

const HEADER_CONTENT_SECURITY_POLICY: HeaderName =
    HeaderName::from_static("content-security-policy");
const HEADER_X_CONTENT_TYPE_OPTIONS: HeaderName = HeaderName::from_static("x-content-type-options");
const HEADER_REFERRER_POLICY: HeaderName = HeaderName::from_static("referrer-policy");
const HEADER_PERMISSIONS_POLICY: HeaderName = HeaderName::from_static("permissions-policy");

const STATIC_ASSET_EXTENSIONS: &[&str] = &[
    "js",
    "mjs",
    "cjs",
    "css",
    "map",
    "svg",
    "png",
    "jpg",
    "jpeg",
    "gif",
    "webp",
    "avif",
    "ico",
    "woff",
    "woff2",
    "ttf",
    "otf",
    "eot",
    "wasm",
    "webmanifest",
    "json",
    "xml",
    "txt",
];

/// A single static web UI asset loaded from an embedded bundle or test double.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UiAsset {
    pub data: Cow<'static, [u8]>,
    pub mime_type: Cow<'static, str>,
}

/// Read-only source of compiled web UI assets injected by the binary composition root.
pub trait UiAssetSource: Send + Sync {
    /// Looks up an asset by relative path within the UI bundle (for example `"index.html"` or
    /// `"assets/index-abc123.js"`).
    fn get(&self, path: &str) -> Option<UiAsset>;
}

/// Returns `true` when `path` targets the `/v1` API namespace (either exact `/v1` or `/v1/*`).
pub(crate) fn is_v1_api_path(path: &str) -> bool {
    path == "/v1" || path.starts_with("/v1/")
}

/// Returns `true` when `path` targets the Vite-hashed `/assets/*` subtree.
fn is_assets_path(path: &str) -> bool {
    path == "/assets" || path.starts_with("/assets/")
}

/// Returns `true` if the path contains traversal or malformed segments that must never be
/// looked up as an embedded asset.
fn has_unsafe_path_segment(trimmed_path: &str) -> bool {
    trimmed_path.contains('\\')
        || trimmed_path.contains('\0')
        || trimmed_path.split('/').any(|seg| seg == "..")
}

/// Returns `true` when the final path segment ends with a known static asset extension
/// (case-insensitive), avoiding misclassification of dotted SPA routes such as `/agents/foo.bar`.
pub(crate) fn has_known_static_asset_extension(path: &str) -> bool {
    let trimmed = path.trim_end_matches('/');
    let last_segment = trimmed.rsplit('/').next().unwrap_or("");
    let Some((stem, ext)) = last_segment.rsplit_once('.') else {
        return false;
    };
    if stem.is_empty() || ext.is_empty() {
        return false;
    }
    STATIC_ASSET_EXTENSIONS
        .iter()
        .any(|known| ext.eq_ignore_ascii_case(known))
}

/// Serves an HTTP request routed to the embedded web UI layer.
///
/// Guarantees:
/// * Only `GET` and `HEAD` are permitted (other methods receive `405 Method Not Allowed`).
/// * `/assets/*` serves embedded hashed files with `Cache-Control: public, max-age=31536000, immutable`
///   and returns `404 Not Found` on misses (never falling back to `index.html`).
/// * Direct root/non-`/assets/*` embedded files serve with `Cache-Control: no-cache`.
/// * Missing paths ending in known static asset extensions return `404 Not Found` while dotted SPA
///   routes (for example `/agents/foo.bar`) and percent-encoded `[bot]` routes (for example
///   `/agents/octo-agent-alejandro%5Bbot%5D`) fall back to `index.html` with `Cache-Control: no-cache`.
/// * Every UI response carries ADR 0008's exact security headers.
pub(crate) fn serve_ui_request(
    method: &Method,
    raw_path: &str,
    assets: &dyn UiAssetSource,
) -> Response {
    if method != Method::GET && method != Method::HEAD {
        return method_not_allowed_response();
    }

    let is_head = method == Method::HEAD;

    if is_assets_path(raw_path) {
        let relative = raw_path.trim_start_matches('/');
        if !relative.is_empty()
            && !relative.ends_with('/')
            && !has_unsafe_path_segment(relative)
            && let Some(asset) = assets.get(relative)
        {
            return asset_response(asset, UI_CACHE_CONTROL_IMMUTABLE, is_head);
        }
        return ui_not_found_response(is_head);
    }

    if raw_path == "/" || raw_path == "/index.html" {
        return serve_index_html(assets, is_head);
    }

    let relative = raw_path.trim_start_matches('/');
    if !relative.is_empty()
        && !relative.ends_with('/')
        && !has_unsafe_path_segment(relative)
        && let Some(asset) = assets.get(relative)
    {
        return asset_response(asset, UI_CACHE_CONTROL_NO_CACHE, is_head);
    }

    if has_known_static_asset_extension(raw_path) {
        return ui_not_found_response(is_head);
    }

    serve_index_html(assets, is_head)
}

/// Builds a `404 Not Found` response used when UI serving is disabled (`--no-ui` / headless).
pub(crate) fn ui_disabled_not_found_response(method: &Method) -> Response {
    ui_not_found_response(method == Method::HEAD)
}

fn serve_index_html(assets: &dyn UiAssetSource, is_head: bool) -> Response {
    let Some(mut index) = assets.get("index.html") else {
        return ui_not_found_response(is_head);
    };
    index.mime_type = Cow::Borrowed("text/html; charset=utf-8");
    asset_response(index, UI_CACHE_CONTROL_NO_CACHE, is_head)
}

fn asset_response(asset: UiAsset, cache_control: &'static str, is_head: bool) -> Response {
    let content_type = normalize_content_type(&asset.mime_type);
    let body_len = asset.data.len();

    let body = if is_head {
        Body::empty()
    } else {
        Body::from(asset.data)
    };

    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::OK;

    let headers = response.headers_mut();
    headers.insert(CONTENT_TYPE, content_type);
    headers.insert(CACHE_CONTROL, HeaderValue::from_static(cache_control));
    if let Ok(len_header) = HeaderValue::from_str(&body_len.to_string()) {
        headers.insert(CONTENT_LENGTH, len_header);
    }
    attach_security_headers(headers);
    response
}

fn ui_not_found_response(is_head: bool) -> Response {
    let payload = "not found";
    let body = if is_head {
        Body::empty()
    } else {
        Body::from(payload)
    };
    let mut response = Response::new(body);
    *response.status_mut() = StatusCode::NOT_FOUND;

    let headers = response.headers_mut();
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static(UI_CACHE_CONTROL_NO_CACHE),
    );
    if let Ok(len_header) = HeaderValue::from_str(&payload.len().to_string()) {
        headers.insert(CONTENT_LENGTH, len_header);
    }
    attach_security_headers(headers);
    response
}

fn method_not_allowed_response() -> Response {
    let mut response = (StatusCode::METHOD_NOT_ALLOWED, "method not allowed").into_response();
    let headers = response.headers_mut();
    headers.insert(ALLOW, HeaderValue::from_static("GET, HEAD"));
    headers.insert(
        CONTENT_TYPE,
        HeaderValue::from_static("text/plain; charset=utf-8"),
    );
    headers.insert(
        CACHE_CONTROL,
        HeaderValue::from_static(UI_CACHE_CONTROL_NO_CACHE),
    );
    attach_security_headers(headers);
    response
}

fn attach_security_headers(headers: &mut axum::http::HeaderMap) {
    headers.insert(
        HEADER_CONTENT_SECURITY_POLICY,
        HeaderValue::from_static(UI_CONTENT_SECURITY_POLICY),
    );
    headers.insert(
        HEADER_X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static(UI_X_CONTENT_TYPE_OPTIONS),
    );
    headers.insert(
        HEADER_REFERRER_POLICY,
        HeaderValue::from_static(UI_REFERRER_POLICY),
    );
    headers.insert(
        HEADER_PERMISSIONS_POLICY,
        HeaderValue::from_static(UI_PERMISSIONS_POLICY),
    );
}

fn normalize_content_type(mime_type: &str) -> HeaderValue {
    let normalized = if mime_type.starts_with("text/") && !mime_type.contains("charset=") {
        Cow::Owned(format!("{mime_type}; charset=utf-8"))
    } else {
        Cow::Borrowed(mime_type)
    };
    HeaderValue::from_str(&normalized)
        .unwrap_or_else(|_| HeaderValue::from_static("application/octet-stream"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::to_bytes;
    use std::collections::BTreeMap;

    struct MemoryUiAssets {
        files: BTreeMap<String, (Vec<u8>, String)>,
    }

    impl MemoryUiAssets {
        fn fixture() -> Self {
            let mut files = BTreeMap::new();
            files.insert(
                "index.html".to_string(),
                (
                    b"<!doctype html><html><body>fabrica</body></html>".to_vec(),
                    "text/html".to_string(),
                ),
            );
            files.insert(
                "assets/app-abc123.js".to_string(),
                (
                    b"console.log('fabrica');".to_vec(),
                    "text/javascript".to_string(),
                ),
            );
            files.insert(
                "assets/app-abc123.css".to_string(),
                (b"body { margin: 0; }".to_vec(), "text/css".to_string()),
            );
            files.insert(
                "favicon.ico".to_string(),
                (vec![0, 0, 1, 0], "image/x-icon".to_string()),
            );
            Self { files }
        }
    }

    impl UiAssetSource for MemoryUiAssets {
        fn get(&self, path: &str) -> Option<UiAsset> {
            self.files.get(path).map(|(data, mime)| UiAsset {
                data: Cow::Owned(data.clone()),
                mime_type: Cow::Owned(mime.clone()),
            })
        }
    }

    fn assert_adr0008_security_headers(response: &Response) {
        let headers = response.headers();
        assert_eq!(
            headers
                .get("content-security-policy")
                .and_then(|v| v.to_str().ok()),
            Some(UI_CONTENT_SECURITY_POLICY)
        );
        assert_eq!(
            headers
                .get("x-content-type-options")
                .and_then(|v| v.to_str().ok()),
            Some(UI_X_CONTENT_TYPE_OPTIONS)
        );
        assert_eq!(
            headers.get("referrer-policy").and_then(|v| v.to_str().ok()),
            Some(UI_REFERRER_POLICY)
        );
        assert_eq!(
            headers
                .get("permissions-policy")
                .and_then(|v| v.to_str().ok()),
            Some(UI_PERMISSIONS_POLICY)
        );
    }

    #[tokio::test]
    async fn serves_assets_with_immutable_cache_and_security_headers() {
        let assets = MemoryUiAssets::fixture();

        let resp = serve_ui_request(&Method::GET, "/assets/app-abc123.js", &assets);
        assert_eq!(resp.status(), StatusCode::OK);
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some(UI_CACHE_CONTROL_IMMUTABLE)
        );
        assert_eq!(
            resp.headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/javascript; charset=utf-8")
        );
        assert_adr0008_security_headers(&resp);
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert_eq!(body.as_ref(), b"console.log('fabrica');");
    }

    #[tokio::test]
    async fn serves_spa_fallback_for_encoded_bot_and_dotted_routes() {
        let assets = MemoryUiAssets::fixture();

        for path in [
            "/",
            "/index.html",
            "/agents",
            "/agents/octo-agent-alejandro%5Bbot%5D",
            "/agents/foo.bar",
            "/agents/v1.2.3/activity",
            "/issues/130",
            "/kpis",
            "/backlog",
        ] {
            let resp = serve_ui_request(&Method::GET, path, &assets);
            assert_eq!(resp.status(), StatusCode::OK, "path={path}");
            assert_eq!(
                resp.headers()
                    .get(CACHE_CONTROL)
                    .and_then(|v| v.to_str().ok()),
                Some(UI_CACHE_CONTROL_NO_CACHE),
                "path={path}"
            );
            assert_eq!(
                resp.headers()
                    .get(CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok()),
                Some("text/html; charset=utf-8"),
                "path={path}"
            );
            assert_adr0008_security_headers(&resp);
            let body = to_bytes(resp.into_body(), 1024).await.unwrap();
            assert!(
                std::str::from_utf8(&body).unwrap().contains("fabrica"),
                "path={path}"
            );
        }
    }

    #[tokio::test]
    async fn head_requests_return_empty_body_with_headers_and_content_length() {
        let assets = MemoryUiAssets::fixture();

        let resp = serve_ui_request(
            &Method::HEAD,
            "/agents/octo-agent-alejandro%5Bbot%5D",
            &assets,
        );
        assert_eq!(resp.status(), StatusCode::OK);
        assert_adr0008_security_headers(&resp);
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some(UI_CACHE_CONTROL_NO_CACHE)
        );
        assert!(resp.headers().get(CONTENT_LENGTH).is_some());
        let body = to_bytes(resp.into_body(), 1024).await.unwrap();
        assert!(body.is_empty());
    }

    #[tokio::test]
    async fn missing_assets_and_known_static_extensions_return_404() {
        let assets = MemoryUiAssets::fixture();

        for path in [
            "/assets",
            "/assets/",
            "/assets/missing-chunk.js",
            "/assets/missing-no-ext",
            "/assets/../index.html",
            "/missing.js",
            "/missing.css",
            "/bundle.js.map",
            "/logo.svg",
            "/hero.png",
            "/fonts/inter.woff2",
            "/nested/file.ICO",
        ] {
            let resp = serve_ui_request(&Method::GET, path, &assets);
            assert_eq!(resp.status(), StatusCode::NOT_FOUND, "path={path}");
            assert_adr0008_security_headers(&resp);
        }

        // Present root static asset is served with no-cache.
        let favicon = serve_ui_request(&Method::GET, "/favicon.ico", &assets);
        assert_eq!(favicon.status(), StatusCode::OK);
        assert_eq!(
            favicon
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some(UI_CACHE_CONTROL_NO_CACHE)
        );
        assert_adr0008_security_headers(&favicon);
    }

    #[test]
    fn non_get_head_methods_return_405_with_security_headers() {
        let assets = MemoryUiAssets::fixture();

        let resp = serve_ui_request(&Method::POST, "/", &assets);
        assert_eq!(resp.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(
            resp.headers().get(ALLOW).and_then(|v| v.to_str().ok()),
            Some("GET, HEAD")
        );
        assert_adr0008_security_headers(&resp);
    }

    #[test]
    fn v1_path_detection_handles_exact_and_subpaths_only() {
        assert!(is_v1_api_path("/v1"));
        assert!(is_v1_api_path("/v1/"));
        assert!(is_v1_api_path("/v1/health"));
        assert!(is_v1_api_path("/v1/does-not-exist"));
        assert!(!is_v1_api_path("/v10"));
        assert!(!is_v1_api_path("/v1-beta"));
        assert!(!is_v1_api_path("/"));
    }
}
