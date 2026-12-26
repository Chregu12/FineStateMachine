//! Persistence, concurrency and outbox delivery against a real PostgreSQL.
use std::collections::BTreeMap;
use std::fs;
use std::net::TcpListener;
use std::path::{Path, PathBuf};
use std::process::Command as Process;
use std::sync::{Arc, Mutex};

use anyhow::{bail, Context, Result};
use finestatemachine::config::{OutboxTarget, Retention};
use finestatemachine::definition::Registry;
use finestatemachine::dispatch::{sign, Dispatcher};
use finestatemachine::effects::process_once;
use finestatemachine::engine::{Actor, Error, NewInstance};
use finestatemachine::store::{Command, Filter, Store};
use finestatemachine::{EffectCall, EffectError, Extensions};
use serde_json::json;
use uuid::Uuid;

/// Uses `TEST_DATABASE_URL` (a fresh database per run) or a throwaway local
/// cluster via `initdb`.
enum TestPostgres {
    External { url: String },
    Local { base_dir: PathBuf, port: u16 },
}

impl TestPostgres {
    async fn start() -> Result<Self> {
        if let Ok(admin_url) = std::env::var("TEST_DATABASE_URL") {
            let name = format!("fsm_test_{}", Uuid::new_v4().simple());
            let admin = sqlx::PgPool::connect(&admin_url).await?;
            sqlx::query(&format!("CREATE DATABASE {name}"))
                .execute(&admin)
                .await?;
            let base = admin_url
                .rsplit_once('/')
                .context("TEST_DATABASE_URL needs a database name")?
                .0;
            return Ok(Self::External {
                url: format!("{base}/{name}"),
            });
        }

        let base_dir = PathBuf::from("target/test-postgres").join(Uuid::new_v4().to_string());
        fs::create_dir_all(&base_dir)?;
        run_command(
            Process::new("initdb")
                .arg("-D")
                .arg(base_dir.join("data"))
                .args(["-U", "postgres", "-A", "trust", "--no-locale"]),
            "initdb (set TEST_DATABASE_URL to use a running server instead)",
        )?;
        let port = free_port()?;
        run_command(
            Process::new("pg_ctl")
                .arg("-D")
                .arg(base_dir.join("data"))
                .arg("-o")
                .arg(format!("-F -p {port} -c listen_addresses=127.0.0.1"))
                .args(["-w", "start"]),
            "pg_ctl start",
        )?;
        Ok(Self::Local { base_dir, port })
    }

    fn database_url(&self) -> String {
        match self {
            Self::External { url } => url.clone(),
            Self::Local { port, .. } => {
                format!("postgres://postgres@127.0.0.1:{port}/postgres")
            }
        }
    }
}

impl Drop for TestPostgres {
    fn drop(&mut self) {
        if let Self::Local { base_dir, .. } = self {
            let _ = Process::new("pg_ctl")
                .arg("-D")
                .arg(base_dir.join("data"))
                .args(["-m", "fast", "stop"])
                .output();
            let _ = fs::remove_dir_all(base_dir);
        }
    }
}

/// Webhook receiver that rejects the first delivery and accepts all others.
async fn start_webhook_sink() -> Result<(String, Arc<Mutex<Vec<serde_json::Value>>>)> {
    let received = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&received);
    let app = axum::Router::new().route(
        "/events",
        axum::routing::post(
            move |headers: axum::http::HeaderMap, raw: axum::body::Bytes| {
                let sink = Arc::clone(&sink);
                async move {
                    let text = |name: &str| headers[name].to_str().unwrap().to_string();
                    let expected = sign(
                        b"0123456789abcdef01234567",
                        &text("webhook-id"),
                        text("webhook-timestamp").parse().unwrap(),
                        &raw,
                    )
                    .unwrap();
                    assert_eq!(text("webhook-signature"), expected);
                    let mut sink = sink.lock().unwrap();
                    sink.push(serde_json::from_slice(&raw).unwrap());
                    if sink.len() == 1 {
                        axum::http::StatusCode::INTERNAL_SERVER_ERROR
                    } else {
                        axum::http::StatusCode::NO_CONTENT
                    }
                }
            },
        ),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let url = format!("http://{}/events", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await });
    Ok((url, received))
}

fn run_command(command: &mut Process, label: &str) -> Result<()> {
    let status = command
        .status()
        .with_context(|| format!("failed to execute {label}"))?;
    if !status.success() {
        bail!("{label} failed with status {status}");
    }
    Ok(())
}

fn free_port() -> Result<u16> {
    let listener = TcpListener::bind("127.0.0.1:0")?;
    let port = listener.local_addr()?.port();
    drop(listener);
    Ok(port)
}

/// Effects run after the commit and report in one transaction with their row.
async fn effects_are_durable(store: &Arc<Store>, pool: &sqlx::PgPool, actor: &Actor) -> Result<()> {
    let mut extensions = Extensions::default();
    extensions.add_effect("remote", |call: EffectCall| async move {
        match call.context["kind"].as_str() {
            Some("good") => Ok(json!({ "note": "fine" }).into()),
            Some("refused") => Ok(json!({}).into()),
            _ => Err(EffectError::Fail("broken".to_string())),
        }
    })?;
    let machine = Registry::parse(
        "machine: job\ninitial: idle\nfields: { kind: { type: string }, note: { type: string } }\n\
         states: { idle: {}, working: {}, done: {} }\nnotify: []\ntransitions:\n\
         - { event: work, from: idle, to: working, effect: { call: remote, success: ok } }\n\
         - { event: ok, from: working, to: done, require: [note], inputs: [note] }\n\
         - { event: abort, from: working, to: idle }",
    )?;
    let registry = Arc::new(Registry::with_extensions([machine], extensions)?);
    let start = |kind: &'static str| {
        let registry = Arc::clone(&registry);
        async move {
            let command = Command::Create {
                parent: None,
                instance: serde_json::from_value(
                    json!({ "machine": "job", "context": { "kind": kind } }),
                )?,
            };
            let id = store
                .write(&registry, Uuid::new_v4(), command, actor)
                .await?;
            let command = Command::Fire {
                id,
                event: "work".to_string(),
                data: Default::default(),
                expected_version: None,
            };
            store
                .write(&registry, Uuid::new_v4(), command, actor)
                .await?;
            anyhow::Ok(id)
        }
    };
    let state = |id| async move { anyhow::Ok(store.detail(id).await?.instance.state) };
    let row = |id: Uuid| async move {
        let row: (bool, bool, Option<String>) = sqlx::query_as(
            "SELECT published_at IS NOT NULL, failed_at IS NOT NULL, last_error
             FROM outbox WHERE aggregate_id = $1 AND target = 'effect:remote'",
        )
        .bind(id)
        .fetch_one(pool)
        .await?;
        anyhow::Ok(row)
    };

    let good = start("good").await?;
    let refused = start("refused").await?;
    let broken = start("broken").await?;
    // Two workers at once must not run an effect twice.
    let (a, b) = tokio::join!(
        process_once(store, &registry, None),
        process_once(store, &registry, None)
    );
    assert_eq!(a? + b?, 3);
    assert_eq!(state(good).await?, "done");
    assert_eq!(row(good).await?, (true, false, None));
    assert_eq!(state(refused).await?, "working");
    let (published, failed, note) = row(refused).await?;
    assert!(!published && failed, "the result lacks `note`");
    assert!(note.context("reason")?.contains("`note` is required"));
    assert_eq!(state(broken).await?, "working");
    assert!(row(broken).await?.1, "no failure event, so a dead letter");

    // The instance left the state while the effect was running.
    let stale = start("good").await?;
    let mut claimed = store.claim_effects().await?;
    let claim = claimed.pop().context("claimed")?;
    let command = Command::Fire {
        id: stale,
        event: "abort".to_string(),
        data: Default::default(),
        expected_version: None,
    };
    store
        .write(&registry, Uuid::new_v4(), command, actor)
        .await?;
    store
        .finish_effect(&registry, claim, Ok(json!({ "note": "late" }).into()))
        .await?;
    assert_eq!(state(stale).await?, "idle");
    let (published, _, note) = row(stale).await?;
    assert!(published && note.context("note")?.contains("ignored"));

    sqlx::query("DELETE FROM outbox WHERE target = 'effect:remote'")
        .execute(pool)
        .await?;
    sqlx::query("DELETE FROM instances WHERE machine = 'job'")
        .execute(pool)
        .await?;
    Ok(())
}

#[tokio::test]
async fn postgres_store_persists_serializes_and_publishes() -> Result<()> {
    let harness = TestPostgres::start().await?;
    let url = harness.database_url();
    let registry = Arc::new(Registry::load_dir(Path::new("machines"))?);
    let store = Arc::new(Store::postgres(&url).await?);
    let actor = Actor {
        name: "api".to_string(),
        roles: vec!["admin".to_string()],
    };

    let instance: NewInstance = serde_json::from_value(json!({
        "machine": "order",
        "context": { "name": "fibre" },
        "children": [
            { "machine": "task", "context": { "domain": "a" } },
            { "machine": "task", "context": { "domain": "b" } }
        ]
    }))?;
    let create = || Command::Create {
        parent: None,
        instance: instance.clone(),
    };
    let request = Uuid::new_v4();
    let id = store.write(&registry, request, create(), &actor).await?;
    assert_eq!(store.write(&registry, request, create(), &actor).await?, id);
    assert_eq!(store.list(&Filter::default()).await?.len(), 3);

    let fire = |target: Uuid, event: &str, expected_version| Command::Fire {
        id: target,
        event: event.to_string(),
        data: Default::default(),
        expected_version,
    };
    for event in ["submit", "start"] {
        let command = fire(id, event, None);
        store
            .write(&registry, Uuid::new_v4(), command, &actor)
            .await?;
    }
    let stale = store
        .write(&registry, Uuid::new_v4(), fire(id, "hold", Some(1)), &actor)
        .await;
    assert!(matches!(stale, Err(Error::Conflict(_))));

    // Both tasks finish at the same time: the root lock must serialize them,
    // otherwise neither would see the other and the order would never complete.
    let tasks: Vec<Uuid> = store
        .detail(id)
        .await?
        .tree
        .iter()
        .filter(|i| i.machine == "task")
        .map(|i| i.id)
        .collect();
    for &task in &tasks {
        let command = fire(task, "start", None);
        store
            .write(&registry, Uuid::new_v4(), command, &actor)
            .await?;
    }
    let mut running = tokio::task::JoinSet::new();
    for &task in &tasks {
        let (store, registry, actor) = (Arc::clone(&store), Arc::clone(&registry), actor.clone());
        let command = fire(task, "complete", None);
        running.spawn(async move {
            store
                .write(&registry, Uuid::new_v4(), command, &actor)
                .await
        });
    }
    while let Some(result) = running.join_next().await {
        result??;
    }

    // A second connection sees the same, durable result.
    let reopened = Store::postgres(&url).await?;
    let detail = reopened.detail(id).await?;
    assert_eq!(detail.instance.state, "completed");
    assert!(detail.history.iter().any(|h| h.event == "rollup"));

    // Timeouts survive in the database and fire through the normal engine.
    let timed = store
        .write(
            &registry,
            Uuid::new_v4(),
            Command::Create {
                parent: None,
                instance: serde_json::from_value(
                    json!({ "machine": "ticket", "context": { "subject": "timer" } }),
                )?,
            },
            &actor,
        )
        .await?;
    for (event, data) in [
        ("start", json!({ "estimate_hours": 20 })),
        ("finish", json!({})),
    ] {
        let command = Command::Fire {
            id: timed,
            event: event.to_string(),
            data: data.as_object().cloned().unwrap_or_default(),
            expected_version: None,
        };
        store
            .write(&registry, Uuid::new_v4(), command, &actor)
            .await?;
    }
    assert!(store.detail(timed).await?.instance.due_at.is_some());
    assert_eq!(store.process_timers_once(&registry).await?, 0);
    let pool = sqlx::PgPool::connect(&url).await?;
    sqlx::query("UPDATE instances SET due_at = NOW() - INTERVAL '1 second' WHERE id = $1")
        .bind(timed)
        .execute(&pool)
        .await?;
    assert_eq!(store.process_timers_once(&registry).await?, 1);
    assert_eq!(store.detail(timed).await?.instance.state, "in_progress");

    // Keys are unique also between concurrent writers.
    let keyed = |number: &str| -> Result<Command> {
        Ok(Command::Create {
            parent: None,
            instance: serde_json::from_value(json!({
                "machine": "ticket",
                "context": { "subject": "keyed", "number": number }
            }))?,
        })
    };
    let (first, second) = tokio::join!(
        store.write(&registry, Uuid::new_v4(), keyed("T-1")?, &actor),
        store.write(&registry, Uuid::new_v4(), keyed("T-1")?, &actor),
    );
    let (winner, loser) = match (first, second) {
        (Ok(id), Err(error)) | (Err(error), Ok(id)) => (id, error),
        other => bail!("exactly one must win: {other:?}"),
    };
    assert!(matches!(loser, Error::Conflict(_)), "{loser}");
    assert_eq!(store.find("ticket", "T-1").await?, winner);

    // A key that is added later is filled in from the stored context.
    sqlx::query("UPDATE instances SET key = NULL")
        .execute(&pool)
        .await?;
    store.reconcile(&registry).await?;
    assert_eq!(store.find("ticket", "T-1").await?, winner);

    // `notify` decides which targets get a change.
    let routed = Registry::new([Registry::parse(
        "machine: routed\ninitial: a\nstates: { a: {}, b: {} }\nnotify: []\n\
         transitions: [{ event: go, from: a, to: b, notify: [default, billing] }]",
    )?])?;
    let command = Command::Create {
        parent: None,
        instance: serde_json::from_value(json!({ "machine": "routed" }))?,
    };
    let routed_id = store
        .write(&routed, Uuid::new_v4(), command, &actor)
        .await?;
    store
        .write(&routed, Uuid::new_v4(), fire(routed_id, "go", None), &actor)
        .await?;
    let targets: Vec<String> =
        sqlx::query_scalar("SELECT target FROM outbox WHERE aggregate_id = $1 ORDER BY target")
            .bind(routed_id)
            .fetch_all(&pool)
            .await?;
    assert_eq!(targets, ["billing", "default"]);
    let (billing_url, billing) = start_webhook_sink().await?;
    sqlx::query("DELETE FROM instances WHERE id = $1")
        .bind(routed_id)
        .execute(&pool)
        .await?;

    effects_are_durable(&store, &pool, &actor).await?;

    // A renamed state is migrated; a removed one stops the start.
    let ticket = std::fs::read_to_string("machines/ticket.yaml")?;
    let renamed = ticket.replace("in_progress", "working").replace(
        "initial: open",
        "initial: open\nrenamed_states: { in_progress: working }",
    );
    let without = |yaml: &str| Registry::new([Registry::parse(yaml)?]);
    let error = store.reconcile(&without(&ticket)?).await.unwrap_err();
    assert!(error.to_string().contains("order.completed"), "{error}");
    let all_but_ticket = registry
        .iter()
        .filter(|m| m.machine != "ticket")
        .cloned()
        .chain([Registry::parse(&renamed)?]);
    store.reconcile(&Registry::new(all_but_ticket)?).await?;
    assert_eq!(store.detail(timed).await?.instance.state, "working");
    sqlx::query("UPDATE instances SET state = 'in_progress' WHERE id = $1")
        .bind(timed)
        .execute(&pool)
        .await?;

    // Dead letters can be listed and queued again.
    sqlx::query("UPDATE outbox SET failed_at = NOW(), last_error = 'boom'")
        .execute(&pool)
        .await?;
    assert!(!store.dead_letters().await?.is_empty());
    assert!(store.requeue_dead_letters().await? > 0);
    assert!(store.dead_letters().await?.is_empty());

    let secret = Some("whsec_MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3".to_string());
    let (webhook_url, delivered) = start_webhook_sink().await?;
    let target = |url| OutboxTarget::Webhook {
        url,
        token: Some("test-token".to_string()),
        secret: secret.clone(),
    };
    let dispatcher = Dispatcher::new(
        &BTreeMap::from([
            ("default".to_string(), target(webhook_url)),
            ("billing".to_string(), target(billing_url)),
        ]),
        &Default::default(),
    )?;
    let queued = store.outbox_summary().await?.context("outbox")?.pending;
    assert!(queued > 0);
    while store.process_outbox_once(&dispatcher).await? > 0 {}
    let summary = store.outbox_summary().await?.context("outbox")?;
    assert_eq!(summary.published, queued - 2, "each first delivery failed");
    assert_eq!(summary.pending, 2);
    assert_eq!(billing.lock().unwrap()[0]["event_type"], "routed.go");
    assert!(delivered
        .lock()
        .unwrap()
        .iter()
        .any(|event| event["event_type"] == "order.rollup"));

    // Cleanup removes only delivered events and old request ids.
    let retention = Retention {
        outbox: Some(chrono::Duration::days(30)),
        requests: None,
    };
    store.cleanup_once(&retention).await?;
    let kept = store.outbox_summary().await?.context("outbox")?;
    assert_eq!(kept.published, summary.published, "too young");
    sqlx::query("UPDATE outbox SET published_at = published_at - INTERVAL '31 days'")
        .execute(&pool)
        .await?;
    store.cleanup_once(&retention).await?;
    let kept = store.outbox_summary().await?.context("outbox")?;
    assert_eq!((kept.published, kept.pending), (0, 2));
    let requests = "SELECT COUNT(*) FROM requests";
    let before: i64 = sqlx::query_scalar(requests).fetch_one(&pool).await?;
    sqlx::query(
        "UPDATE requests SET received_at = NOW() - INTERVAL '2 days' WHERE request_id = $1",
    )
    .bind(request)
    .execute(&pool)
    .await?;
    let retention = Retention {
        outbox: None,
        requests: Some(chrono::Duration::days(1)),
    };
    store.cleanup_once(&retention).await?;
    let after: i64 = sqlx::query_scalar(requests).fetch_one(&pool).await?;
    assert_eq!(after, before - 1);
    Ok(())
}
