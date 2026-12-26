//! The state machines as part of another application.
use std::collections::BTreeMap;
use std::time::Duration;

use axum::body::{to_bytes, Body};
use axum::http::{header, Request, StatusCode};
use axum::routing::get;
use axum::Router;
use finestatemachine::auth::{hash_password, DematoAuth, LocalAccount};
use finestatemachine::config::{Config, OutboxTarget, Retention};
use finestatemachine::definition::Registry;
use finestatemachine::engine::{Actor, Error};
use finestatemachine::store::Filter;
use finestatemachine::{AuthenticatedUser, Extensions, LoginRequest, Service};
use serde_json::json;
use tower::ServiceExt;

mod common;
use common::TestPostgres;

const PASSWORD: &str = "correct horse battery";

fn local() -> DematoAuth {
    DematoAuth::Local {
        accounts: vec![LocalAccount {
            username: "operator".to_string(),
            password_hash: hash_password(PASSWORD).unwrap(),
            display_name: None,
            roles: vec!["operator".to_string()],
        }],
    }
}

fn config(auth: DematoAuth, database_url: Option<String>) -> Config {
    Config {
        addr: "127.0.0.1:0".parse().unwrap(),
        outbox: database_url
            .is_some()
            .then(|| BTreeMap::from([("default".to_string(), OutboxTarget::Log)])),
        database_url,
        auto_migrate: true,
        redis_url: None,
        cache_ttl: Duration::from_secs(60),
        retention: Retention {
            outbox: None,
            requests: None,
        },
        auth,
        allow_open: false,
        session_ttl_minutes: 60,
        secure_cookie: false,
    }
}

fn registry() -> Registry {
    let ticket = std::fs::read_to_string("machines/ticket.yaml").unwrap();
    let alarm = "machine: alarm\ninitial: armed\ncreate_roles: [operator]\n\
        states: { armed: { timeout: { after: 1s, event: ring } }, ringing: {} }\n\
        transitions: [{ event: ring, from: armed, to: ringing, roles: [] }]";
    Registry::new([ticket.as_str(), alarm].map(|text| Registry::parse(text).unwrap())).unwrap()
}

fn actor(role: &str) -> Actor {
    Actor {
        name: "host".to_string(),
        roles: vec![role.to_string()],
    }
}

async fn fetch(app: &Router, request: Request<Body>) -> (StatusCode, header::HeaderMap, String) {
    let response = app.clone().oneshot(request).await.unwrap();
    let (parts, body) = response.into_parts();
    let body = to_bytes(body, usize::MAX).await.unwrap();
    let text = String::from_utf8_lossy(&body).into_owned();
    (parts.status, parts.headers, text)
}

fn page(uri: &str, cookie: &str) -> Request<Body> {
    let request = Request::builder().uri(uri).header(header::COOKIE, cookie);
    request.body(Body::empty()).unwrap()
}

/// Addresses in `href` and `action` attributes.
fn links(html: &str) -> Vec<String> {
    ["href=\"", "action=\""]
        .iter()
        .flat_map(|attribute| html.split(attribute).skip(1))
        .map(|rest| rest.split('"').next().unwrap().replace("&amp;", "&"))
        .collect()
}

#[tokio::test]
async fn api_and_ui_work_below_a_prefix_next_to_other_routes() {
    let service = Service::start(registry(), config(local(), None))
        .await
        .unwrap();
    let app = Router::new()
        .route("/", get(|| async { "the shop" }))
        .merge(service.router("/fsm").unwrap());
    assert_eq!(fetch(&app, page("/", "")).await.2, "the shop");
    let (status, headers, _) = fetch(&app, page("/fsm", "")).await;
    assert_eq!(status, StatusCode::SEE_OTHER);
    assert_eq!(headers[header::LOCATION], "/fsm/login");

    let login = Request::post("/fsm/login")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!(
            "username=operator&password={}",
            PASSWORD.replace(' ', "+")
        )))
        .unwrap();
    let (_, headers, _) = fetch(&app, login).await;
    assert_eq!(headers[header::LOCATION], "/fsm");
    let cookie = headers[header::SET_COOKIE].to_str().unwrap();
    assert!(cookie.contains("Path=/fsm;"), "not sent to the application");
    let cookie = cookie.split(';').next().unwrap();

    let client = service.client(actor("operator"));
    let ticket = client
        .create("ticket", json!({ "subject": "printer", "number": "T-1" }))
        .await
        .unwrap();
    let instance = format!("/fsm/instances/{}", ticket.instance.id);
    for uri in ["/fsm", "/fsm/machines/ticket", &instance] {
        let (status, _, html) = fetch(&app, page(uri, cookie)).await;
        assert_eq!(status, StatusCode::OK, "{uri}");
        let links = links(&html);
        assert!(links.len() > 3);
        for link in links {
            assert!(link.starts_with("/fsm"), "`{link}` in {uri} leaves /fsm");
            let form = link.contains("/ui/") || link.ends_with("/logout");
            if !form {
                let (status, _, _) = fetch(&app, page(&link, cookie)).await;
                assert_eq!(status, StatusCode::OK, "{link}");
            }
        }
    }
    let (_, _, json) = fetch(&app, page("/fsm/api/machines/ticket/instances/T-1", cookie)).await;
    assert!(json.contains(&ticket.instance.id.to_string()));
}

#[tokio::test]
async fn a_client_follows_the_same_rules_as_the_api() {
    let service = Service::start(registry(), config(local(), None))
        .await
        .unwrap();
    let client = service.client(actor("operator"));
    let ticket = client
        .create("ticket", json!({ "subject": "printer", "number": "T-1" }))
        .await
        .unwrap()
        .instance;
    let offers = client.available(&ticket);
    let events: Vec<&str> = offers.iter().map(|offer| offer.event).collect();
    assert_eq!(events, ["start", "close"]);
    let started = client
        .fire_by_key("ticket", "T-1", "start", json!({ "estimate_hours": 9 }))
        .await
        .unwrap();
    assert_eq!(started.instance.state, "in_progress");
    client.fire(ticket.id, "finish", json!({})).await.unwrap();

    let refused = client.fire(ticket.id, "approve", json!({})).await;
    assert!(matches!(refused, Err(Error::Forbidden(_))));
    let refused = client.fire(ticket.id, "close", json!("reason")).await;
    assert!(matches!(refused, Err(Error::Invalid(_))));
    let approver = service.client(actor("approver"));
    let refused = approver.create("ticket", json!({ "subject": "x" })).await;
    assert!(matches!(refused, Err(Error::Forbidden(_))));
    approver
        .fire(ticket.id, "approve", json!({}))
        .await
        .unwrap();
    let detail = client.get_by_key("ticket", "T-1").await.unwrap();
    assert_eq!(detail.instance.state, "closed");
    assert_eq!(detail.history[0].actor, "host");
    assert_eq!(client.list(&Filter::default()).await.unwrap().len(), 1);
}

#[tokio::test]
async fn open_access_and_bad_prefixes_are_refused() {
    let open = Service::start(registry(), config(DematoAuth::Open, None))
        .await
        .unwrap();
    let error = open.router("/fsm").unwrap_err().to_string();
    assert!(error.contains("DEMATO_ALLOW_INSECURE_OPEN"), "{error}");
    let permitted = Config {
        allow_open: true,
        ..config(DematoAuth::Open, None)
    };
    let service = Service::start(registry(), permitted).await.unwrap();
    for prefix in ["fsm", "/", "/fsm/", "//fsm", "/{id}", "/a b"] {
        assert!(service.router(prefix).is_err(), "{prefix}");
    }
    for prefix in ["", "/fsm", "/admin/fsm"] {
        assert!(service.router(prefix).is_ok(), "{prefix}");
    }
}

#[tokio::test]
async fn background_work_runs_until_shutdown() {
    let service = Service::start(registry(), config(local(), None))
        .await
        .unwrap();
    let client = service.client(actor("operator"));
    let ring = async |client: &finestatemachine::Client| {
        let id = client.create("alarm", json!({})).await.unwrap().instance.id;
        tokio::time::sleep(Duration::from_millis(2_500)).await;
        client.get(id).await.unwrap().instance.state
    };
    assert_eq!(ring(&client).await, "ringing");
    service.shutdown().await.unwrap();
    assert_eq!(ring(&client).await, "armed", "nobody works any more");

    // A forgotten service must not stop the timers of a router still in use.
    let service = Service::start(registry(), config(local(), None))
        .await
        .unwrap();
    let client = service.client(actor("operator"));
    let router = service.router("/fsm").unwrap();
    drop(service);
    assert_eq!(ring(&client).await, "ringing");
    drop(router);
}

#[tokio::test]
async fn the_database_can_be_shared_by_using_a_schema() {
    let postgres = TestPostgres::start().await.unwrap();
    let url = postgres.database_url();
    let host = sqlx::PgPool::connect(&url).await.unwrap();
    // The application has a table with the same name.
    for sql in ["CREATE TABLE instances (name TEXT)", "CREATE SCHEMA fsm"] {
        sqlx::query(sql).execute(&host).await.unwrap();
    }
    let url = format!("{url}?options=-csearch_path%3Dfsm");
    for expected in 1..=2 {
        let service = Service::start(registry(), config(local(), Some(url.clone())))
            .await
            .unwrap();
        let client = service.client(actor("operator"));
        client
            .create("ticket", json!({ "subject": "printer" }))
            .await
            .unwrap();
        let count = client.list(&Filter::default()).await.unwrap().len();
        assert_eq!(count, expected, "kept over a restart");
        service.shutdown().await.unwrap();
    }
    let own: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM public.instances")
        .fetch_one(&host)
        .await
        .unwrap();
    assert_eq!(own, 0);
}

#[tokio::test]
async fn a_registered_login_decides_who_may_do_what() {
    async fn company(login: LoginRequest) -> anyhow::Result<Option<AuthenticatedUser>> {
        match (login.username.as_str(), login.password.as_str()) {
            ("ALICE", PASSWORD) => Ok(Some(AuthenticatedUser::new("alice", ["operator"]))),
            ("bob", PASSWORD) => Ok(Some(AuthenticatedUser::new("bob", ["guest"]))),
            ("broken", _) => anyhow::bail!("directory at 10.0.0.1 is down"),
            ("panic", _) => panic!("bug in the login"),
            // An empty password must never get here.
            (_, "") => Ok(Some(AuthenticatedUser::new("nobody", ["admin"]))),
            _ => Ok(None),
        }
    }
    let mut extensions = Extensions::default();
    extensions.add_login("company", company).unwrap();
    assert!(extensions.add_login("company", company).is_err());
    assert!(extensions.add_login("Local", company).is_err());

    assert!(DematoAuth::from_settings("ldap_bind", None, &extensions).is_err());
    let auth = DematoAuth::from_settings("company", None, &extensions).unwrap();
    let service = Service::start(registry(), config(auth, None))
        .await
        .unwrap();
    let app = service.router("/fsm").unwrap();
    let login = |name: &str, password: &str| {
        let body = json!({ "username": name, "password": password }).to_string();
        Request::post("/fsm/api/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(body))
            .unwrap()
    };
    let create = |cookie: &str| {
        Request::post("/fsm/api/instances")
            .header(header::CONTENT_TYPE, "application/json")
            .header(header::COOKIE, cookie)
            .body(Body::from(
                json!({ "request_id": uuid::Uuid::new_v4(), "machine": "ticket", "context": { "subject": "Printer", "number": "T-9" } }).to_string(),
            ))
            .unwrap()
    };

    let mut statuses = Vec::new();
    for name in ["ALICE", "bob"] {
        let (status, headers, _) = fetch(&app, login(name, PASSWORD)).await;
        assert!(status.is_success(), "{name}");
        let cookie = headers[header::SET_COOKIE].to_str().unwrap();
        let cookie = cookie.split(';').next().unwrap();
        let (_, _, me) = fetch(&app, page("/fsm/api/whoami", cookie)).await;
        let me: serde_json::Value = serde_json::from_str(&me).unwrap();
        assert_eq!(me["username"], name.to_lowercase());
        assert_eq!(me["provider"], "company");
        statuses.push(fetch(&app, create(cookie)).await.0);
    }
    assert!(statuses[0].is_success());
    assert_eq!(statuses[1], StatusCode::FORBIDDEN);

    for (name, password) in [
        ("ALICE", "wrong"),
        ("broken", "x"),
        ("panic", "x"),
        ("x", ""),
    ] {
        let (status, _, body) = fetch(&app, login(name, password)).await;
        assert_eq!(status, StatusCode::UNAUTHORIZED, "{name}");
        assert!(!body.contains("10.0.0.1"), "{body}");
    }
}
