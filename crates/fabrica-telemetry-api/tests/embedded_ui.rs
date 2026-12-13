//! End-to-end integration tests for embedded web UI serving, `--no-ui` /
//! `FABRICA_TELEMETRY_UI_ENABLED=false`, immutable `/assets/*` caching, `no-cache` SPA fallback
//! (including `%5Bbot%5D` and dotted routes), `/v1/*` JSON 404 isolation, and ADR 0008 security
//! headers.

use fabrica_telemetry::ApiErrorResponse;
#[cfg(feature = "embed-ui")]
use fabrica_telemetry::{
    UI_CACHE_CONTROL_IMMUTABLE, UI_CACHE_CONTROL_NO_CACHE, UI_CONTENT_SECURITY_POLICY,
    UI_PERMISSIONS_POLICY, UI_REFERRER_POLICY, UI_X_CONTENT_TYPE_OPTIONS,
};
#[cfg(feature = "embed-ui")]
use reqwest::Response;
use reqwest::StatusCode;
#[cfg(feature = "embed-ui")]
use reqwest::header::{ALLOW, CACHE_CONTROL, CONTENT_LENGTH, CONTENT_TYPE};
use std::net::TcpListener;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

fn bin_path() -> &'static str {
    env!("CARGO_BIN_EXE_fabrica-telemetry-api")
}

fn free_loopback_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").expect("bind ephemeral port");
    listener.local_addr().expect("local addr").port()
}

struct ChildGuard(Child);

impl Drop for ChildGuard {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn wait_until_healthy(base_url: &str) {
    let client = reqwest::Client::new();
    let deadline = Instant::now() + Duration::from_secs(10);
    let url = format!("{base_url}/v1/health");
    while Instant::now() < deadline {
        if let Ok(resp) = client.get(&url).send().await
            && resp.status() == StatusCode::OK
        {
            return;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    panic!("server at {base_url} did not become healthy within 10s");
}

fn spawn_api_server_in_dir(
    cwd: &Path,
    bind: &str,
    db_path: &Path,
    extra_args: &[&str],
    extra_envs: &[(&str, &str)],
) -> ChildGuard {
    let mut cmd = Command::new(bin_path());
    cmd.current_dir(cwd)
        .args([
            "--bind",
            bind,
            "--database-url",
            &db_path.display().to_string(),
        ])
        .args(extra_args)
        .env_remove("FABRICA_TELEMETRY_BIND")
        .env_remove("FABRICA_TELEMETRY_DATABASE_URL")
        .env_remove("FABRICA_TELEMETRY_INGEST_TOKEN")
        .env_remove("FABRICA_TELEMETRY_READ_TOKEN")
        .env_remove("FABRICA_TELEMETRY_UI_ENABLED")
        .env_remove("FABRICA_TELEMETRY_REPOS")
        .env_remove("FABRICA_GITHUB_READ_APP_ID")
        .env_remove("FABRICA_GITHUB_READ_APP_KEY_FILE")
        .env_remove("FABRICA_GITHUB_READ_TOKEN")
        .env_remove("GH_TOKEN")
        .stdout(Stdio::null())
        .stderr(Stdio::piped());

    for &(k, v) in extra_envs {
        cmd.env(k, v);
    }

    let child = cmd.spawn().expect("spawn fabrica-telemetry-api");
    ChildGuard(child)
}

#[cfg(feature = "embed-ui")]
fn assert_security_headers(resp: &Response, context: &str) {
    let headers = resp.headers();
    assert_eq!(
        headers
            .get("content-security-policy")
            .and_then(|v| v.to_str().ok()),
        Some(UI_CONTENT_SECURITY_POLICY),
        "CSP mismatch for {context}"
    );
    assert_eq!(
        headers
            .get("x-content-type-options")
            .and_then(|v| v.to_str().ok()),
        Some(UI_X_CONTENT_TYPE_OPTIONS),
        "X-Content-Type-Options mismatch for {context}"
    );
    assert_eq!(
        headers.get("referrer-policy").and_then(|v| v.to_str().ok()),
        Some(UI_REFERRER_POLICY),
        "Referrer-Policy mismatch for {context}"
    );
    assert_eq!(
        headers
            .get("permissions-policy")
            .and_then(|v| v.to_str().ok()),
        Some(UI_PERMISSIONS_POLICY),
        "Permissions-Policy mismatch for {context}"
    );
}

#[cfg(feature = "embed-ui")]
fn has_extension(path: &str, expected: &str) -> bool {
    Path::new(path)
        .extension()
        .is_some_and(|ext| ext.eq_ignore_ascii_case(expected))
}

#[cfg(feature = "embed-ui")]
fn extract_asset_paths(index_html: &str) -> Vec<String> {
    let mut paths = Vec::new();
    for attr in ["src=\"/assets/", "href=\"/assets/"] {
        let mut rest = index_html;
        while let Some(idx) = rest.find(attr) {
            let after_prefix = &rest[idx + attr.len()..];
            if let Some(end) = after_prefix.find('"') {
                paths.push(format!("/assets/{}", &after_prefix[..end]));
                rest = &after_prefix[end + 1..];
            } else {
                break;
            }
        }
    }
    paths
}

#[cfg(feature = "embed-ui")]
#[tokio::test]
async fn embedded_ui_serves_assets_spa_fallback_headers_and_isolates_v1_404s() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("ui.db");
    let port = free_loopback_port();
    let bind = format!("127.0.0.1:{port}");
    let base_url = format!("http://{bind}");

    // Spawn from the temporary directory (not the repository root) to prove compile-time
    // embedding (`debug-embed`) rather than runtime relative filesystem lookups.
    let _server = spawn_api_server_in_dir(tmp.path(), &bind, &db_path, &[], &[]);
    wait_until_healthy(&base_url).await;

    let client = reqwest::Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .expect("http client");

    // 1. Root index.html: 200 OK, no-cache, text/html, ADR 0008 security headers.
    let root_resp = client.get(format!("{base_url}/")).send().await.unwrap();
    assert_eq!(root_resp.status(), StatusCode::OK);
    assert_eq!(
        root_resp
            .headers()
            .get(CACHE_CONTROL)
            .and_then(|v| v.to_str().ok()),
        Some(UI_CACHE_CONTROL_NO_CACHE)
    );
    assert_eq!(
        root_resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok()),
        Some("text/html; charset=utf-8")
    );
    assert_security_headers(&root_resp, "GET /");
    let index_html = root_resp.text().await.unwrap();
    assert!(
        index_html.contains("<div id=\"root\"></div>"),
        "expected built SPA index.html, got: {index_html}"
    );

    // 2. Vite-hashed /assets/* files referenced by index.html: immutable cache + security headers.
    let asset_paths = extract_asset_paths(&index_html);
    assert!(
        asset_paths.iter().any(|p| has_extension(p, "js")),
        "expected at least one Vite JS asset in index.html: {index_html}"
    );
    assert!(
        asset_paths.iter().any(|p| has_extension(p, "css")),
        "expected at least one Vite CSS asset in index.html: {index_html}"
    );

    for asset_path in &asset_paths {
        let get_resp = client
            .get(format!("{base_url}{asset_path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(get_resp.status(), StatusCode::OK, "GET {asset_path}");
        assert_eq!(
            get_resp
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some(UI_CACHE_CONTROL_IMMUTABLE),
            "immutable cache header for {asset_path}"
        );
        assert_security_headers(&get_resp, asset_path);
        let content_type = get_resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if has_extension(asset_path, "js") {
            assert!(
                content_type.contains("javascript"),
                "expected JS content-type for {asset_path}, got {content_type}"
            );
        } else if has_extension(asset_path, "css") {
            assert!(
                content_type.contains("text/css"),
                "expected CSS content-type for {asset_path}, got {content_type}"
            );
        }
        let body = get_resp.bytes().await.unwrap();
        assert!(!body.is_empty(), "empty body for {asset_path}");

        let head_resp = client
            .head(format!("{base_url}{asset_path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(head_resp.status(), StatusCode::OK, "HEAD {asset_path}");
        assert_eq!(
            head_resp
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some(UI_CACHE_CONTROL_IMMUTABLE)
        );
        assert_eq!(
            head_resp
                .headers()
                .get(CONTENT_LENGTH)
                .and_then(|v| v.to_str().ok()),
            Some(body.len().to_string().as_str())
        );
        assert_security_headers(&head_resp, &format!("HEAD {asset_path}"));
        assert!(head_resp.bytes().await.unwrap().is_empty());
    }

    // 3. SPA fallback routes: percent-encoded [bot], dotted SPA routes, and HEAD requests.
    for spa_path in [
        "/index.html",
        "/agents",
        "/agents/octo-agent-alejandro%5Bbot%5D",
        "/agents/octo-agent-alejandro%5Bbot%5D?repo=octo/demo",
        "/agents/foo.bar",
        "/issues/130",
        "/kpis",
        "/backlog",
    ] {
        let resp = client
            .get(format!("{base_url}{spa_path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::OK, "GET {spa_path}");
        assert_eq!(
            resp.headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some(UI_CACHE_CONTROL_NO_CACHE),
            "no-cache header for {spa_path}"
        );
        assert_eq!(
            resp.headers()
                .get(CONTENT_TYPE)
                .and_then(|v| v.to_str().ok()),
            Some("text/html; charset=utf-8")
        );
        assert_security_headers(&resp, spa_path);
        // Confirm percent-encoded `[bot]` URL was not redirected or rewritten.
        if spa_path.contains("%5Bbot%5D") {
            assert!(
                resp.url().as_str().contains("%5Bbot%5D"),
                "expected preserved %5Bbot%5D path, got {}",
                resp.url()
            );
        }
        assert_eq!(resp.text().await.unwrap(), index_html);

        let head_resp = client
            .head(format!("{base_url}{spa_path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(head_resp.status(), StatusCode::OK, "HEAD {spa_path}");
        assert_eq!(
            head_resp
                .headers()
                .get(CACHE_CONTROL)
                .and_then(|v| v.to_str().ok()),
            Some(UI_CACHE_CONTROL_NO_CACHE)
        );
        assert_security_headers(&head_resp, &format!("HEAD {spa_path}"));
        assert!(head_resp.bytes().await.unwrap().is_empty());
    }

    // 4. Missing /assets/* and known static asset extensions return 404 (never index.html).
    for missing_path in [
        "/assets/does-not-exist.js",
        "/assets/no-extension",
        "/assets/",
        "/missing.js",
        "/missing.css",
        "/missing.js.map",
        "/missing.svg",
        "/missing.png",
        "/missing.ico",
        "/missing.woff2",
    ] {
        let resp = client
            .get(format!("{base_url}{missing_path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "GET {missing_path}");
        assert_security_headers(&resp, missing_path);
        let body = resp.text().await.unwrap();
        assert!(
            !body.contains("<div id=\"root\"></div>"),
            "missing asset {missing_path} must not fall back to index.html"
        );
    }

    // 5. Non-GET/HEAD method on UI route is rejected with 405 Method Not Allowed.
    let post_resp = client.post(format!("{base_url}/")).send().await.unwrap();
    assert_eq!(post_resp.status(), StatusCode::METHOD_NOT_ALLOWED);
    assert_eq!(
        post_resp.headers().get(ALLOW).and_then(|v| v.to_str().ok()),
        Some("GET, HEAD")
    );
    assert_security_headers(&post_resp, "POST /");

    // 6. Unknown /v1/* (and bare /v1) routes always return JSON 404, never index.html.
    for api_404_path in [
        "/v1",
        "/v1/",
        "/v1/does-not-exist",
        "/v1/assets/index.js",
        "/v1/agents/octo-agent-alejandro%5Bbot%5D/unknown",
    ] {
        let resp = client
            .get(format!("{base_url}{api_404_path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status(), StatusCode::NOT_FOUND, "GET {api_404_path}");
        let content_type = resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            content_type.contains("application/json"),
            "expected application/json for {api_404_path}, got {content_type}"
        );
        let err: ApiErrorResponse = resp.json().await.expect("valid JSON error response");
        assert_eq!(err.error, "not_found");
    }
}

#[cfg(feature = "embed-ui")]
#[tokio::test]
async fn no_ui_flag_and_env_disable_ui_while_keeping_v1_and_sse_active() {
    let client = reqwest::Client::new();

    // Case A: --no-ui takes precedence even when FABRICA_TELEMETRY_UI_ENABLED=true.
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("no-ui-flag.db");
        let port = free_loopback_port();
        let bind = format!("127.0.0.1:{port}");
        let base_url = format!("http://{bind}");

        let _server = spawn_api_server_in_dir(
            tmp.path(),
            &bind,
            &db_path,
            &["--no-ui"],
            &[("FABRICA_TELEMETRY_UI_ENABLED", "true")],
        );
        wait_until_healthy(&base_url).await;

        for ui_path in [
            "/",
            "/agents/octo-agent-alejandro%5Bbot%5D",
            "/agents/foo.bar",
        ] {
            let resp = client
                .get(format!("{base_url}{ui_path}"))
                .send()
                .await
                .unwrap();
            assert_eq!(
                resp.status(),
                StatusCode::NOT_FOUND,
                "--no-ui GET {ui_path}"
            );
            let body = resp.text().await.unwrap();
            assert!(!body.contains("<div id=\"root\"></div>"));
        }

        // /v1/* JSON and SSE routes remain active.
        let fleet_resp = client
            .get(format!("{base_url}/v1/fleet/agents"))
            .send()
            .await
            .unwrap();
        assert_eq!(fleet_resp.status(), StatusCode::OK);

        let sse_resp = client
            .get(format!("{base_url}/v1/stream/events"))
            .send()
            .await
            .unwrap();
        assert_eq!(sse_resp.status(), StatusCode::OK);
        let sse_ct = sse_resp
            .headers()
            .get(CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            sse_ct.contains("text/event-stream"),
            "expected SSE content-type, got {sse_ct}"
        );

        let v1_404 = client
            .get(format!("{base_url}/v1/unknown"))
            .send()
            .await
            .unwrap();
        assert_eq!(v1_404.status(), StatusCode::NOT_FOUND);
        let err: ApiErrorResponse = v1_404.json().await.expect("JSON 404");
        assert_eq!(err.error, "not_found");
    }

    // Case B: FABRICA_TELEMETRY_UI_ENABLED=false disables UI without --no-ui flag.
    {
        let tmp = tempfile::tempdir().expect("tempdir");
        let db_path = tmp.path().join("no-ui-env.db");
        let port = free_loopback_port();
        let bind = format!("127.0.0.1:{port}");
        let base_url = format!("http://{bind}");

        let _server = spawn_api_server_in_dir(
            tmp.path(),
            &bind,
            &db_path,
            &[],
            &[("FABRICA_TELEMETRY_UI_ENABLED", "false")],
        );
        wait_until_healthy(&base_url).await;

        let root_resp = client.get(format!("{base_url}/")).send().await.unwrap();
        assert_eq!(root_resp.status(), StatusCode::NOT_FOUND);

        let health_resp = client
            .get(format!("{base_url}/v1/health"))
            .send()
            .await
            .unwrap();
        assert_eq!(health_resp.status(), StatusCode::OK);
    }
}

#[cfg(not(feature = "embed-ui"))]
#[tokio::test]
async fn headless_build_without_embed_ui_serves_v1_and_404s_ui_routes() {
    let tmp = tempfile::tempdir().expect("tempdir");
    let db_path = tmp.path().join("headless.db");
    let port = free_loopback_port();
    let bind = format!("127.0.0.1:{port}");
    let base_url = format!("http://{bind}");

    let _server = spawn_api_server_in_dir(tmp.path(), &bind, &db_path, &[], &[]);
    wait_until_healthy(&base_url).await;

    let client = reqwest::Client::new();

    for ui_path in [
        "/",
        "/agents/octo-agent-alejandro%5Bbot%5D",
        "/agents/foo.bar",
    ] {
        let resp = client
            .get(format!("{base_url}{ui_path}"))
            .send()
            .await
            .unwrap();
        assert_eq!(
            resp.status(),
            StatusCode::NOT_FOUND,
            "headless GET {ui_path}"
        );
    }

    let health_resp = client
        .get(format!("{base_url}/v1/health"))
        .send()
        .await
        .unwrap();
    assert_eq!(health_resp.status(), StatusCode::OK);

    let v1_404 = client
        .get(format!("{base_url}/v1/unknown"))
        .send()
        .await
        .unwrap();
    assert_eq!(v1_404.status(), StatusCode::NOT_FOUND);
    let err: ApiErrorResponse = v1_404.json().await.expect("JSON 404");
    assert_eq!(err.error, "not_found");
}
