use crate::hub::AgentHub;
use axum::body::Body;
use axum::extract::State;
use axum::http::header::{
    ACCESS_CONTROL_ALLOW_HEADERS, ACCESS_CONTROL_ALLOW_METHODS, ACCESS_CONTROL_ALLOW_ORIGIN,
    ACCESS_CONTROL_MAX_AGE, AUTHORIZATION, HOST, ORIGIN, VARY,
};
use axum::http::{HeaderMap, HeaderValue, Method, Request, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use std::sync::Arc;
use subtle::ConstantTimeEq;

#[derive(Clone, Debug)]
pub(crate) enum Caller {
    Global,
    Session(String),
}

impl Caller {
    pub(crate) fn session_id(&self) -> Option<&str> {
        match self {
            Self::Global => None,
            Self::Session(id) => Some(id),
        }
    }
}

pub const MAX_BODY_BYTES: usize = 24 * 1024 * 1024;
const LOOPBACK_HOSTS: [&str; 2] = ["127.0.0.1", "localhost"];
const BEARER_PREFIX: &str = "Bearer ";

#[derive(Clone)]
pub struct AuthState {
    pub port: u16,
    pub token: String,
    pub hub: Arc<AgentHub>,
}

impl AuthState {
    pub fn allowed_hosts(&self) -> Vec<String> {
        LOOPBACK_HOSTS
            .iter()
            .map(|host| format!("{host}:{}", self.port))
            .collect()
    }

    pub fn allowed_origins(&self) -> Vec<String> {
        let mut origins: Vec<String> = self
            .allowed_hosts()
            .into_iter()
            .map(|authority| format!("http://{authority}"))
            .collect();
        // Extra browser origins the user configured, on top of loopback.
        origins.extend(self.hub.policy().cors_origins.iter().cloned());
        origins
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
    mut request: Request<Body>,
    next: Next,
) -> Response {
    let headers = request.headers();
    let host_ok = auth.host_allowed(headers);
    let origin_ok = auth.origin_allowed(headers);
    // The origin header, kept only when it is one we allow, to echo back for CORS.
    let allowed_origin = header_text(headers, ORIGIN)
        .filter(|_| origin_ok)
        .and_then(|origin| HeaderValue::from_str(origin).ok());

    // A CORS preflight carries no credentials: answer it here before the token check.
    if request.method() == Method::OPTIONS {
        if host_ok && origin_ok {
            return cors_preflight(allowed_origin);
        }
        return StatusCode::FORBIDDEN.into_response();
    }
    if !host_ok || !origin_ok {
        return StatusCode::FORBIDDEN.into_response();
    }
    let caller = if auth.token_valid(headers) {
        Caller::Global
    } else if let Some(session) = header_text(headers, AUTHORIZATION)
        .and_then(|value| value.strip_prefix(BEARER_PREFIX))
        .and_then(|token| auth.hub.authenticate_session(token))
    {
        Caller::Session(session)
    } else {
        return StatusCode::UNAUTHORIZED.into_response();
    };
    request.extensions_mut().insert(caller);
    let mut response = next.run(request).await;
    // Let an allowed browser origin read the response.
    if let Some(origin) = allowed_origin {
        let response_headers = response.headers_mut();
        response_headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        response_headers.insert(VARY, HeaderValue::from_static("Origin"));
    }
    response
}

/// Answer a CORS preflight for an allowed origin.
fn cors_preflight(allowed_origin: Option<HeaderValue>) -> Response {
    let mut response = StatusCode::NO_CONTENT.into_response();
    if let Some(origin) = allowed_origin {
        let headers = response.headers_mut();
        headers.insert(ACCESS_CONTROL_ALLOW_ORIGIN, origin);
        headers.insert(
            ACCESS_CONTROL_ALLOW_METHODS,
            HeaderValue::from_static("GET, POST, DELETE, OPTIONS"),
        );
        headers.insert(
            ACCESS_CONTROL_ALLOW_HEADERS,
            HeaderValue::from_static("authorization, content-type, mcp-session-id, mcp-protocol-version"),
        );
        headers.insert(ACCESS_CONTROL_MAX_AGE, HeaderValue::from_static("600"));
        headers.insert(VARY, HeaderValue::from_static("Origin"));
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
            hub: AgentHub::new(
                Arc::new(store::Store::open_in_memory().unwrap()),
                crate::policy::AgentPolicy::default(),
                tokio::sync::mpsc::unbounded_channel().0,
            ),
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
    fn configured_cors_origins_are_allowed_on_top_of_loopback() {
        let policy = crate::policy::AgentPolicy {
            cors_origins: vec!["https://app.example.com".to_owned()],
            ..Default::default()
        };
        let auth = AuthState {
            port: 47615,
            token: "secret".to_owned(),
            hub: AgentHub::new(
                Arc::new(store::Store::open_in_memory().unwrap()),
                policy,
                tokio::sync::mpsc::unbounded_channel().0,
            ),
        };
        // The configured origin and loopback are allowed; nothing else is.
        assert!(auth.origin_allowed(&headers(&[(ORIGIN, "https://app.example.com")])));
        assert!(auth.origin_allowed(&headers(&[(ORIGIN, "http://127.0.0.1:47615")])));
        assert!(!auth.origin_allowed(&headers(&[(ORIGIN, "https://evil.example.com")])));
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
