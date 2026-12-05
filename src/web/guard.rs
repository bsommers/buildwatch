//! Request checks (docs/PLAN.md section 7) and security headers.
//!
//! - Every request: `Host` must name the bind (`127.0.0.1:<port>`, `localhost:<port>`, ...),
//!   which blocks DNS rebinding.
//! - `/api` requests: a present `Origin` must be ours, and `Sec-Fetch-Site`, when the browser
//!   sends it, must not be `cross-site` / `same-site`.
//! - POST: `Origin` is required and must be ours, and `X-CSRF-Token` must equal the per-process
//!   token embedded in the page (constant-time compare).
//! - Every response: CSP without inline script, `nosniff`, no framing, no referrer, no caching.

use std::net::SocketAddr;
use std::sync::Arc;

use axum::extract::{Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use subtle::ConstantTimeEq;

/// Header carrying the CSRF token on every POST.
pub const CSRF_HEADER: &str = "x-csrf-token";

const CSP: &str = "default-src 'none'; script-src 'self'; style-src 'self'; img-src 'self'; \
                   connect-src 'self'; base-uri 'none'; form-action 'none'; \
                   frame-ancestors 'none'";

#[derive(Debug)]
pub(crate) struct Guard {
    hosts: Vec<String>,
    origins: Vec<String>,
    csrf: Vec<u8>,
}

/// `Host` values accepted for `bind` (lowercase, with port).
pub fn allowed_hosts(bind: SocketAddr) -> Vec<String> {
    let port = bind.port();
    let ip = match bind {
        SocketAddr::V4(a) => a.ip().to_string(),
        SocketAddr::V6(a) => format!("[{}]", a.ip()),
    };
    vec![format!("localhost:{port}"), format!("{ip}:{port}")]
}

impl Guard {
    pub(crate) fn new(bind: SocketAddr, csrf: &str) -> Self {
        let hosts = allowed_hosts(bind);
        let origins = hosts.iter().map(|h| format!("http://{h}")).collect();
        Self {
            hosts,
            origins,
            csrf: csrf.as_bytes().to_vec(),
        }
    }

    fn host_ok(&self, req: &Request) -> bool {
        let host = req
            .headers()
            .get(header::HOST)
            .and_then(|v| v.to_str().ok())
            .map(str::to_owned)
            .or_else(|| req.uri().authority().map(|a| a.as_str().to_owned()));
        host.is_some_and(|h| self.hosts.iter().any(|a| a.eq_ignore_ascii_case(h.trim())))
    }

    fn origin(&self, headers: &HeaderMap) -> Option<Result<(), ()>> {
        let o = headers.get(header::ORIGIN)?;
        let ok = o
            .to_str()
            .is_ok_and(|o| self.origins.iter().any(|a| a.eq_ignore_ascii_case(o)));
        Some(if ok { Ok(()) } else { Err(()) })
    }

    fn csrf_ok(&self, headers: &HeaderMap) -> bool {
        if self.csrf.len() < 32 {
            return false; // no token configured: refuse every POST
        }
        headers
            .get(CSRF_HEADER)
            .is_some_and(|v| bool::from(v.as_bytes().ct_eq(&self.csrf)))
    }
}

fn deny(why: &'static str) -> Response {
    let body = axum::Json(serde_json::json!({ "error": format!("forbidden: {why}") }));
    with_headers((StatusCode::FORBIDDEN, body).into_response())
}

fn with_headers(mut r: Response) -> Response {
    let h = r.headers_mut();
    let set = |h: &mut HeaderMap, k: header::HeaderName, v: &'static str| {
        h.insert(k, HeaderValue::from_static(v));
    };
    set(h, header::CONTENT_SECURITY_POLICY, CSP);
    set(h, header::X_CONTENT_TYPE_OPTIONS, "nosniff");
    set(h, header::X_FRAME_OPTIONS, "DENY");
    set(h, header::REFERRER_POLICY, "no-referrer");
    set(h, header::CACHE_CONTROL, "no-store");
    set(
        h,
        header::HeaderName::from_static("cross-origin-resource-policy"),
        "same-origin",
    );
    r
}

pub(crate) async fn check(State(g): State<Arc<Guard>>, req: Request, next: Next) -> Response {
    if !g.host_ok(&req) {
        return deny("Host header does not name this server");
    }
    let api = req.uri().path().starts_with("/api/") || req.uri().path() == "/api";
    let headers = req.headers();
    let origin = g.origin(headers);
    if api && origin == Some(Err(())) {
        return deny("cross-origin request");
    }
    if api {
        let site = headers
            .get("sec-fetch-site")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        if site.eq_ignore_ascii_case("cross-site") || site.eq_ignore_ascii_case("same-site") {
            return deny("cross-site request");
        }
    }
    if req.method() != Method::GET && req.method() != Method::HEAD {
        if origin != Some(Ok(())) {
            return deny("missing or foreign Origin");
        }
        if !g.csrf_ok(headers) {
            return deny("missing or wrong CSRF token");
        }
    }
    with_headers(next.run(req).await)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hosts_for_loopback_binds() {
        let v4: SocketAddr = "127.0.0.1:8792".parse().unwrap();
        assert_eq!(allowed_hosts(v4), ["localhost:8792", "127.0.0.1:8792"]);
        let v6: SocketAddr = "[::1]:9000".parse().unwrap();
        assert_eq!(allowed_hosts(v6), ["localhost:9000", "[::1]:9000"]);
    }

    #[test]
    fn short_token_refuses_all_posts() {
        let g = Guard::new("127.0.0.1:1".parse().unwrap(), "");
        let mut h = HeaderMap::new();
        h.insert(CSRF_HEADER, HeaderValue::from_static(""));
        assert!(!g.csrf_ok(&h));
    }
}
