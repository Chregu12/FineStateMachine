//! HTTP behaviour of the router with the in-memory store.
use std::path::Path;
use std::sync::Arc;

use axum::body::{to_bytes, Body};
use axum::http::{header, HeaderMap, Method, Request, StatusCode};
use axum::Router;
use finestatemachine::auth::{hash_password, DematoAuth, LocalAccount};
use finestatemachine::definition::Registry;
use finestatemachine::store::Store;
use finestatemachine::web::{router, AppState};
use serde_json::{json, Value};
use tower::ServiceExt;
use uuid::Uuid;

const PASSWORD: &str = "correct horse battery";

fn app() -> Router {
    let account = |role: &str| LocalAccount {
        username: role.to_string(),
        password_hash: hash_password(PASSWORD).unwrap(),
        display_name: None,
        roles: vec![role.to_string()],
    };
    let auth = DematoAuth::Local {
        accounts: vec![account("viewer"), account("operator")],
    };
    let registry = Registry::load_dir(Path::new("machines")).unwrap();
    router(AppState::new(
        Arc::new(Store::memory()),
        Arc::new(registry),
        auth,
        60,
        false,
    ))
}

async fn send(app: &Router, request: Request<Body>) -> (StatusCode, HeaderMap, String) {
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let headers = response.headers().clone();
    let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
    (status, headers, String::from_utf8_lossy(&body).into_owned())
}

fn get(uri: &str, cookie: &str) -> Request<Body> {
    Request::builder()
        .uri(uri)
        .header(header::COOKIE, cookie)
        .body(Body::empty())
        .unwrap()
}

fn post_json(uri: &str, cookie: &str, body: Value) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::COOKIE, cookie)
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(body.to_string()))
        .unwrap()
}

fn post_form(uri: &str, cookie: &str, origin: &str, body: String) -> Request<Body> {
    Request::builder()
        .method(Method::POST)
        .uri(uri)
        .header(header::COOKIE, cookie)
        .header(header::HOST, "fsm.local")
        .header(header::ORIGIN, origin)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(body))
        .unwrap()
}

async fn session(app: &Router, username: &str) -> String {
    let body = json!({ "username": username, "password": PASSWORD });
    let (status, headers, _) = send(app, post_json("/api/login", "", body)).await;
    assert_eq!(status, StatusCode::OK);
    let cookie = headers[header::SET_COOKIE].to_str().unwrap();
    assert!(cookie.contains("HttpOnly") && cookie.contains("SameSite=Strict"));
    cookie.split(';').next().unwrap().to_string()
}

#[tokio::test]
async fn anonymous_requests_are_rejected_and_health_is_public() {
    let app = app();
    let (status, headers, _) = send(&app, get("/api/instances", "")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(headers.contains_key(header::WWW_AUTHENTICATE));
    assert!(headers.contains_key(header::CONTENT_SECURITY_POLICY));

    for uri in ["/api", "/api/health", "/api/ready"] {
        let (status, _, _) = send(&app, get(uri, "")).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
    }
    let (status, headers, _) = send(&app, get("/", "")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(headers[header::LOCATION], "/login");
}

#[tokio::test]
async fn json_api_creates_and_advances_instances_by_role() {
    let app = app();
    let operator = session(&app, "operator").await;
    let viewer = session(&app, "viewer").await;
    let create = || {
        json!({
            "request_id": Uuid::new_v4(),
            "machine": "ticket",
            "context": { "subject": "printer" }
        })
    };

    let (status, _, _) = send(&app, post_json("/api/instances", &viewer, create())).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, body) = send(&app, post_json("/api/instances", &operator, create())).await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let detail: Value = serde_json::from_str(&body).unwrap();
    let id = detail["instance"]["id"].as_str().unwrap();

    let event = |name: &str| format!("/api/instances/{id}/events/{name}");
    let body = || json!({ "request_id": Uuid::new_v4(), "data": {} });
    let (status, _, _) = send(&app, post_json(&event("close"), &operator, body())).await;
    assert_eq!(status, StatusCode::UNPROCESSABLE_ENTITY, "reason missing");
    let (status, _, _) = send(&app, post_json(&event("start"), &viewer, body())).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, reply) = send(&app, post_json(&event("start"), &operator, body())).await;
    assert_eq!(status, StatusCode::OK);
    assert!(reply.contains("in_progress"), "{reply}");
    let (status, _, _) = send(&app, post_json(&event("start"), &operator, body())).await;
    assert_eq!(status, StatusCode::CONFLICT);

    // Other systems address instances by their business key.
    let keyed = json!({
        "request_id": Uuid::new_v4(),
        "machine": "ticket",
        "context": { "subject": "scanner", "number": "T 1/a" }
    });
    let (status, _, _) = send(&app, post_json("/api/instances", &operator, keyed)).await;
    assert_eq!(status, StatusCode::OK);
    let by_key = "/api/machines/ticket/instances/T%201%2Fa";
    let (status, _, reply) = send(
        &app,
        post_json(&format!("{by_key}/events/start"), &operator, body()),
    )
    .await;
    assert_eq!(status, StatusCode::OK, "{reply}");
    let (_, _, reply) = send(&app, get(by_key, &viewer)).await;
    let keyed: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(keyed["instance"]["state"], "in_progress");
    let offers = format!(
        "/api/instances/{}/events",
        keyed["instance"]["id"].as_str().unwrap()
    );
    let (_, _, reply) = send(&app, get(&offers, &operator)).await;
    let offers: Value = serde_json::from_str(&reply).unwrap();
    assert_eq!(offers[0]["event"], "finish");
    assert_eq!(offers[0]["data"], json!(["estimate_hours"]));
    assert_eq!(offers[1]["require"], json!(["reason"]));

    let (_, _, list) = send(&app, get("/api/instances?machine=ticket", &viewer)).await;
    assert!(list.contains(id));
    let (status, _, metrics) = send(&app, get("/metrics", &viewer)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(metrics.contains("fsm_instances{machine=\"ticket\",state=\"in_progress\"} 2"));
    let (status, _, _) = send(&app, get("/metrics", "")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (status, _, _) = send(&app, post_json("/api/outbox/requeue", &operator, json!({}))).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _, guide) = send(&app, get("/api/machines/ticket/guide", &viewer)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(guide.contains("POST /api/instances"));
    let (status, _, _) = send(&app, get("/api/machines/ticket/guide", "")).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    let (_, _, hint) = send(&app, post_json(&event("start"), &operator, body())).await;
    assert!(hint.contains("possible events: close, finish"), "{hint}");
    let (status, _, graph) = send(&app, get("/api/machines/ticket/graph", &viewer)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(graph.starts_with("stateDiagram-v2") && graph.contains("expire (after 3d)"));

    let (status, _, machines) = send(&app, get("/api/machines", &viewer)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(machines.contains("order-composition"));
}

#[tokio::test]
async fn ui_offers_only_permitted_events_and_blocks_cross_site_posts() {
    let app = app();
    let operator = session(&app, "operator").await;
    let viewer = session(&app, "viewer").await;

    let form = format!(
        "request_id={}&machine=ticket&f.subject=%3Cb%3Eprinter&f.priority=&f.estimate_hours=",
        Uuid::new_v4()
    );
    let (status, headers, body) = send(
        &app,
        post_form("/ui/create", &operator, "http://fsm.local", form),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");
    let page = headers[header::LOCATION].to_str().unwrap().to_string();

    let (status, _, html) = send(&app, get(&page, &operator)).await;
    assert_eq!(status, StatusCode::OK);
    assert!(html.contains("/events/start") && !html.contains("/events/approve"));
    assert!(html.contains("&lt;b&gt;printer") && !html.contains("<script"));

    let (_, _, html) = send(&app, get(&page, &viewer)).await;
    assert!(!html.contains("/events/"));

    let action = format!("/ui{page}/events/start");
    let form = || {
        format!(
            "request_id={}&expected_version=1&f.estimate_hours=3",
            Uuid::new_v4()
        )
    };
    let (status, _, _) = send(
        &app,
        post_form(&action, &operator, "https://evil.example", form()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "cross-site post");
    let (status, _, _) = send(
        &app,
        post_form(&action, &viewer, "http://fsm.local", form()),
    )
    .await;
    assert_eq!(status, StatusCode::FORBIDDEN, "viewer post");
    let (status, _, body) = send(
        &app,
        post_form(&action, &operator, "http://fsm.local", form()),
    )
    .await;
    assert_eq!(status, StatusCode::SEE_OTHER, "{body}");

    for uri in ["/", "/machines/ticket", "/machines/order-composition"] {
        let (status, _, _) = send(&app, get(uri, &viewer)).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
    }
}

#[tokio::test]
async fn repeated_wrong_passwords_are_throttled() {
    let app = app();
    let attempt = |password: &str| {
        post_json(
            "/api/login",
            "",
            json!({ "username": "viewer", "password": password }),
        )
    };
    for _ in 0..5 {
        send(&app, attempt("wrong")).await;
    }
    let (status, _, body) = send(&app, attempt(PASSWORD)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
    assert!(body.contains("too many"), "{body}");
}
