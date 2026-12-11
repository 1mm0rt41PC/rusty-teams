use axum::body::Body;
use axum::extract::State;
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_CREDENTIALS, ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS,
    ACCESS_CONTROL_ALLOW_ORIGIN, ACCESS_CONTROL_EXPOSE_HEADERS, ACCESS_CONTROL_MAX_AGE,
    ACCESS_CONTROL_REQUEST_HEADERS, AUTHORIZATION, HOST, ORIGIN,
};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use subtle::ConstantTimeEq;

pub const MAX_BODY_BYTES: usize = 24 * 1024 * 1024;
const LOOPBACK_HOSTS: [&str; 2] = ["127.0.0.1", "localhost"];
const BEARER_PREFIX: &str = "Bearer ";
/// Methods the streamable-HTTP transport uses: POST to send, GET for the SSE
/// stream, DELETE to end a session, plus the preflight itself.
const ALLOW_METHODS: &str = "GET, POST, DELETE, OPTIONS";
/// Headers a browser MCP client sends when the preflight names none explicitly.
const DEFAULT_ALLOW_HEADERS: &str =
    "authorization, content-type, mcp-session-id, mcp-protocol-version, last-event-id";
/// Response headers the client JS must be able to read (the session id).
const EXPOSE_HEADERS: &str = "mcp-session-id";
const PREFLIGHT_MAX_AGE: &str = "86400";

#[derive(Clone)]
pub struct AuthState {
    pub port: u16,
    pub token: String,
    /// Extra loopback origins to accept besides the server's own, e.g. a
    /// browser-based MCP client served from `http://127.0.0.1:8480`. The
    /// policy keeps this loopback-only; see `AgentPolicy::extra_allowed_origins`.
    pub extra_origins: Vec<String>,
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
            .chain(self.extra_origins.iter().cloned())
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
                    .iter()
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

pub async fn require_auth(
    State(auth): State<AuthState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    let headers = request.headers();
    let origin = header_text(headers, ORIGIN).map(str::to_owned);
    let origin_ok = auth.origin_allowed(headers);

    // A CORS preflight carries no credentials, so it is answered before the
    // token check. The browser only sends the real request if this response
    // names the origin, so the CORS headers go out only for an allowed
    // loopback origin; a disallowed one gets a bare 204 and is blocked.
    if request.method() == Method::OPTIONS {
        let requested = header_text(headers, ACCESS_CONTROL_REQUEST_HEADERS).map(str::to_owned);
        let mut response = StatusCode::NO_CONTENT.into_response();
        if origin_ok && let Some(origin) = origin.as_deref() {
            set_preflight_cors(response.headers_mut(), origin, requested.as_deref());
        }
        return response;
    }

    if !auth.host_allowed(headers) || !origin_ok {
        return StatusCode::FORBIDDEN.into_response();
    }
    if !auth.token_valid(headers) {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    let mut response = next.run(request).await;
    // Origin passed `origin_allowed` above, so when one is present it is allowed.
    if let Some(origin) = origin.as_deref() {
        set_actual_cors(response.headers_mut(), origin);
    }
    response
}

/// CORS headers for a preflight `OPTIONS`, answering which methods and request
/// headers the browser may use for the real request.
fn set_preflight_cors(response: &mut HeaderMap, origin: &str, requested_headers: Option<&str>) {
    if let Ok(value) = HeaderValue::from_str(origin) {
        response.insert(ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
    response.insert(
        ACCESS_CONTROL_ALLOW_METHODS,
        HeaderValue::from_static(ALLOW_METHODS),
    );
    let allow_headers = requested_headers
        .and_then(|value| HeaderValue::from_str(value).ok())
        .unwrap_or_else(|| HeaderValue::from_static(DEFAULT_ALLOW_HEADERS));
    response.insert(ACCESS_CONTROL_ALLOW_HEADERS, allow_headers);
    response.insert(
        ACCESS_CONTROL_ALLOW_CREDENTIALS,
        HeaderValue::from_static("true"),
    );
    response.insert(
        ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(EXPOSE_HEADERS),
    );
    response.insert(
        ACCESS_CONTROL_MAX_AGE,
        HeaderValue::from_static(PREFLIGHT_MAX_AGE),
    );
}

/// CORS headers for the real response, so the browser hands the body and the
/// session id back to the page.
fn set_actual_cors(response: &mut HeaderMap, origin: &str) {
    if let Ok(value) = HeaderValue::from_str(origin) {
        response.insert(ACCESS_CONTROL_ALLOW_ORIGIN, value);
    }
    response.insert(
        ACCESS_CONTROL_ALLOW_CREDENTIALS,
        HeaderValue::from_static("true"),
    );
    response.insert(
        ACCESS_CONTROL_EXPOSE_HEADERS,
        HeaderValue::from_static(EXPOSE_HEADERS),
    );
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
            extra_origins: Vec::new(),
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
    fn a_configured_extra_origin_is_allowed() {
        let auth = AuthState {
            port: 47615,
            token: "secret".to_owned(),
            extra_origins: vec!["http://127.0.0.1:8480".to_owned()],
        };
        let cases = [
            ("http://127.0.0.1:8480", true),
            ("http://127.0.0.1:47615", true),
            ("http://127.0.0.1:9999", false),
        ];
        for (origin, allowed) in cases {
            let map = headers(&[(ORIGIN, origin)]);
            assert_eq!(auth.origin_allowed(&map), allowed, "{origin}");
        }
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
