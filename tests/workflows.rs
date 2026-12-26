//! The engine, exercised through the example machines in `machines/`.
use std::path::Path;

use finestatemachine::definition::{Condition, Registry};
use finestatemachine::engine::{Actor, Error, NewInstance};
use finestatemachine::scenario;
use finestatemachine::store::{Command, Detail, Store};
use serde_json::{json, Value};
use uuid::Uuid;

struct World {
    registry: Registry,
    store: Store,
}

fn world() -> World {
    World {
        registry: Registry::load_dir(Path::new("machines")).unwrap(),
        store: Store::memory(),
    }
}

fn actor(role: &str) -> Actor {
    Actor {
        name: role.to_string(),
        roles: vec![role.to_string()],
    }
}

fn new(value: Value) -> NewInstance {
    serde_json::from_value(value).unwrap()
}

fn order(name: &str) -> Value {
    json!({
        "machine": "order",
        "context": { "name": name },
        "children": [
            { "machine": "task", "context": { "domain": "network" } },
            { "machine": "task", "context": { "domain": "billing" } }
        ]
    })
}

impl World {
    async fn create(&self, instance: Value) -> Detail {
        let command = Command::Create {
            parent: None,
            instance: new(instance),
        };
        let id = self
            .store
            .write(
                &self.registry,
                Uuid::new_v4(),
                command,
                &actor("integrator"),
            )
            .await
            .unwrap();
        self.store.detail(id).await.unwrap()
    }

    async fn send(&self, id: Uuid, event: &str, role: &str, data: Value) -> Result<(), Error> {
        let command = Command::Fire {
            id,
            event: event.to_string(),
            data: data.as_object().cloned().unwrap_or_default(),
            expected_version: None,
        };
        self.store
            .write(&self.registry, Uuid::new_v4(), command, &actor(role))
            .await
            .map(|_| ())
    }

    async fn state(&self, id: Uuid) -> String {
        self.store.detail(id).await.unwrap().instance.state
    }
}

fn ids(detail: &Detail, machine: &str) -> Vec<Uuid> {
    detail
        .tree
        .iter()
        .filter(|i| i.machine == machine)
        .map(|i| i.id)
        .collect()
}

#[tokio::test]
async fn composition_follows_its_orders_and_creates_a_service() {
    let w = world();
    let created = w
        .create(json!({
            "machine": "order-composition",
            "context": { "customer": "ACME" },
            "children": [order("fibre"), order("phone")]
        }))
        .await;
    let root = created.instance.id;
    let orders = ids(&created, "order");
    // Orders and tasks may share a timestamp, so sort the tasks by order.
    let tasks: Vec<Uuid> = orders
        .iter()
        .flat_map(|order| created.tree.iter().filter(|i| i.parent_id == Some(*order)))
        .map(|i| i.id)
        .collect();
    assert_eq!(w.state(root).await, "entered");

    for &id in &orders {
        for event in ["submit", "start"] {
            w.send(id, event, "integrator", json!({})).await.unwrap();
        }
    }
    assert_eq!(w.state(root).await, "in_progress");

    w.send(
        tasks[0],
        "fail",
        "integrator",
        json!({ "reason": "no port" }),
    )
    .await
    .unwrap();
    assert_eq!(w.state(orders[0]).await, "failed");
    assert_eq!(w.state(root).await, "failed");

    // Retry re-plans the failed task only and waits for southbound again.
    w.send(orders[0], "retry", "operator", json!({}))
        .await
        .unwrap();
    assert_eq!(w.state(orders[0]).await, "in_progress");
    assert_eq!(w.state(tasks[0]).await, "planned");
    assert_eq!(w.state(root).await, "in_progress");

    for &task in &tasks {
        for event in ["start", "complete"] {
            w.send(task, event, "integrator", json!({})).await.unwrap();
        }
    }
    assert_eq!(w.state(root).await, "completed");

    let done = w.store.detail(root).await.unwrap();
    let services = ids(&done, "service");
    assert_eq!(services.len(), 1);
    let service = done.tree.iter().find(|i| i.id == services[0]).unwrap();
    assert_eq!(service.context["customer"], "ACME");
    assert!(done.history.iter().any(|h| h.event == "rollup"));
}

#[tokio::test]
async fn cancellation_needs_southbound_confirmation() {
    let w = world();
    let created = w.create(order("fibre")).await;
    let id = created.instance.id;
    for event in ["submit", "start"] {
        w.send(id, event, "operator", json!({})).await.unwrap();
    }

    let missing = w.send(id, "request_cancel", "operator", json!({})).await;
    assert!(matches!(missing, Err(Error::Invalid(_))), "{missing:?}");
    w.send(
        id,
        "request_cancel",
        "operator",
        json!({ "reason": "moved" }),
    )
    .await
    .unwrap();
    let denied = w.send(id, "cancel_accepted", "operator", json!({})).await;
    assert!(matches!(denied, Err(Error::Forbidden(_))), "{denied:?}");

    w.send(id, "cancel_accepted", "integrator", json!({}))
        .await
        .unwrap();
    assert_eq!(w.state(id).await, "cancelled");
    for task in ids(&created, "task") {
        assert_eq!(w.state(task).await, "cancelled");
    }
    let late = w.send(id, "resume", "admin", json!({})).await;
    assert!(matches!(late, Err(Error::Conflict(_))), "{late:?}");
}

#[tokio::test]
async fn guards_pick_the_transition_and_custom_roles_work() {
    let w = world();
    for (hours, expected) in [(2, "closed"), (20, "waiting_approval")] {
        let id = w
            .create(json!({ "machine": "ticket", "context": { "subject": "printer" } }))
            .await
            .instance
            .id;
        w.send(id, "start", "operator", json!({ "estimate_hours": hours }))
            .await
            .unwrap();
        w.send(id, "finish", "operator", json!({})).await.unwrap();
        assert_eq!(w.state(id).await, expected);

        if expected == "waiting_approval" {
            let denied = w.send(id, "approve", "operator", json!({})).await;
            assert!(matches!(denied, Err(Error::Forbidden(_))));
            w.send(id, "approve", "approver", json!({})).await.unwrap();
            assert_eq!(w.state(id).await, "closed");
        }
    }
}

#[tokio::test]
async fn writes_are_validated_idempotent_and_version_checked() {
    let w = world();
    let integrator = actor("integrator");
    let command = |context: Value| Command::Create {
        parent: None,
        instance: new(json!({ "machine": "ticket", "context": context })),
    };

    for context in [
        json!({}),
        json!({ "subject": "x" }),
        json!({ "subject": "fine", "priority": "urgent" }),
        json!({ "subject": "fine", "unknown": 1 }),
        json!({ "subject": "fine", "closed_by": "me" }),
    ] {
        let result = w
            .store
            .write(&w.registry, Uuid::new_v4(), command(context), &integrator)
            .await;
        assert!(matches!(result, Err(Error::Invalid(_))), "{result:?}");
    }

    let request = Uuid::new_v4();
    let good = || command(json!({ "subject": "printer" }));
    let first = w
        .store
        .write(&w.registry, request, good(), &integrator)
        .await;
    let again = w
        .store
        .write(&w.registry, request, good(), &integrator)
        .await;
    assert_eq!(first.unwrap(), again.unwrap());
    let other = command(json!({ "subject": "something else" }));
    let reused = w
        .store
        .write(&w.registry, request, other, &integrator)
        .await;
    assert!(matches!(reused, Err(Error::Conflict(_))));

    let id = w.create(order("fibre")).await.instance.id;
    let stale = Command::Fire {
        id,
        event: "submit".to_string(),
        data: Default::default(),
        expected_version: Some(99),
    };
    let result = w
        .store
        .write(&w.registry, Uuid::new_v4(), stale, &actor("operator"))
        .await;
    assert!(matches!(result, Err(Error::Conflict(_))));
    assert_eq!(w.state(id).await, "entered");
}

#[test]
fn broken_definitions_are_rejected_with_a_reason() {
    let base = "machine: m\ninitial: a\nstates: { a: {}, b: {} }\n";
    for (extra, expected) in [
        (
            "transitions: [{ event: go, from: a, to: nowhere }]",
            "unknown state",
        ),
        ("", "never be reached"),
        (
            "transitions: [{ event: go, from: a, to: b, typo: 1 }]",
            "typo",
        ),
        (
            "transitions: [{ event: go, from: a, to: b, inputs: [x] }]",
            "unknown field",
        ),
    ] {
        let error = Registry::parse(&format!("{base}{extra}"))
            .and_then(|machine| Registry::new([machine]))
            .unwrap_err();
        assert!(format!("{error:#}").contains(expected), "{error:#}");
    }

    let looping =
        Registry::parse("machine: m\ninitial: a\nstates: { a: { spawn: [{ machine: m }] } }")
            .unwrap();
    assert!(Registry::new([looping]).is_err());
}

#[tokio::test]
async fn timeouts_fire_the_configured_event_once() {
    let registry = |after: &str| {
        let yaml = format!(
            "machine: m\ninitial: waiting\ncreate_roles: [integrator]\n\
             states: {{ waiting: {{ timeout: {{ after: {after}, event: expire }} }}, expired: {{}} }}\n\
             transitions: [{{ event: expire, from: waiting, to: expired, roles: [] }}]"
        );
        Registry::new([Registry::parse(&yaml).unwrap()]).unwrap()
    };
    let w = World {
        registry: registry("1s"),
        store: Store::memory(),
    };
    let id = w.create(json!({ "machine": "m" })).await.instance.id;
    assert_eq!(w.store.process_timers_once(&w.registry).await.unwrap(), 0);
    let early = w.send(id, "expire", "operator", json!({})).await;
    assert!(matches!(early, Err(Error::Forbidden(_))));

    tokio::time::sleep(std::time::Duration::from_millis(1_100)).await;
    assert_eq!(w.store.process_timers_once(&w.registry).await.unwrap(), 1);
    assert_eq!(w.store.process_timers_once(&w.registry).await.unwrap(), 0);
    let detail = w.store.detail(id).await.unwrap();
    assert_eq!(detail.instance.state, "expired");
    assert_eq!(detail.history[0].actor, "timer");

    for bad in ["0s", "5", "3w", "-1m", "99999999999d"] {
        let yaml = format!(
            "machine: m\ninitial: a\nstates: {{ a: {{ timeout: {{ after: \"{bad}\", event: go }} }} }}\n\
             transitions: [{{ event: go, from: a, to: a }}]"
        );
        let result = Registry::parse(&yaml).and_then(|m| Registry::new([m]));
        assert!(result.is_err(), "{bad}");
    }
}

fn single(yaml: &str) -> anyhow::Result<Registry> {
    Registry::new([Registry::parse(yaml)?])
}

#[test]
fn example_scenarios_pass_and_wrong_ones_name_the_step() {
    let registry = world().registry;
    for machine in registry.iter() {
        scenario::run(&registry, machine).unwrap();
    }

    let yaml = std::fs::read_to_string("machines/ticket.yaml").unwrap();
    let wrong = yaml.replace("expect: escalated", "expect: open");
    let registry = single(&wrong).unwrap();
    let error = scenario::run(&registry, registry.get("ticket").unwrap()).unwrap_err();
    let text = format!("{error:#}");
    assert!(
        text.contains("third rejection") && text.contains("step 8") && text.contains("escalated"),
        "{text}"
    );
}

#[tokio::test]
async fn keys_are_unique_and_findable() {
    let w = world();
    let ticket = |number: &str| json!({ "machine": "ticket", "context": { "subject": "printer", "number": number } });
    let id = w.create(ticket("T-1")).await.instance.id;
    w.create(ticket("T-2")).await;
    assert_eq!(w.store.find("ticket", "T-1").await.unwrap(), id);
    let missing = w.store.find("ticket", "T-9").await;
    assert!(matches!(missing, Err(Error::NotFound(_))));

    for (number, conflict) in [("T-1", true), (" ", false)] {
        let command = Command::Create {
            parent: None,
            instance: new(ticket(number)),
        };
        let result = w
            .store
            .write(&w.registry, Uuid::new_v4(), command, &actor("admin"))
            .await;
        match result {
            Err(Error::Conflict(_)) => assert!(conflict),
            Err(Error::Invalid(_)) => assert!(!conflict),
            other => panic!("{other:?}"),
        }
    }
}

#[tokio::test]
async fn forwarded_events_respect_the_rules_of_the_child() {
    let parent = "machine: p\ninitial: a\nstates: { a: {}, b: {} }\n\
                  transitions: [{ event: go, from: a, to: b, children_event: stop }]";
    let child = "machine: c\ninitial: a\nfields: { note: { type: string } }\n\
                 states: { a: {}, b: {} }\n\
                 transitions: [{ event: stop, from: a, to: b, require: [note], inputs: [note] }]";
    let w = World {
        registry: Registry::new([
            Registry::parse(parent).unwrap(),
            Registry::parse(child).unwrap(),
        ])
        .unwrap(),
        store: Store::memory(),
    };
    let created = w
        .create(json!({ "machine": "p", "children": [{ "machine": "c" }] }))
        .await;
    let id = created.instance.id;
    let refused = w.send(id, "go", "operator", json!({})).await;
    assert!(matches!(refused, Err(Error::Invalid(_))), "{refused:?}");
    assert_eq!(w.state(id).await, "a", "nothing may be half done");

    w.send(id, "go", "operator", json!({ "note": "x" }))
        .await
        .unwrap();
    let child = w
        .store
        .detail(ids(&created, "c")[0])
        .await
        .unwrap()
        .instance;
    assert_eq!(
        (child.state.as_str(), &child.context["note"]),
        ("b", &json!("x"))
    );
}

#[test]
fn conditions_combine() {
    let context = json!({ "n": 8, "tags": ["a"], "limit": 5, "text": "hello" });
    let context = context.as_object().unwrap();
    for (condition, expected) in [
        (json!({ "field": "n", "op": "eq", "value": 8.0 }), true),
        (
            json!({ "field": "n", "op": "gt", "value_field": "limit" }),
            true,
        ),
        (
            json!({ "field": "n", "op": "not_in", "value": [1, 8] }),
            false,
        ),
        (
            json!({ "field": "tags", "op": "contains", "value": "a" }),
            true,
        ),
        (
            json!({ "field": "text", "op": "contains", "value": "ell" }),
            true,
        ),
        (json!({ "not": { "field": "x", "op": "exists" } }), true),
        (
            json!({ "all": [
                { "any": [{ "field": "x", "op": "exists" }, { "field": "n", "op": "lt", "value": 9 }] },
                { "not": { "field": "n", "op": "in", "value": [1, 2] } }
            ] }),
            true,
        ),
    ] {
        let parsed: Condition = serde_json::from_value(condition.clone()).unwrap();
        assert_eq!(
            parsed.holds(context, &|_, _| Err("none".to_string())),
            Ok(expected),
            "{condition}"
        );
    }
}

#[test]
fn unsafe_extensions_are_rejected_with_a_reason() {
    let base = "machine: m\ninitial: a\nstates: { a: {}, b: {} }\n\
                fields: { id: { type: string }, n: { type: integer } }\nkey: id\n";
    for (transition, expected) in [
        ("inputs: [id]", "must not change the key"),
        ("set: { n: $now }", "must be a string"),
        ("set: { n: $nope }", "unknown variable"),
        ("set: { n: text }", "must be of type"),
        ("increment: { n: 0.5 }", "cannot add"),
        ("increment: { id: 1 }", "must not change the key"),
        ("when: [{ field: n }]", "needs `op`"),
        ("when: [{ field: n, op: in, value: 3 }]", "does not fit"),
        (
            "when: [{ any: [{ field: x, op: exists }] }]",
            "unknown field",
        ),
        (
            "when: [{ field: n, op: exists, not: { field: n, op: exists } }]",
            "exactly one",
        ),
        ("auto: true, require: [n]", "automatic"),
    ] {
        let yaml = format!("{base}transitions: [{{ event: go, from: a, to: b, {transition} }}]");
        let error = format!("{:#}", single(&yaml).unwrap_err());
        assert!(error.contains(expected), "{transition}: {error}");
    }

    let targets = single(&format!(
        "{base}transitions: [{{ event: go, from: a, to: b, notify: [billing] }}]"
    ))
    .unwrap();
    assert!(targets
        .check_targets(&["default".to_string()].into())
        .is_err());
    assert!(targets
        .check_targets(&["billing".to_string()].into())
        .is_ok());
}

#[tokio::test]
async fn endless_automatic_transitions_are_stopped() {
    let registry = single(
        "machine: m\ninitial: a\nstates: { a: {}, b: {} }\ntransitions:\n\
         - { event: x, from: a, to: b, auto: true }\n- { event: y, from: b, to: a, auto: true }",
    )
    .unwrap();
    let command = Command::Create {
        parent: None,
        instance: new(json!({ "machine": "m" })),
    };
    let result = Store::memory()
        .write(&registry, Uuid::new_v4(), command, &actor("admin"))
        .await;
    assert!(matches!(result, Err(Error::Conflict(_))), "{result:?}");
}
