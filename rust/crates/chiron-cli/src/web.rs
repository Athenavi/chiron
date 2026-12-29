//! Optional same-origin static hosting for a `chiron-web` dist directory.
//!
//! With `serve --web-dir <DIR>`, requests are split before any response is produced:
//!
//! - [`GATEWAY_HEALTH_PATH`] (and paths below it), `/v1`, and everything under `/v1/`
//!   (including unknown routes) always go to the unchanged `chiron-gateway` router, so its
//!   JSON 404, auth, body limits, CORS and streaming SSE behavior stay authoritative.
//! - Every other `GET`/`HEAD` is served by `tower_http::services::ServeDir` from the
//!   canonicalized `<DIR>`. Real files keep their extension-derived MIME type (`.wasm` is
//!   `application/wasm`, `.js` is `text/javascript`, fonts are `font/*`); missing files and
//!   frontend routes fall back to `<DIR>/index.html` with `200 OK`. Other methods get
//!   `405 Method Not Allowed` with `Allow: GET,HEAD`.
//! - Static responses always use `Cache-Control: no-cache` (including `index.html`, the
//!   non-fingerprinted `chiron_web.js` / `chiron_web_bg.wasm`, and fonts) so a redeploy never
//!   pairs a cached entry point or bundle with a different build. They also carry
//!   `X-Content-Type-Options: nosniff`, `Referrer-Policy: no-referrer`, and
//!   `X-Frame-Options: DENY`. API responses are never touched by this layer.
//! - Request paths are percent-decoded once and rejected with `404` when they contain NUL,
//!   a backslash, `.`/`..` segments, invalid UTF-8, or (on Windows) a colon in a segment.
//!   `ServeDir` validates the resolved path again and never resolves above `<DIR>`; symlinks
//!   placed inside `<DIR>` by the operator are treated as trusted content.

use std::convert::Infallible;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use axum::Router;
use axum::body::Body;
use axum::extract::Request;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};
use percent_encoding::percent_decode_str;
use tower::ServiceExt;
use tower_http::services::{ServeDir, ServeFile};

use crate::error::CliError;

const INDEX_FILE: &str = "index.html";
const GATEWAY_HEALTH_PATH: &str = chiron_gateway::config::DEFAULT_HEALTH_PATH;
const GATEWAY_API_PREFIX: &str = "/v1";

/// Validated web root and its SPA entry point.
#[derive(Debug, Clone)]
pub(crate) struct WebRoot {
    root: Arc<PathBuf>,
    index: Arc<PathBuf>,
}

impl WebRoot {
    /// Canonicalize `dir` and require that `<dir>/index.html` is a readable regular file.
    ///
    /// Every failure is a usage error (exit code 2) so `serve` rejects an unusable
    /// `--web-dir` before binding a port or creating/opening the database.
    pub(crate) fn discover(dir: &Path) -> Result<Self, CliError> {
        let root = std::fs::canonicalize(dir).map_err(|error| {
            CliError::usage(format!(
                "invalid web directory '{}': {error}",
                dir.display()
            ))
        })?;
        let metadata = std::fs::metadata(&root).map_err(|error| {
            CliError::usage(format!(
                "invalid web directory '{}': {error}",
                root.display()
            ))
        })?;
        if !metadata.is_dir() {
            return Err(CliError::usage(format!(
                "invalid web directory '{}': not a directory",
                root.display()
            )));
        }

        let index = root.join(INDEX_FILE);
        let index_metadata = std::fs::metadata(&index).map_err(|error| {
            CliError::usage(format!(
                "invalid web directory '{}': missing readable {INDEX_FILE} ({error})",
                root.display()
            ))
        })?;
        if !index_metadata.is_file() {
            return Err(CliError::usage(format!(
                "invalid web directory '{}': {INDEX_FILE} is not a regular file",
                root.display()
            )));
        }
        std::fs::File::open(&index).map_err(|error| {
            CliError::usage(format!(
                "invalid web directory '{}': {INDEX_FILE} is not readable ({error})",
                root.display()
            ))
        })?;

        Ok(Self {
            root: Arc::new(root),
            index: Arc::new(index),
        })
    }

    /// Canonical web root used for logging.
    pub(crate) fn root(&self) -> &Path {
        self.root.as_path()
    }

    /// Serve one non-API request: a real file if present, otherwise `index.html` for
    /// `GET`/`HEAD`; other methods are rejected by `ServeDir` with `405`.
    async fn serve(&self, request: Request) -> Response {
        if !is_safe_static_path(request.uri().path()) {
            return static_error(StatusCode::NOT_FOUND);
        }

        let service =
            ServeDir::new(self.root.as_path()).fallback(ServeFile::new(self.index.as_path()));
        let response = infallible(service.oneshot(request).await);
        let (parts, body) = response.into_parts();
        let mut response = Response::from_parts(parts, Body::new(body));
        add_static_headers(&mut response);
        response
    }
}

/// Combine the unchanged gateway router with static hosting.
///
/// API paths are dispatched to `gateway` (including its JSON 404 fallback); all other paths
/// are served by `web`. API requests and SSE streams never pass through the static service.
pub(crate) fn attach(gateway: Router, web: WebRoot) -> Router {
    Router::new().fallback(move |request: Request| {
        let gateway = gateway.clone();
        let web = web.clone();
        async move {
            if is_gateway_path(request.uri().path()) {
                infallible(gateway.oneshot(request).await)
            } else {
                web.serve(request).await
            }
        }
    })
}

/// Whether `raw_path` belongs to the gateway API namespaces.
fn is_gateway_path(raw_path: &str) -> bool {
    let Ok(decoded) = percent_decode_str(raw_path).decode_utf8() else {
        // Malformed paths are unknown to both layers; let the gateway produce its JSON 404.
        return true;
    };
    in_namespace(&decoded, GATEWAY_HEALTH_PATH) || in_namespace(&decoded, GATEWAY_API_PREFIX)
}

fn in_namespace(path: &str, prefix: &str) -> bool {
    let Some(prefix) = prefix.strip_prefix('/') else {
        return false;
    };
    path.trim_start_matches('/')
        .split('/')
        .next()
        .unwrap_or_default()
        .eq_ignore_ascii_case(prefix)
}

/// Reject paths that could resolve outside the web root (or are otherwise malformed) before
/// handing them to `ServeDir`, so they produce a hard 404 instead of the SPA fallback.
fn is_safe_static_path(raw_path: &str) -> bool {
    if !raw_path.starts_with('/') {
        return false;
    }
    let Ok(decoded) = percent_decode_str(raw_path).decode_utf8() else {
        return false;
    };
    if decoded.contains('\0') || decoded.contains('\\') {
        return false;
    }
    decoded.split('/').all(|segment| {
        segment != ".." && segment != "." && !(cfg!(windows) && segment.contains(':'))
    })
}

fn add_static_headers(response: &mut Response) {
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert("referrer-policy", HeaderValue::from_static("no-referrer"));
    headers.insert("x-frame-options", HeaderValue::from_static("DENY"));
}

fn static_error(status: StatusCode) -> Response {
    let mut response = status.into_response();
    add_static_headers(&mut response);
    response
}

fn infallible<T>(result: Result<T, Infallible>) -> T {
    match result {
        Ok(value) => value,
        Err(never) => match never {},
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::{Method, Request as HttpRequest};
    use tempfile::TempDir;

    const INDEX_MARKER: &str = "chiron-web-index-fixture";
    const SECRET_MARKER: &str = "TOP-SECRET-OUTSIDE-WEB-ROOT";

    fn fixture() -> (TempDir, WebRoot) {
        let dir = tempfile::tempdir().expect("tempdir");
        let web = dir.path().join("web");
        std::fs::create_dir_all(web.join("assets/fonts")).expect("web assets directory");
        std::fs::write(
            web.join("index.html"),
            format!("<!doctype html><title>{INDEX_MARKER}</title>"),
        )
        .expect("index.html");
        std::fs::write(
            web.join("chiron_web.js"),
            "export default function init() {}",
        )
        .expect("chiron_web.js");
        std::fs::write(web.join("chiron_web_bg.wasm"), b"\0asm\x01\0\0\0")
            .expect("chiron_web_bg.wasm");
        std::fs::write(
            web.join("assets/fonts/IBMPlexSans-Regular.ttf"),
            b"fake-font",
        )
        .expect("font");
        std::fs::write(dir.path().join("secret.txt"), SECRET_MARKER).expect("outside secret");
        let root = WebRoot::discover(&web).expect("valid web root");
        (dir, root)
    }

    fn app(web: WebRoot) -> Router {
        attach(
            chiron_gateway::router(chiron_gateway::AppState::default()),
            web,
        )
    }

    fn get(uri: &str) -> HttpRequest<Body> {
        request(Method::GET, uri)
    }

    fn request(method: Method, uri: &str) -> HttpRequest<Body> {
        HttpRequest::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .expect("test request")
    }

    async fn body_text(response: Response) -> String {
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX)
            .await
            .expect("read response body");
        String::from_utf8(bytes.to_vec()).expect("UTF-8 response body")
    }

    fn header(response: &Response, name: &str) -> String {
        response
            .headers()
            .get(name)
            .unwrap_or_else(|| panic!("missing header {name}"))
            .to_str()
            .expect("ASCII header value")
            .to_owned()
    }

    #[tokio::test]
    async fn serves_index_assets_and_spa_fallback_with_cache_and_security_headers() {
        let (_dir, root) = fixture();
        let app = app(root);

        for uri in [
            "/",
            "/chiron_web.js",
            "/chiron_web_bg.wasm",
            "/assets/fonts/IBMPlexSans-Regular.ttf",
            "/some/spa/route",
        ] {
            let response = app.clone().oneshot(get(uri)).await.expect("response");
            assert_eq!(response.status(), StatusCode::OK, "{uri}");
            assert_eq!(header(&response, "cache-control"), "no-cache", "{uri}");
            assert_eq!(
                header(&response, "x-content-type-options"),
                "nosniff",
                "{uri}"
            );
            assert_eq!(header(&response, "referrer-policy"), "no-referrer", "{uri}");
            assert_eq!(header(&response, "x-frame-options"), "DENY", "{uri}");
        }

        let index = app.clone().oneshot(get("/")).await.expect("index response");
        assert!(header(&index, "content-type").starts_with("text/html"));
        assert!(body_text(index).await.contains(INDEX_MARKER));

        let js = app
            .clone()
            .oneshot(get("/chiron_web.js"))
            .await
            .expect("js response");
        assert_eq!(header(&js, "content-type"), "text/javascript");
        assert!(body_text(js).await.contains("init"));

        let wasm = app
            .clone()
            .oneshot(get("/chiron_web_bg.wasm"))
            .await
            .expect("wasm response");
        assert_eq!(header(&wasm, "content-type"), "application/wasm");
        assert_eq!(body_text(wasm).await.as_bytes(), b"\0asm\x01\0\0\0");

        let font = app
            .clone()
            .oneshot(get("/assets/fonts/IBMPlexSans-Regular.ttf"))
            .await
            .expect("font response");
        assert_eq!(header(&font, "content-type"), "font/ttf");
        assert_eq!(body_text(font).await, "fake-font");

        let spa = app
            .clone()
            .oneshot(get("/some/spa/route"))
            .await
            .expect("spa response");
        assert!(header(&spa, "content-type").starts_with("text/html"));
        assert!(body_text(spa).await.contains(INDEX_MARKER));
    }

    #[tokio::test]
    async fn keeps_gateway_routes_authoritative_and_rejects_other_methods() {
        let (_dir, root) = fixture();
        let app = app(root);

        let health = app
            .clone()
            .oneshot(get("/healthz"))
            .await
            .expect("health response");
        assert_eq!(health.status(), StatusCode::OK);
        assert!(header(&health, "content-type").starts_with("application/json"));
        assert!(health.headers().get(header::CACHE_CONTROL).is_none());
        assert!(health.headers().get("x-content-type-options").is_none());
        assert_eq!(body_text(health).await, r#"{"status":"ok"}"#);

        for uri in ["/v1", "/v1/", "/v1/not-a-route"] {
            let response = app.clone().oneshot(get(uri)).await.expect("api 404");
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
            assert!(
                header(&response, "content-type").starts_with("application/json"),
                "{uri}"
            );
            assert!(
                response.headers().get(header::CACHE_CONTROL).is_none(),
                "{uri}"
            );
            let body = body_text(response).await;
            assert!(body.contains(r#""code":"not_found""#), "{uri}: {body}");
            assert!(!body.contains(INDEX_MARKER), "{uri}: {body}");
        }

        // An existing API route keeps its auth gate instead of being captured by static fallback.
        let protected = app
            .clone()
            .oneshot(get("/v1/sessions/nope/messages"))
            .await
            .expect("protected API route");
        assert_eq!(protected.status(), StatusCode::UNAUTHORIZED);
        assert!(header(&protected, "content-type").starts_with("application/json"));
        assert!(protected.headers().get(header::CACHE_CONTROL).is_none());
        let body = body_text(protected).await;
        assert!(!body.contains(INDEX_MARKER), "{body}");

        let health_unknown = app
            .clone()
            .oneshot(get("/healthz/unknown"))
            .await
            .expect("health namespace 404");
        assert_eq!(health_unknown.status(), StatusCode::NOT_FOUND);
        assert!(header(&health_unknown, "content-type").starts_with("application/json"));

        let head = app
            .clone()
            .oneshot(request(Method::HEAD, "/"))
            .await
            .expect("head index");
        assert_eq!(head.status(), StatusCode::OK);
        assert!(header(&head, "content-type").starts_with("text/html"));
        assert!(!header(&head, "content-length").is_empty());
        assert!(
            axum::body::to_bytes(head.into_body(), usize::MAX)
                .await
                .expect("read head body")
                .is_empty()
        );

        let post = app
            .clone()
            .oneshot(request(Method::POST, "/some/spa/route"))
            .await
            .expect("post static");
        assert_eq!(post.status(), StatusCode::METHOD_NOT_ALLOWED);
        assert_eq!(header(&post, "allow"), "GET,HEAD");
        assert!(post.headers().get(header::CACHE_CONTROL).is_some());

        let post_api = app
            .clone()
            .oneshot(request(Method::POST, "/v1/unknown"))
            .await
            .expect("post api");
        assert_eq!(post_api.status(), StatusCode::NOT_FOUND);
        assert!(header(&post_api, "content-type").starts_with("application/json"));
    }

    #[tokio::test]
    async fn rejects_traversal_encoded_dots_nul_and_backslash_without_leaking_outside_root() {
        let (_dir, root) = fixture();
        let app = app(root);

        for uri in [
            "/../secret.txt",
            "/%2e%2e/secret.txt",
            "/..%2fsecret.txt",
            "/%2e%2e%5csecret.txt",
            "/..%5csecret.txt",
            "/%00",
            "/index.html%00.txt",
        ] {
            let response = app
                .clone()
                .oneshot(get(uri))
                .await
                .expect("traversal response");
            assert_eq!(response.status(), StatusCode::NOT_FOUND, "{uri}");
            let body = body_text(response).await;
            assert!(!body.contains(SECRET_MARKER), "{uri}: {body}");
        }

        // Absolute-path attempts resolve under the web root (or are rejected), never the host path.
        let absolute = app
            .clone()
            .oneshot(get("/C:/Windows/win.ini"))
            .await
            .expect("absolute response");
        let body = body_text(absolute).await;
        assert!(!body.contains("[fonts]"), "host win.ini must not be served");
        assert!(!body.contains(SECRET_MARKER));
    }

    #[test]
    fn validate_web_dir_reports_usage_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let missing = dir.path().join("missing");
        let error = WebRoot::discover(&missing).expect_err("missing directory");
        assert!(matches!(error, CliError::Usage(_)));
        assert_eq!(error.exit_code(), crate::EXIT_USAGE);
        assert!(
            error.to_string().contains("invalid web directory"),
            "{error}"
        );

        let as_file = dir.path().join("file.txt");
        std::fs::write(&as_file, "not a dir").expect("file");
        let error = WebRoot::discover(&as_file).expect_err("file is not a directory");
        assert!(matches!(error, CliError::Usage(_)));
        assert!(error.to_string().contains("not a directory"), "{error}");

        let no_index = dir.path().join("no-index");
        std::fs::create_dir(&no_index).expect("web dir");
        let error = WebRoot::discover(&no_index).expect_err("missing index");
        assert!(matches!(error, CliError::Usage(_)));
        assert!(error.to_string().contains("index.html"), "{error}");

        let index_is_dir = dir.path().join("index-is-dir");
        std::fs::create_dir_all(index_is_dir.join("index.html")).expect("index directory");
        let error = WebRoot::discover(&index_is_dir).expect_err("directory index");
        assert!(matches!(error, CliError::Usage(_)));
        assert!(error.to_string().contains("not a regular file"), "{error}");
    }

    #[test]
    fn classifies_api_namespaces_and_unsafe_static_paths() {
        for path in [
            "/healthz",
            "/healthz/extra",
            "/v1",
            "/v1/",
            "/v1/sessions",
            "/v1%2funknown",
            "/v%31/unknown",
            "//v1/unknown",
            "//healthz",
            "/V1/unknown",
            "/HealthZ",
        ] {
            assert!(is_gateway_path(path), "{path} must stay on the gateway");
        }
        for path in ["/", "/index.html", "/v1x", "/healthzzing", "/assets/app.js"] {
            assert!(!is_gateway_path(path), "{path} must be static/SPA");
        }

        for path in [
            "/",
            "/index.html",
            "/chiron_web.js",
            "/assets/a/b.ttf",
            "/spa/deep/route",
            "/v1x",
        ] {
            assert!(
                is_safe_static_path(path),
                "{path} should be a safe static path"
            );
        }
        for path in [
            "/../secret",
            "/%2e%2e/secret",
            "/a/..%2fb",
            "/a%5cb",
            "/a%00b",
            "/%ff",
            "/./route",
            "no-leading-slash",
        ] {
            assert!(!is_safe_static_path(path), "{path} must be rejected");
        }
    }
}
