//! Functions registered by a project and effects run by other programs.
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderMap, StatusCode};
use finestatemachine::cache::EffectCache;
use finestatemachine::definition::Registry;
use finestatemachine::dispatch::sign;
use finestatemachine::effects::{execute, process_once, HttpEffect};
use finestatemachine::engine::{Actor, Error, Instance};
use finestatemachine::store::{Command, Store};
use finestatemachine::{EffectError, Extensions, Outcome};
use serde_json::{json, Map, Value};
use uuid::Uuid;

/// `work` starts the effect given by the test; the result decides.
const JOB: &str = "
machine: job
initial: idle
fields:
  n: { type: integer, check: even }
  double: { type: integer }
  result: { type: string }
states: { idle: {}, working: {}, done: {}, broken: {} }
transitions:
  - event: work
    from: [idle, broken]
    to: working
    when: [{ call: below, with: { max: 10 } }]
    inputs: [n]
    run: [double]
    effect: { call: remote, success: ok, failure: fail, attempts: 2 }
  - { event: ok, from: working, to: done, roles: [], set: { result: $data.text } }
  - { event: fail, from: working, to: broken, roles: [], set: { result: $data.reason } }
  - { event: abort, from: working, to: idle }
";

fn extensions() -> Extensions {
    let mut ext = Extensions::default();
    ext.add_guard("below", |call| {
        if call.context.get("n") == Some(&json!(4)) {
            panic!("bug in a guard");
        }
        Ok(call.context["n"].as_i64() < call.with["max"].as_i64())
    })
    .unwrap();
    ext.add_action("double", |call| {
        let n = call.context["n"].as_i64().ok_or("n is missing")?;
        Ok(Map::from_iter([("double".to_string(), json!(n * 2))]))
    })
    .unwrap();
    ext.add_field_check("even", |value| {
        let even = value.as_i64().is_some_and(|n| n % 2 == 0);
        even.then_some(()).ok_or("must be even".to_string())
    })
    .unwrap();
    ext
}

struct World {
    store: Arc<Store>,
    registry: Arc<Registry>,
}

impl World {
    fn new(extensions: Extensions) -> Self {
        let job = Registry::parse(JOB).unwrap();
        Self {
            store: Arc::new(Store::memory()),
            registry: Arc::new(Registry::with_extensions([job], extensions).unwrap()),
        }
    }

    async fn write(&self, command: Command) -> Result<Uuid, Error> {
        let actor = Actor {
            name: "tester".to_string(),
            roles: vec!["operator".to_string(), "integrator".to_string()],
        };
        self.store
            .write(&self.registry, Uuid::new_v4(), command, &actor)
            .await
    }

    async fn create(&self) -> Uuid {
        self.write(Command::Create {
            parent: None,
            instance: serde_json::from_value(json!({ "machine": "job", "context": { "n": 2 } }))
                .unwrap(),
        })
        .await
        .unwrap()
    }

    async fn send(&self, id: Uuid, event: &str, data: Value) -> Result<Uuid, Error> {
        self.write(Command::Fire {
            id,
            event: event.to_string(),
            data: data.as_object().cloned().unwrap(),
            expected_version: None,
        })
        .await
    }

    async fn get(&self, id: Uuid) -> Instance {
        self.store.detail(id).await.unwrap().instance
    }

    async fn effects(&self) -> usize {
        process_once(&self.store, &self.registry, None)
            .await
            .unwrap()
    }
}

#[tokio::test]
async fn guards_actions_and_checks_take_part_in_transitions() {
    let mut ext = extensions();
    ext.add_effect("remote", |_| async { Ok(Outcome::Later) })
        .unwrap();
    let w = World::new(ext);
    let id = w.create().await;

    for (n, message) in [(3, "must be even"), (4, "failed unexpectedly")] {
        let error = w.send(id, "work", json!({ "n": n })).await.unwrap_err();
        assert!(matches!(&error, Error::Invalid(text) if text.contains(message)));
    }
    let too_large = w.send(id, "work", json!({ "n": 20 })).await;
    assert!(matches!(too_large, Err(Error::Conflict(_))));

    w.send(id, "work", json!({ "n": 6 })).await.unwrap();
    assert_eq!(w.get(id).await.context["double"], 12);
    // `Later` leaves the instance waiting for the other system.
    assert_eq!(w.effects().await, 1);
    assert_eq!(w.effects().await, 0);
    assert_eq!(w.get(id).await.state, "working");
}

#[tokio::test]
async fn effects_report_retry_and_give_up() {
    let mut ext = extensions();
    let runs = Arc::new(AtomicI32::new(0));
    let counter = Arc::clone(&runs);
    ext.add_effect("remote", move |call| {
        let run = counter.fetch_add(1, Ordering::SeqCst);
        async move {
            match run {
                0 => Err(EffectError::Retry("busy".to_string())),
                1 => Ok(json!({ "text": format!("attempt {}", call.attempt) }).into()),
                2 => Err(EffectError::Fail("never".to_string())),
                _ => panic!("bug in an effect"),
            }
        }
    })
    .unwrap();
    let w = World::new(ext);

    let retried = w.create().await;
    w.send(retried, "work", json!({})).await.unwrap();
    assert_eq!(w.effects().await, 1);
    assert_eq!(w.get(retried).await.state, "working");
    assert_eq!(w.effects().await, 0, "waits before the next attempt");
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    assert_eq!(w.effects().await, 1);
    let done = w.get(retried).await;
    assert_eq!(
        (done.state.as_str(), &done.context["result"]),
        ("done", &json!("attempt 2"))
    );
    let history = w.store.detail(retried).await.unwrap().history;
    assert_eq!(history[0].actor, "effect:remote");

    let failed = w.create().await;
    w.send(failed, "work", json!({})).await.unwrap();
    w.effects().await;
    let failed = w.get(failed).await;
    assert_eq!(
        (failed.state.as_str(), &failed.context["result"]),
        ("broken", &json!("never"))
    );

    let panicking = w.create().await;
    w.send(panicking, "work", json!({})).await.unwrap();
    w.effects().await;
    tokio::time::sleep(Duration::from_millis(2_100)).await;
    w.effects().await;
    assert_eq!(
        w.get(panicking).await.state,
        "broken",
        "gives up after `attempts`"
    );
}

#[tokio::test]
async fn late_results_do_not_hit_a_new_visit_of_the_state() {
    let mut ext = extensions();
    ext.add_effect("remote", |call| async move {
        // The first call is overtaken by an abort and a second attempt.
        if call.context["n"] == json!(2) {
            tokio::time::sleep(Duration::from_millis(400)).await;
            return Ok(json!({ "text": "old" }).into());
        }
        Ok(Outcome::Later)
    })
    .unwrap();
    let w = World::new(ext);
    let id = w.create().await;
    w.send(id, "work", json!({})).await.unwrap();
    let (store, registry) = (Arc::clone(&w.store), Arc::clone(&w.registry));
    let slow = tokio::spawn(async move { process_once(&store, &registry, None).await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    w.send(id, "abort", json!({})).await.unwrap();
    w.send(id, "work", json!({ "n": 6 })).await.unwrap();
    slow.await.unwrap().unwrap();
    let instance = w.get(id).await;
    assert_eq!(instance.state, "working");
    assert!(!instance.context.contains_key("result"));
}

#[tokio::test]
async fn effects_can_be_other_programs() {
    const KEY: &[u8] = b"0123456789abcdef01234567";
    async fn answer(headers: HeaderMap, raw: axum::body::Bytes) -> (StatusCode, String) {
        let text = |name: &str| headers[name].to_str().unwrap().to_string();
        let timestamp = text("webhook-timestamp").parse().unwrap();
        let expected = sign(KEY, &text("webhook-id"), timestamp, &raw).unwrap();
        assert_eq!(text("webhook-signature"), expected);
        assert_eq!(text("authorization"), "Bearer secret-token");
        let call: Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(call["id"], text("idempotency-key"));
        match call["context"]["n"].as_i64() {
            Some(2) => (StatusCode::OK, json!({ "text": "hello" }).to_string()),
            Some(6) => (StatusCode::ACCEPTED, String::new()),
            Some(8) => (
                StatusCode::UNPROCESSABLE_ENTITY,
                json!({ "error": "no way" }).to_string(),
            ),
            _ => (StatusCode::BAD_GATEWAY, String::new()),
        }
    }
    let app = axum::Router::new().route("/run", axum::routing::post(answer));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/run", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, app).await });

    let effect = HttpEffect::new(
        &url,
        Duration::from_secs(5),
        Some("secret-token".to_string()),
        Some("whsec_MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3"),
    )
    .unwrap();
    let mut ext = extensions();
    ext.add_effect("remote", move |call| effect.clone().call(call))
        .unwrap();
    let w = World::new(ext);
    for (n, state, result) in [
        (2, "done", json!("hello")),
        (6, "working", Value::Null),
        (8, "broken", json!("no way")),
        (0, "working", Value::Null),
    ] {
        let id = w.create().await;
        w.send(id, "work", json!({ "n": n })).await.unwrap();
        w.effects().await;
        let instance = w.get(id).await;
        let actual = instance.context.get("result").cloned().unwrap_or_default();
        assert_eq!((instance.state.as_str(), actual), (state, result), "{n}");
    }
}

#[test]
fn missing_functions_and_impossible_results_are_reported_at_start() {
    let load = |yaml: &str, ext| {
        let machine = Registry::parse(yaml).unwrap();
        format!(
            "{:#}",
            Registry::with_extensions([machine], ext).unwrap_err()
        )
    };
    let error = load(JOB, extensions());
    assert!(
        error.contains("effect `remote` is not registered"),
        "{error}"
    );

    let mut ext = extensions();
    ext.add_effect("remote", |_| async { Ok(Outcome::done()) })
        .unwrap();
    let error = load(&JOB.replace("success: ok", "success: abandon"), ext.clone());
    assert!(error.contains("no transition for the result"), "{error}");
    let error = load(&JOB.replace("call: below", "call: bellow"), ext.clone());
    assert!(
        error.contains("`bellow`") && error.contains("below"),
        "{error}"
    );
    assert!(ext.add_guard("below", |_| Ok(true)).is_err(), "duplicate");
}

#[test]
fn the_published_schema_is_up_to_date() {
    let published = std::fs::read_to_string("schema/machine.schema.json").unwrap();
    assert!(
        published == Registry::json_schema(),
        "run: cargo run -- schema > schema/machine.schema.json"
    );
}

#[test]
fn the_schema_accepts_the_examples_and_finds_typos() {
    let schema: Value = serde_json::from_str(&Registry::json_schema()).unwrap();
    let schema = jsonschema::validator_for(&schema).unwrap();
    let mut count = 0;
    for dir in ["machines", "examples/shop/machines"] {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            let text = std::fs::read_to_string(&path).unwrap();
            let value: Value = serde_saphyr::from_str(&text).unwrap();
            let errors: Vec<String> = schema.iter_errors(&value).map(|e| e.to_string()).collect();
            assert!(errors.is_empty(), "{}: {errors:?}", path.display());
            count += 1;
        }
    }
    assert!(count >= 6);
    let typo: Value = serde_saphyr::from_str(&JOB.replace("inputs:", "input:")).unwrap();
    assert!(!schema.is_valid(&typo));
}

#[test]
fn definitions_can_also_be_json() {
    let dir = std::env::temp_dir().join(format!("fsm-{}", Uuid::new_v4()));
    std::fs::create_dir(&dir).unwrap();
    let json = "{\n\t\"machine\": \"m\",\n\t\"initial\": \"a\",\n\t\"states\": { \"a\": {} }\n}";
    std::fs::write(dir.join("m.json"), json).unwrap();
    let registry = Registry::load_dir(&dir);
    std::fs::remove_dir_all(&dir).unwrap();
    assert!(registry.unwrap().get("m").is_some());
}

/// `TEST_REDIS_URL` or a throwaway local `redis-server`.
struct TestRedis(Option<std::process::Child>, String);

impl TestRedis {
    async fn start() -> Self {
        let redis = match std::env::var("TEST_REDIS_URL") {
            Ok(url) => Self(None, url),
            Err(_) => {
                let free = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
                let port = free.local_addr().unwrap().port().to_string();
                drop(free);
                let server = std::process::Command::new("redis-server")
                    .args(["--port", &port, "--bind", "127.0.0.1"])
                    .args(["--save", "", "--appendonly", "no"])
                    .stdout(std::process::Stdio::null())
                    .spawn()
                    .expect("redis-server (or set TEST_REDIS_URL)");
                Self(Some(server), format!("redis://127.0.0.1:{port}"))
            }
        };
        for _ in 0..50 {
            if redis.cache(60).await.is_ok() {
                return redis;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("redis did not start");
    }

    async fn cache(&self, seconds: u64) -> anyhow::Result<EffectCache> {
        EffectCache::connect(&self.1, Duration::from_secs(seconds)).await
    }

    fn stop(&mut self) {
        if let Some(mut server) = self.0.take() {
            let _ = server.kill();
            let _ = server.wait();
        }
    }
}

impl Drop for TestRedis {
    fn drop(&mut self) {
        self.stop();
    }
}

#[tokio::test]
async fn the_cache_prevents_repeating_an_effect_that_worked() {
    let mut redis = TestRedis::start().await;
    let runs = Arc::new(AtomicI32::new(0));
    let counter = Arc::clone(&runs);
    let mut ext = extensions();
    ext.add_effect("remote", move |call| {
        let run = counter.fetch_add(1, Ordering::SeqCst) + 1;
        async move {
            match call.context["n"].as_i64() {
                Some(8) => Err(EffectError::Retry("busy".to_string())),
                _ => Ok(json!({ "text": format!("run {run}") }).into()),
            }
        }
    })
    .unwrap();
    let w = World::new(ext);
    let id = w.create().await;
    w.send(id, "work", json!({})).await.unwrap();
    let mut claimed = w.store.claim_effects().await.unwrap();
    let claim = claimed.pop().unwrap();
    let call = claim.job.call.clone();

    // The first server runs the effect and stops before it can store the
    // result; another one, with a connection of its own, takes over.
    let first = redis.cache(1).await.unwrap();
    execute(&w.registry, Some(&first), call.clone())
        .await
        .unwrap();
    let second = redis.cache(1).await.unwrap();
    let result = execute(&w.registry, Some(&second), call.clone()).await;
    assert_eq!(runs.load(Ordering::SeqCst), 1);
    w.store
        .finish_effect(&w.registry, claim, result)
        .await
        .unwrap();
    let done = w.get(id).await;
    assert_eq!(
        (done.state.as_str(), &done.context["result"]),
        ("done", &json!("run 1"))
    );

    // Results are forgotten after the time to live, failures are not kept.
    tokio::time::sleep(Duration::from_millis(1_300)).await;
    assert_eq!(second.get(call.id).await, None);
    let mut failing = call.clone();
    failing.id = Uuid::new_v4();
    failing.context["n"] = json!(8);
    for _ in 0..2 {
        assert!(execute(&w.registry, Some(&second), failing.clone())
            .await
            .is_err());
    }
    assert_eq!(runs.load(Ordering::SeqCst), 3);

    // Without Redis effects still run.
    if redis.0.is_some() {
        redis.stop();
        let mut other = call;
        other.id = Uuid::new_v4();
        let started = std::time::Instant::now();
        execute(&w.registry, Some(&second), other).await.unwrap();
        assert_eq!(runs.load(Ordering::SeqCst), 4);
        assert!(started.elapsed() < Duration::from_secs(15));
    }
}
