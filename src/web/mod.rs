//! HTTP server: JSON API and server-rendered management UI.
mod api;
mod pages;
mod session;

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{DefaultBodyLimit, Request, State};
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::Router;
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::timeout::TimeoutLayer;
use tower_http::trace::TraceLayer;

use crate::auth::{AuthError, AuthenticatedUser, DematoAuth};
use crate::definition::Registry;
use crate::engine::Actor;
use crate::service::Running;
use crate::store::Store;
use session::{LoginThrottle, SessionStore};

/// What all request handlers share.
#[derive(Clone)]
pub struct AppState {
    store: Arc<Store>,
    registry: Arc<Registry>,
    auth: Arc<DematoAuth>,
    sessions: Arc<SessionStore>,
    throttle: Arc<LoginThrottle>,
    /// Path below which the routes are mounted; empty for the root.
    base: Arc<str>,
    _running: Option<Arc<Running>>,
}

impl AppState {
    /// State with an empty session store.
    pub fn new(
        store: Arc<Store>,
        registry: Arc<Registry>,
        auth: DematoAuth,
        session_ttl_minutes: i64,
        secure_cookie: bool,
    ) -> Self {
        Self {
            store,
            registry,
            auth: Arc::new(auth),
            sessions: Arc::new(SessionStore::new(session_ttl_minutes, secure_cookie)),
            throttle: Arc::new(LoginThrottle::default()),
            base: "".into(),
            _running: None,
        }
    }

    /// Keeps the background work running as long as there is a router.
    pub(crate) fn keep(mut self, running: Arc<Running>) -> Self {
        self._running = Some(running);
        self
    }

    /// For routes that are mounted below a path.
    pub(crate) fn below(mut self, prefix: &str) -> Self {
        self.base = prefix.into();
        self
    }

    pub(crate) fn auth_mode(&self) -> &DematoAuth {
        &self.auth
    }

    /// Address of the overview.
    fn home(&self) -> &str {
        if self.base.is_empty() {
            "/"
        } else {
            &self.base
        }
    }

    /// The user from the session cookie, else from request headers.
    async fn identify(&self, headers: &HeaderMap) -> Result<AuthenticatedUser, AuthError> {
        if let Some(user) = self.sessions.resolve(headers) {
            return Ok(user);
        }

        let headers = header_map(headers);
        let auth = Arc::clone(&self.auth);
        let username = session::basic_username(&headers);
        if let Some(username) = &username {
            if self.throttle.is_blocked(username) {
                return Err(AuthError::throttled());
            }
        }
        // Password hashing and registered logins block, so keep them off the async threads.
        let result = tokio::task::spawn_blocking(move || auth.authenticate_headers(&headers))
            .await
            .unwrap_or_else(|_| Err(AuthError::throttled()));
        if let Some(username) = &username {
            self.throttle.record(username, result.is_ok());
        }
        result?.ok_or_else(AuthError::throttled)
    }

    async fn login(
        &self,
        username: String,
        password: String,
    ) -> Result<(AuthenticatedUser, String), AuthError> {
        if self.throttle.is_blocked(&username) {
            return Err(AuthError::throttled());
        }
        let auth = Arc::clone(&self.auth);
        let name = username.clone();
        let result = tokio::task::spawn_blocking(move || auth.authenticate_login(&name, &password))
            .await
            .unwrap_or_else(|_| Err(AuthError::throttled()));
        self.throttle.record(&username, result.is_ok());
        let user = result?;
        let cookie = self.sessions.create(user.clone(), self.home());
        Ok((user, cookie))
    }
}

fn actor(user: &AuthenticatedUser) -> Actor {
    Actor {
        name: user.username.clone(),
        roles: user.roles.clone(),
    }
}

fn header_map(headers: &HeaderMap) -> std::collections::BTreeMap<String, String> {
    headers
        .iter()
        .filter_map(|(name, value)| {
            Some((name.as_str().to_string(), value.to_str().ok()?.to_string()))
        })
        .collect()
}

/// Rejects state-changing requests that a foreign website made the browser send.
/// Needed because Basic auth, proxy auth and open mode work without our cookie.
async fn reject_cross_site(State(_): State<AppState>, request: Request, next: Next) -> Response {
    if !matches!(
        *request.method(),
        Method::GET | Method::HEAD | Method::OPTIONS
    ) {
        let headers = request.headers();
        let text = |name: &str| headers.get(name).and_then(|value| value.to_str().ok());
        let foreign_origin = text("origin")
            .is_some_and(|origin| origin.split_once("://").map(|(_, host)| host) != text("host"));
        let cross_site = text("sec-fetch-site").is_some_and(|site| site == "cross-site");
        if foreign_origin || cross_site {
            return (StatusCode::FORBIDDEN, "cross-site request rejected").into_response();
        }
    }
    next.run(request).await
}

/// API and UI.
pub fn router(state: AppState) -> Router {
    let security = |name: HeaderName, value: &'static str| {
        SetResponseHeaderLayer::if_not_present(name, HeaderValue::from_static(value))
    };

    Router::new()
        .merge(api::routes())
        .merge(pages::routes())
        .layer(middleware::from_fn_with_state(
            state.clone(),
            reject_cross_site,
        ))
        .layer(DefaultBodyLimit::max(1024 * 1024))
        .layer(TimeoutLayer::with_status_code(
            StatusCode::REQUEST_TIMEOUT,
            Duration::from_secs(30),
        ))
        .layer(security(header::CACHE_CONTROL, "no-store"))
        .layer(security(
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'self'; form-action 'self'; frame-ancestors 'none'; base-uri 'none'",
        ))
        .layer(security(header::X_CONTENT_TYPE_OPTIONS, "nosniff"))
        .layer(security(header::X_FRAME_OPTIONS, "DENY"))
        .layer(security(header::REFERRER_POLICY, "same-origin"))
        .layer(TraceLayer::new_for_http())
        .with_state(state)
}
