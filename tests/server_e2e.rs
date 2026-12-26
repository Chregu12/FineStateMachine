//! The real program: started as a process, used over HTTP, stopped and killed.
use std::sync::{Arc, Mutex};
use std::time::Duration;

use serde_json::{json, Value};

mod common;
use common::{run, Dir, Server, TestPostgres};

const DEMO: (&str, &str) = ("FSM_DEMO", "1");

const JOB: &str = "\
machine: job
initial: idle
create_roles: []
fields: { note: { type: string } }
states:
  idle: {}
  working: {}
  waiting: { timeout: { after: 1s, event: expire } }
  done: { terminal: true }
transitions:
  - { event: work, from: idle, to: working, effect: { call: remote, success: finished } }
  - { event: finished, from: working, to: done, roles: [], inputs: [note] }
  - { event: wait, from: idle, to: waiting }
  - { event: expire, from: waiting, to: done, roles: [] }
";

/// Another program that hangs on the first call and answers all later ones.
async fn remote_effect() -> (String, Arc<Mutex<Vec<Value>>>) {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let seen = Arc::clone(&calls);
    let answer = axum::routing::post(move |axum::Json(call): axum::Json<Value>| {
        let first = {
            let mut seen = seen.lock().unwrap();
            seen.push(call["id"].clone());
            seen.len() == 1
        };
        async move {
            if first {
                std::future::pending::<()>().await;
            }
            axum::Json(json!({ "note": "paid" }))
        }
    });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let app = axum::Router::new().route("/", answer);
    tokio::spawn(async move { axum::serve(listener, app).await });
    (url, calls)
}

#[tokio::test]
async fn a_crash_during_an_effect_loses_nothing() {
    let postgres = TestPostgres::start().await.unwrap();
    let url = postgres.database_url();
    let (remote, calls) = remote_effect().await;
    let dir = Dir::new();
    dir.write("machines/job.yaml", JOB);
    let settings = format!("effects: {{ remote: {{ type: http, url: \"{remote}\" }} }}");
    dir.write("fsm.yaml", &settings);
    let env = [
        ("DATABASE_URL", url.as_str()),
        ("FSM_OUTBOX_MODE", "log"),
        ("FSM_AUTO_MIGRATE", "0"),
    ];

    let refused = run(&dir.0, &[], &env);
    let error = String::from_utf8_lossy(&refused.stderr).into_owned();
    assert!(!refused.status.success() && error.contains("`migrate` first"));
    let status = run(&dir.0, &["migrate:status"], &env);
    assert!(String::from_utf8_lossy(&status.stdout).contains("pending"));
    assert!(run(&dir.0, &["migrate"], &env).status.success());

    let server = Server::start(&dir.0, &env);
    let id = server.create("job", json!({})).await;
    let request = json!({ "request_id": uuid::Uuid::new_v4() });
    let path = format!("/api/instances/{id}/events/work");
    let (status, _) = server.post(&path, request.clone()).await;
    assert_eq!(status, 200);
    for _ in 0..100 {
        if !calls.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(calls.lock().unwrap().len(), 1, "the effect is running");
    server.crash();

    // Instead of waiting five minutes until the lease of the dead server ends.
    let pool = sqlx::PgPool::connect(&url).await.unwrap();
    sqlx::query("UPDATE outbox SET locked_at = locked_at - INTERVAL '6 minutes'")
        .execute(&pool)
        .await
        .unwrap();

    let server = Server::start(&dir.0, &env);
    let (status, _) = server.post(&path, request).await;
    assert_eq!(status, 200, "the repeated request is recognized");
    let detail = server.wait_for(&id, "done").await;
    assert_eq!(detail["instance"]["context"]["note"], "paid");
    let events: Vec<&Value> = detail["history"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| &entry["event"])
        .collect();
    assert_eq!(events, ["finished", "work", "created"]);
    {
        let calls = calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0], calls[1], "the same idempotency key");
    }
    assert!(server.terminate(), "clean exit on SIGTERM");

    for (command, expected) in [("queue:failed", ""), ("queue:retry", "0")] {
        let output = run(&dir.0, &[command], &env);
        assert!(output.status.success(), "{command}");
        assert!(String::from_utf8_lossy(&output.stdout).contains(expected));
    }
}

#[tokio::test]
async fn the_demo_server_runs_timers_and_stops_cleanly() {
    let dir = Dir::new();
    dir.write("machines/job.yaml", JOB);
    dir.write(
        "fsm.yaml",
        "effects: { remote: { type: http, url: \"http://127.0.0.1:9/\" } }",
    );
    let server = Server::start(&dir.0, &[DEMO]);
    assert_eq!(server.get("/api/ready").await["status"], "ready");
    assert_eq!(server.get("/api/whoami").await["roles"], json!(["admin"]));
    let id = server.create("job", json!({})).await;
    let (status, _) = server.fire(&id, "wait", json!({})).await;
    assert_eq!(status, 200);
    let detail = server.wait_for(&id, "done").await;
    assert_eq!(detail["history"][0]["actor"], "timer");

    let address = server.url.strip_prefix("http://").unwrap().to_string();
    let healthy = |listen: &str| {
        let env = [("FSM_LISTEN", listen)];
        run(&dir.0, &["healthcheck"], &env).status.success()
    };
    assert!(healthy(&address));
    assert!(server.terminate());
    assert!(!healthy(&address));
}

#[test]
fn unsafe_or_wrong_settings_stop_the_start_with_an_explanation() {
    let dir = Dir::new();
    dir.write("machines/job.yaml", JOB);
    dir.write("auth.yaml", "local_accounts: []");
    dir.write(
        "plain.yaml",
        "local_accounts: [{ username: a, password_hash: secret, roles: [] }]",
    );
    dir.write(
        "ok.yaml",
        "effects: { remote: { type: http, url: \"http://127.0.0.1:9/\" } }",
    );
    dir.write("typo.yaml", "listne: 127.0.0.1:1");
    dir.write(
        "slow.yaml",
        "effects: { remote: { type: http, url: \"http://127.0.0.1:9/\", timeout: 5m } }",
    );
    dir.write(
        "forever.yaml",
        "effects: { remote: { type: http, url: \"http://127.0.0.1:9/\" } }\ncache: { ttl: soon }",
    );
    let database = ("DATABASE_URL", "postgres://nobody@127.0.0.1:1/x");
    type Env<'a> = &'a [(&'a str, &'a str)];
    let cases: &[(&str, Env, &str)] = &[
        ("ok.yaml", &[], "DATABASE_URL is not set"),
        (
            "ok.yaml",
            &[DEMO, ("FSM_LISTEN", "0.0.0.0:0")],
            "only allowed on loopback",
        ),
        ("ok.yaml", &[DEMO, ("FSM_LISTEN", "nonsense")], "ip:port"),
        ("ok.yaml", &[database], "outbox.webhook_url"),
        (
            "ok.yaml",
            &[database, ("FSM_OUTBOX_MODE", "log")],
            "failed to connect to postgres",
        ),
        (
            "ok.yaml",
            &[DEMO, ("DEMATO_AUTH_MODE", "local")],
            "needs an auth file",
        ),
        (
            "ok.yaml",
            &[
                DEMO,
                ("DEMATO_AUTH_MODE", "local"),
                ("DEMATO_AUTH_FILE", "auth.yaml"),
            ],
            "at least one local account",
        ),
        (
            "ok.yaml",
            &[
                DEMO,
                ("DEMATO_AUTH_MODE", "local"),
                ("DEMATO_AUTH_FILE", "plain.yaml"),
            ],
            "no valid password_hash",
        ),
        (
            "ok.yaml",
            &[
                DEMO,
                ("DEMATO_AUTH_MODE", "trusted_headers"),
                ("DEMATO_AUTH_FILE", "auth.yaml"),
            ],
            "DEMATO_TRUSTED_PROXY_SECRET",
        ),
        (
            "ok.yaml",
            &[DEMO, ("DEMATO_AUTH_MODE", "guess")],
            "registered with `Fsm::login`",
        ),
        (
            "ok.yaml",
            &[DEMO, ("DEMATO_SESSION_TTL_MINUTES", "0")],
            "session lifetime",
        ),
        ("typo.yaml", &[DEMO], "listne"),
        ("slow.yaml", &[DEMO], "at most 2m"),
        ("forever.yaml", &[DEMO], "cache.ttl"),
        ("missing.yaml", &[DEMO], "cannot read"),
    ];
    for (file, env, expected) in cases {
        let mut env = env.to_vec();
        env.push(("FSM_CONFIG", file));
        let output = run(&dir.0, &[], &env);
        let error = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{expected}");
        assert!(error.contains(expected), "`{expected}` not in: {error}");
    }

    // Without `effects` nobody provides `remote`.
    let output = run(&dir.0, &["validate"], &[]);
    assert!(!output.status.success());
    assert!(String::from_utf8_lossy(&output.stderr).contains("remote"));
}

#[test]
fn commands_answer_without_a_database() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    for (args, expected) in [
        (&["help"][..], "make:machine"),
        (&["guide"], "How to work with"),
        (&["guide", "ticket"], "### `waiting_approval`"),
        (&["schema"], "\"$defs\""),
        (&["machine:list"], "ticket"),
        (&["validate"], "ok  ticket"),
        (&["graph", "ticket"], "stateDiagram-v2"),
    ] {
        let output = run(root, args, &[]);
        assert!(output.status.success(), "{args:?}");
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains(expected), "{args:?}: {text}");
    }
    for (args, expected) in [
        (&["guide", "nothing"][..], "unknown machine"),
        (&["graph", "nothing"], "nothing"),
        (&["dance"], "unknown command"),
        (&["migrate"], "DATABASE_URL is not set"),
        (&["hash-password"], "at least 12 characters"),
    ] {
        let output = run(root, args, &[]);
        assert!(!output.status.success(), "{args:?}");
        let text = String::from_utf8_lossy(&output.stderr);
        assert!(text.contains(expected), "{args:?}: {text}");
    }

    let dir = Dir::new();
    for args in [
        &["make:machine", "invoice"][..],
        &["copy", "invoice", "receipt"],
    ] {
        assert!(run(&dir.0, args, &[]).status.success(), "{args:?}");
    }
    assert!(!run(&dir.0, &["make:machine", "invoice"], &[])
        .status
        .success());
    let list = run(&dir.0, &["machine:list"], &[]);
    let list = String::from_utf8_lossy(&list.stdout).into_owned();
    assert!(list.contains("invoice") && list.contains("receipt"));
}
