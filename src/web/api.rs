//! JSON API. Everything except health, readiness and login needs a user; what
//! the user may change is decided by the machine definitions.
use axum::extract::rejection::JsonRejection;
use axum::extract::{FromRequestParts, Path, Query, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{json, Map, Value};
use uuid::Uuid;

use super::{actor, AppState};
use crate::auth::{AuthError, AuthenticatedUser, LoginRequest};
use crate::definition::Machine;
use crate::engine::{self, NewInstance};
use crate::store::{Command, Detail, Filter};

pub enum ApiError {
    Auth(AuthError),
    BadBody(JsonRejection),
    Engine(engine::Error),
}

impl From<engine::Error> for ApiError {
    fn from(error: engine::Error) -> Self {
        Self::Engine(error)
    }
}

impl From<JsonRejection> for ApiError {
    fn from(rejection: JsonRejection) -> Self {
        Self::BadBody(rejection)
    }
}

/// HTTP status and client-safe message for a failed operation.
pub fn classify(error: &engine::Error) -> (StatusCode, String) {
    let status = match error {
        engine::Error::NotFound(_) => StatusCode::NOT_FOUND,
        engine::Error::Conflict(_) => StatusCode::CONFLICT,
        engine::Error::Invalid(_) => StatusCode::UNPROCESSABLE_ENTITY,
        engine::Error::Forbidden(_) => StatusCode::FORBIDDEN,
        engine::Error::Storage(cause) => {
            tracing::error!(error = %format!("{cause:#}"), "request failed");
            return (
                StatusCode::INTERNAL_SERVER_ERROR,
                "internal error".to_string(),
            );
        }
    };
    (status, error.to_string())
}

fn error_body(status: StatusCode, message: impl Into<String>) -> Response {
    (status, Json(json!({ "error": message.into() }))).into_response()
}

impl IntoResponse for ApiError {
    fn into_response(self) -> Response {
        match self {
            Self::Auth(error) => {
                let challenge = error.challenge.clone();
                let mut response = error_body(StatusCode::UNAUTHORIZED, error.message);
                if let Some(value) = challenge.and_then(|value| value.parse().ok()) {
                    response
                        .headers_mut()
                        .insert(header::WWW_AUTHENTICATE, value);
                }
                response
            }
            Self::BadBody(rejection) => error_body(rejection.status(), rejection.body_text()),
            Self::Engine(error) => {
                let (status, message) = classify(&error);
                error_body(status, message)
            }
        }
    }
}

struct Authorized(AuthenticatedUser);

impl FromRequestParts<AppState> for Authorized {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, state: &AppState) -> Result<Self, ApiError> {
        state
            .identify(&parts.headers)
            .await
            .map(Self)
            .map_err(ApiError::Auth)
    }
}

type Body<T> = Result<Json<T>, JsonRejection>;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api", get(guide))
        .route("/api/health", get(health))
        .route("/api/ready", get(ready))
        .route("/api/login", post(login))
        .route("/api/logout", post(logout))
        .route("/api/whoami", get(whoami))
        .route("/api/machines", get(machines))
        .route("/api/machines/{name}", get(machine))
        .route("/api/machines/{name}/graph", get(graph))
        .route("/api/machines/{name}/guide", get(machine_guide))
        .route("/api/machines/{name}/instances/{key}", get(detail_by_key))
        .route(
            "/api/machines/{name}/instances/{key}/events/{event}",
            post(send_event_by_key),
        )
        .route("/api/summary", get(summary))
        .route("/metrics", get(metrics))
        .route("/api/outbox/dead", get(dead_letters))
        .route("/api/outbox/requeue", post(requeue))
        .route("/api/instances", get(list).post(create))
        .route("/api/instances/{id}", get(detail))
        .route("/api/instances/{id}/events", get(events))
        .route("/api/instances/{id}/children", post(add_child))
        .route("/api/instances/{id}/events/{event}", post(send_event))
}

const MARKDOWN: (header::HeaderName, &str) = (header::CONTENT_TYPE, "text/markdown; charset=utf-8");

/// How to use the API; public, because it also explains the login.
async fn guide() -> Response {
    ([MARKDOWN], crate::guide::GUIDE).into_response()
}

/// How to use one machine.
async fn machine_guide(
    _: Authorized,
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Response, ApiError> {
    let text = crate::guide::describe(&state.registry, &name)
        .ok_or_else(|| engine::Error::NotFound(format!("machine `{name}` not found")))?;
    Ok(([MARKDOWN], text).into_response())
}

/// Liveness: the process answers.
async fn health(State(state): State<AppState>) -> Response {
    Json(json!({ "status": "ok", "auth_mode": state.auth.mode_name() })).into_response()
}

/// Readiness: the database is reachable.
async fn ready(State(state): State<AppState>) -> Response {
    match state.store.ready().await {
        Ok(()) => Json(json!({ "status": "ready" })).into_response(),
        Err(error) => {
            tracing::warn!(%error, "not ready");
            error_body(StatusCode::SERVICE_UNAVAILABLE, "database unavailable")
        }
    }
}

async fn login(
    State(state): State<AppState>,
    body: Body<LoginRequest>,
) -> Result<Response, ApiError> {
    let Json(body) = body?;
    let (user, cookie) = state
        .login(body.username, body.password)
        .await
        .map_err(ApiError::Auth)?;
    Ok(([(header::SET_COOKIE, cookie)], Json(user)).into_response())
}

async fn logout(State(state): State<AppState>, headers: HeaderMap) -> Response {
    let cookie = state.sessions.remove(&headers, state.home());
    (
        [(header::SET_COOKIE, cookie)],
        Json(json!({ "status": "logged_out" })),
    )
        .into_response()
}

async fn whoami(Authorized(user): Authorized) -> Json<AuthenticatedUser> {
    Json(user)
}

async fn machines(_: Authorized, State(state): State<AppState>) -> Json<Vec<Machine>> {
    Json(state.registry.iter().cloned().collect())
}

async fn machine(
    _: Authorized,
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<Machine>, ApiError> {
    let machine = state
        .registry
        .get(&name)
        .ok_or_else(|| engine::Error::NotFound(format!("machine `{name}` not found")))?;
    Ok(Json(machine.clone()))
}

async fn graph(
    _: Authorized,
    State(state): State<AppState>,
    Path(name): Path<String>,
) -> Result<String, ApiError> {
    state
        .registry
        .mermaid(&name)
        .ok_or_else(|| engine::Error::NotFound(format!("machine `{name}` not found")).into())
}

/// Prometheus text format. Names are restricted, so no escaping is needed.
async fn metrics(_: Authorized, State(state): State<AppState>) -> Result<String, ApiError> {
    let mut out = String::from("# TYPE fsm_instances gauge\n");
    for c in state.store.counts().await? {
        out += &format!(
            "fsm_instances{{machine=\"{}\",state=\"{}\"}} {}\n",
            c.machine, c.state, c.count
        );
    }
    out += &format!(
        "# TYPE fsm_timers_overdue gauge\nfsm_timers_overdue {}\n",
        state.store.overdue_timers().await?
    );
    if let Some(outbox) = state.store.outbox_summary().await? {
        out += "# TYPE fsm_outbox_events gauge\n";
        for (status, count) in [
            ("pending", outbox.pending),
            ("published", outbox.published),
            ("dead", outbox.dead),
        ] {
            out += &format!("fsm_outbox_events{{status=\"{status}\"}} {count}\n");
        }
    }
    Ok(out)
}

async fn dead_letters(
    Authorized(user): Authorized,
    State(state): State<AppState>,
) -> Result<Response, ApiError> {
    require_admin(&user)?;
    Ok(Json(state.store.dead_letters().await?).into_response())
}

async fn requeue(
    Authorized(user): Authorized,
    State(state): State<AppState>,
) -> Result<Response, ApiError> {
    require_admin(&user)?;
    let requeued = state.store.requeue_dead_letters().await?;
    tracing::info!(user = %user.username, requeued, "dead letters requeued");
    Ok(Json(json!({ "requeued": requeued })).into_response())
}

fn require_admin(user: &AuthenticatedUser) -> Result<(), ApiError> {
    if actor(user).may(&[]) {
        Ok(())
    } else {
        Err(engine::Error::Forbidden("only admin".to_string()).into())
    }
}

async fn summary(_: Authorized, State(state): State<AppState>) -> Result<Response, ApiError> {
    Ok(Json(json!({
        "states": state.store.counts().await?,
        "outbox": state.store.outbox_summary().await?,
    }))
    .into_response())
}

async fn list(
    _: Authorized,
    State(state): State<AppState>,
    Query(filter): Query<Filter>,
) -> Result<Response, ApiError> {
    Ok(Json(state.store.list(&filter).await?).into_response())
}

async fn detail(
    _: Authorized,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Json<Detail>, ApiError> {
    Ok(Json(state.store.detail(id).await?))
}

async fn detail_by_key(
    _: Authorized,
    State(state): State<AppState>,
    Path((name, key)): Path<(String, String)>,
) -> Result<Json<Detail>, ApiError> {
    let id = state.store.find(&name, &key).await?;
    Ok(Json(state.store.detail(id).await?))
}

/// The events the caller may send right now.
async fn events(
    Authorized(user): Authorized,
    State(state): State<AppState>,
    Path(id): Path<Uuid>,
) -> Result<Response, ApiError> {
    let instance = state.store.detail(id).await?.instance;
    let offers = engine::available(&state.registry, &instance, &actor(&user));
    Ok(Json(offers).into_response())
}

async fn write(
    state: &AppState,
    user: &AuthenticatedUser,
    request_id: Uuid,
    command: Command,
) -> Result<Json<Detail>, ApiError> {
    let id = state
        .store
        .write(&state.registry, request_id, command, &actor(user))
        .await?;
    Ok(Json(state.store.detail(id).await?))
}

#[derive(Deserialize)]
struct CreateBody {
    request_id: Uuid,
    #[serde(flatten)]
    instance: NewInstanceBody,
}

/// `NewInstance` without `deny_unknown_fields`, which `flatten` cannot handle.
#[derive(Deserialize)]
struct NewInstanceBody {
    machine: String,
    #[serde(default)]
    context: Map<String, Value>,
    #[serde(default)]
    children: Vec<NewInstance>,
}

impl From<NewInstanceBody> for NewInstance {
    fn from(body: NewInstanceBody) -> Self {
        Self {
            machine: body.machine,
            context: body.context,
            children: body.children,
        }
    }
}

async fn create(
    Authorized(user): Authorized,
    State(state): State<AppState>,
    body: Body<CreateBody>,
) -> Result<Json<Detail>, ApiError> {
    let Json(body) = body?;
    let command = Command::Create {
        parent: None,
        instance: body.instance.into(),
    };
    write(&state, &user, body.request_id, command).await
}

async fn add_child(
    Authorized(user): Authorized,
    State(state): State<AppState>,
    Path(parent): Path<Uuid>,
    body: Body<CreateBody>,
) -> Result<Json<Detail>, ApiError> {
    let Json(body) = body?;
    let command = Command::Create {
        parent: Some(parent),
        instance: body.instance.into(),
    };
    write(&state, &user, body.request_id, command).await
}

#[derive(Deserialize)]
struct EventBody {
    request_id: Uuid,
    #[serde(default)]
    expected_version: Option<i64>,
    #[serde(default)]
    data: Map<String, Value>,
}

impl EventBody {
    fn command(self, id: Uuid, event: String) -> (Uuid, Command) {
        let command = Command::Fire {
            id,
            event,
            data: self.data,
            expected_version: self.expected_version,
        };
        (self.request_id, command)
    }
}

async fn send_event(
    Authorized(user): Authorized,
    State(state): State<AppState>,
    Path((id, event)): Path<(Uuid, String)>,
    body: Body<EventBody>,
) -> Result<Json<Detail>, ApiError> {
    let Json(body) = body?;
    let (request_id, command) = body.command(id, event);
    write(&state, &user, request_id, command).await
}

async fn send_event_by_key(
    Authorized(user): Authorized,
    State(state): State<AppState>,
    Path((name, key, event)): Path<(String, String, String)>,
    body: Body<EventBody>,
) -> Result<Json<Detail>, ApiError> {
    let Json(body) = body?;
    let id = state.store.find(&name, &key).await?;
    let (request_id, command) = body.command(id, event);
    write(&state, &user, request_id, command).await
}
