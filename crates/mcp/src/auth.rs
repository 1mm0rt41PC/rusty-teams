use std::sync::Arc;

use axum::body::Body;
use axum::extract::State;
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_EXPOSE_HEADERS, ACCESS_CONTROL_MAX_AGE, ACCESS_CONTROL_REQUEST_HEADERS,
    ACCESS_CONTROL_REQUEST_METHOD, AUTHORIZATION, HOST, ORIGIN, VARY,
};
use axum::http::{HeaderMap, HeaderName, HeaderValue, Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use subtle::ConstantTimeEq;

pub const MAX_BODY_BYTES: usize = 24 * 1024 * 1024;
const LOOPBACK_HOSTS: [&str; 2] = ["127.0.0.1", "localhost"];
const BEARER_PREFIX: &str = "Bearer ";
const CORS_METHODS: &str = "GET, POST, DELETE, OPTIONS";
const CORS_HEADERS: &str =
    "authorization, content-type, accept, mcp-session-id, mcp-protocol-version, last-event-id";
const CORS_EXPOSED: &str = "mcp-session-id, mcp-protocol-version";
const CORS_MAX_AGE: &str = "600";
/// Chrome's Private Network Access asks before a public page calls a loopback server.
const REQUEST_PRIVATE_NETWORK: &str = "access-control-request-private-network";
const ALLOW_PRIVATE_NETWORK: &str = "access-control-allow-private-network";

/// The configured origins, read at each request so a change applies without a restart.
pub type OriginList = Arc<dyn Fn() -> Vec<String> + Send + Sync>;

#[derive(Clone)]
pub struct AuthState {
    pub port: u16,
    pub token: String,
    pub extra_origins: OriginList,
}

/// `scheme://host[:port]` as a browser sends it in `Origin` (lowercase host, no default port,
/// no path). Wildcards are refused: each web page is named.
pub fn normalize_origin(text: &str) -> Result<String, String> {
    let trimmed = text.trim().trim_end_matches('/');
    let invalid = || format!("{trimmed:?} is not an origin like http://127.0.0.1:8480");
    let url = url::Url::parse(trimmed).map_err(|_| invalid())?;
    let plain = matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some_and(|host| !host.is_empty())
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
        && url.username().is_empty()
        && url.password().is_none();
    if !plain {
        return Err(invalid());
    }
    Ok(url.origin().ascii_serialization())
}

/// Origins separated by commas, spaces or lines, cleaned and without duplicates.
pub fn parse_origins(text: &str) -> Result<Vec<String>, String> {
    let mut origins: Vec<String> = Vec::new();
    for part in text
        .split(|character: char| character == ',' || character.is_whitespace())
        .filter(|part| !part.is_empty())
    {
        let origin = normalize_origin(part)?;
        if !origins.contains(&origin) {
            origins.push(origin);
        }
    }
    Ok(origins)
}

impl AuthState {
    pub fn allowed_hosts(&self) -> Vec<String> {
        LOOPBACK_HOSTS
            .iter()
            .map(|host| format!("{host}:{}", self.port))
            .collect()
    }

    pub fn allowed_origins(&self) -> Vec<String> {
        self.allowed_hosts()
            .into_iter()
            .map(|authority| format!("http://{authority}"))
            .collect()
    }

    fn host_allowed(&self, headers: &HeaderMap) -> bool {
        header_text(headers, HOST)
            .is_some_and(|host| self.allowed_hosts().iter().any(|allowed| allowed == host))
    }

    fn origin_allowed(&self, headers: &HeaderMap) -> bool {
        match headers.get(ORIGIN) {
            None => true,
            Some(origin) => origin.to_str().is_ok_and(|origin| {
                self.allowed_origins()
                    .into_iter()
                    .chain((self.extra_origins)())
                    .any(|allowed| allowed == origin)
            }),
        }
    }

    fn token_valid(&self, headers: &HeaderMap) -> bool {
        header_text(headers, AUTHORIZATION)
            .and_then(|value| value.strip_prefix(BEARER_PREFIX))
            .is_some_and(|presented| presented.as_bytes().ct_eq(self.token.as_bytes()).into())
    }
}

fn header_text(headers: &HeaderMap, name: axum::http::HeaderName) -> Option<&str> {
    headers.get(name)?.to_str().ok()
}

/// Host and Origin first (DNS rebinding, cross-site pages), then the token. A browser's CORS
/// preflight carries no token: it is answered for an allowed origin only.
pub async fn require_auth(
    State(auth): State<AuthState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let headers = request.headers();
    if !auth.host_allowed(headers) || !auth.origin_allowed(headers) {
        return StatusCode::FORBIDDEN.into_response();
    }
    let origin = headers.get(ORIGIN).cloned();
    if let Some(origin) = &origin
        && request.method() == Method::OPTIONS
        && headers.contains_key(ACCESS_CONTROL_REQUEST_METHOD)
    {
        return preflight(origin, headers);
    }
    let mut response = if auth.token_valid(headers) {
        next.run(request).await
    } else {
        StatusCode::UNAUTHORIZED.into_response()
    };
    if let Some(origin) = origin {
        let headers = response.headers_mut();
        allow_origin(headers, origin);
        headers.insert(
            ACCESS_CONTROL_EXPOSE_HEADERS,
            HeaderValue::from_static(CORS_EXPOSED),
        );
    }
    response
}

fn allow_origin(headers: &mut HeaderMap, origin: HeaderValue) {
    headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    headers.append(VARY, HeaderValue::from_static("origin"));
}

fn preflight(origin: &HeaderValue, request: &HeaderMap) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    let headers = response.headers_mut();
    allow_origin(headers, origin.clone());
    headers.insert(
        ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(CORS_METHODS),
    );
    // The token is still checked on the real request, so any header the page asks for is fine.
    let allowed_headers = request
        .get(ACCESS_CONTROL_REQUEST_HEADERS)
        .cloned()
        .unwrap_or_else(|| HeaderValue::from_static(CORS_HEADERS));
    headers.insert(ACCESS_CONTROL_ALLOW_HEADERS, allowed_headers);
    headers.insert(
        ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static(CORS_MAX_AGE),
    );
    if request
        .get(REQUEST_PRIVATE_NETWORK)
        .is_some_and(|value| value == "true")
    {
        headers.insert(
            HeaderName::from_static(ALLOW_PRIVATE_NETWORK),
            HeaderValue::from_static("true"),
        );
    }
    response
}

pub async fn healthz() -> &'static str {
    "ok"
}

#[cfg(test)]
mod tests {
    use axum::http::HeaderValue;

    use super::*;

    fn auth() -> AuthState {
        AuthState {
            port: 47615,
            token: "secret".to_owned(),
            extra_origins: Arc::new(|| vec!["http://127.0.0.1:8480".to_owned()]),
        }
    }

    fn headers(pairs: &[(axum::http::HeaderName, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(name.clone(), HeaderValue::from_str(value).unwrap());
        }
        map
    }

    #[test]
    fn host_must_be_loopback_with_the_port() {
        let cases = [
            ("127.0.0.1:47615", true),
            ("localhost:47615", true),
            ("localhost:1", false),
            ("127.0.0.1", false),
            ("evil.example:47615", false),
            ("evil.example", false),
        ];
        for (host, allowed) in cases {
            assert_eq!(
                auth().host_allowed(&headers(&[(HOST, host)])),
                allowed,
                "{host}"
            );
        }
        assert!(!auth().host_allowed(&HeaderMap::new()));
    }

    #[test]
    fn origin_is_absent_or_loopback() {
        let cases = [
            (None, true),
            (Some("http://127.0.0.1:47615"), true),
            (Some("http://localhost:47615"), true),
            (Some("http://127.0.0.1:8480"), true),
            (Some("http://127.0.0.1:8481"), false),
            (Some("https://localhost:47615"), false),
            (Some("http://evil.example"), false),
            (Some("null"), false),
        ];
        for (origin, allowed) in cases {
            let map = origin.map_or_else(HeaderMap::new, |value| headers(&[(ORIGIN, value)]));
            assert_eq!(auth().origin_allowed(&map), allowed, "{origin:?}");
        }
    }

    #[test]
    fn origins_are_written_as_a_browser_sends_them() {
        assert_eq!(
            normalize_origin(" HTTP://LocalHost:8480/ ").unwrap(),
            "http://localhost:8480"
        );
        assert_eq!(
            normalize_origin("https://app.example.com:443").unwrap(),
            "https://app.example.com"
        );
        for bad in [
            "*",
            "localhost:8480",
            "http://localhost:8480/app",
            "http://localhost:8480?x=1",
            "ftp://localhost",
            "http://user@localhost",
        ] {
            assert!(normalize_origin(bad).is_err(), "{bad}");
        }
        assert_eq!(
            parse_origins("http://127.0.0.1:8480, http://127.0.0.1:8480\nhttps://a.example")
                .unwrap(),
            ["http://127.0.0.1:8480", "https://a.example"]
        );
        assert!(parse_origins("http://ok.example, *").is_err());
        assert_eq!(parse_origins("  ").unwrap(), Vec::<String>::new());
    }

    #[test]
    fn token_needs_the_exact_bearer_value() {
        let cases = [
            ("Bearer secret", true),
            ("Bearer secre", false),
            ("Bearer secrets", false),
            ("bearer secret", false),
            ("secret", false),
        ];
        for (value, valid) in cases {
            assert_eq!(
                auth().token_valid(&headers(&[(AUTHORIZATION, value)])),
                valid,
                "{value}"
            );
        }
        assert!(!auth().token_valid(&HeaderMap::new()));
    }
}
