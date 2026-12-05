//! The embedded page: `web/index.html`, `web/app.js`, `web/style.css` (plain JS, no build step).
//! The per-process CSRF token is put into a `<meta>` tag of the page; `app.js` reads it from
//! there (the CSP allows no inline script).

use axum::extract::State;
use axum::http::{StatusCode, header};
use axum::response::{Html, IntoResponse, Response};

use super::AppState;

const INDEX_HTML: &str = include_str!("../../web/index.html");
const APP_JS: &str = include_str!("../../web/app.js");
const STYLE_CSS: &str = include_str!("../../web/style.css");
const TOKEN_SLOT: &str = "{{CSRF_TOKEN}}";

/// The page with `token` filled in. Only hex tokens are inserted (anything else leaves the slot
/// empty, so every POST is refused).
pub(crate) fn page(token: &str) -> String {
    let safe = if token.bytes().all(|b| b.is_ascii_hexdigit()) {
        token
    } else {
        ""
    };
    INDEX_HTML.replace(TOKEN_SLOT, safe)
}

pub(crate) async fn index(State(s): State<AppState>) -> Html<String> {
    Html(s.page.to_string())
}

pub(crate) async fn app_js() -> Response {
    (
        [(header::CONTENT_TYPE, "text/javascript; charset=utf-8")],
        APP_JS,
    )
        .into_response()
}

pub(crate) async fn style_css() -> Response {
    (
        [(header::CONTENT_TYPE, "text/css; charset=utf-8")],
        STYLE_CSS,
    )
        .into_response()
}

pub(crate) async fn not_found() -> Response {
    (StatusCode::NOT_FOUND, "not found\n").into_response()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_slot_is_filled_once_and_only_with_hex() {
        assert_eq!(INDEX_HTML.matches(TOKEN_SLOT).count(), 1);
        assert!(page("abc123").contains("content=\"abc123\""));
        assert!(page("\"><script>").contains("content=\"\""));
    }

    #[test]
    fn page_has_no_inline_script() {
        assert!(!INDEX_HTML.contains("<script>"));
        assert!(INDEX_HTML.contains("<script src=\"/app.js\""));
        assert!(!APP_JS.contains("innerHTML"), "textContent only");
        assert!(!APP_JS.contains("outerHTML") && !APP_JS.contains("insertAdjacentHTML"));
        assert!(!APP_JS.contains("eval("));
    }
}
