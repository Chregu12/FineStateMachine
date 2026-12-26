//! Random event sequences: whatever is sent, the invariants of the engine hold.
//! A failure names the seed, which always produces the same sequence.
use std::collections::BTreeMap;
use std::path::Path;

use finestatemachine::definition::{FieldType, Machine, Registry, Transition};
use finestatemachine::engine::{self, Actor, Error, Instance, NewInstance, Tree};
use indexmap::IndexMap;
use serde_json::{json, Map, Value};
use uuid::Uuid;

/// SplitMix64; small, and the same on every machine.
struct Random(u64);

impl Random {
    fn below(&mut self, limit: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        ((z ^ (z >> 31)) % limit as u64) as usize
    }

    fn pick<'a, T>(&mut self, list: &'a [T]) -> &'a T {
        &list[self.below(list.len())]
    }

    fn value(&mut self) -> Value {
        match self.below(9) {
            0 => Value::Null,
            1 => json!(true),
            2 => json!(-1),
            3 => json!(3),
            4 => json!(12.5),
            5 => json!(""),
            6 => json!("printer"),
            7 => json!(["x"]),
            _ => json!({ "a": 1 }),
        }
    }

    /// Mostly fitting data, sometimes nonsense.
    fn data(&mut self, machine: &Machine, names: &[String]) -> Map<String, Value> {
        let mut data = Map::new();
        for name in names {
            if self.below(5) == 0 {
                continue;
            }
            let field = machine.fields.get(name);
            let value = match field {
                _ if self.below(10) == 0 => self.value(),
                Some(field) if !field.one_of.is_empty() => self.pick(&field.one_of).clone(),
                Some(field) => match field.kind {
                    FieldType::Integer => json!(self.below(20)),
                    FieldType::Number => json!(self.below(20) as f64 / 2.0),
                    FieldType::Boolean => json!(self.below(2) == 0),
                    FieldType::Object => json!({}),
                    FieldType::Array => json!([]),
                    FieldType::String => json!("some text"),
                },
                None => json!("some text"),
            };
            data.insert(name.clone(), value);
        }
        data
    }
}

/// In order of creation; sorting by the random ids would make every run differ.
fn snapshot(tree: &Tree) -> IndexMap<Uuid, Instance> {
    let instances = tree.instances.iter();
    instances.map(|(id, i)| (*id, i.clone())).collect()
}

fn check(registry: &Registry, before: &IndexMap<Uuid, Instance>, tree: &Tree) {
    for (id, now) in &tree.instances {
        let machine = registry.get(&now.machine).unwrap();
        let state = machine.states.get(&now.state).expect("a defined state");
        assert_eq!(state.timeout.is_some(), now.due_at.is_some(), "timer");
        for name in now.context.keys() {
            assert!(machine.fields.contains_key(name), "undeclared `{name}`");
        }
        for (name, field) in &machine.fields {
            assert!(!field.required || now.context.contains_key(name), "{name}");
        }
        assert!(now
            .parent_id
            .is_none_or(|p| tree.instances.contains_key(&p)));

        // The history explains every change, without gaps.
        let mut current = before.get(id).map(|old| old.state.clone());
        for entry in tree.history.iter().filter(|entry| entry.instance_id == *id) {
            assert_eq!(entry.from, current, "gap in the history");
            current = Some(entry.to.clone());
        }
        assert_eq!(current.as_ref(), Some(&now.state));

        let Some(old) = before.get(id) else {
            assert!(tree.changed.contains(id), "a new instance is stored");
            continue;
        };
        if json!(old) == json!(now) {
            continue;
        }
        assert!(tree.changed.contains(id), "a change is stored");
        assert!(now.version > old.version, "a change gets a new version");
        assert!(!machine.is_terminal(&old.state), "a final state is left");
    }
}

fn walk(registry: &Registry, seed: u64, reached: &mut BTreeMap<String, usize>) {
    let mut random = Random(seed);
    let machines: Vec<&Machine> = registry.iter().collect();
    let roles = [
        "admin",
        "operator",
        "approver",
        "integrator",
        "employee",
        "manager",
        "none",
    ];
    let mut tree = Tree::default();
    // Every second run mostly does what is offered and so gets further.
    let focused = seed.is_multiple_of(2);
    for _ in 0..if focused { 100 } else { 40 } {
        let actor = Actor {
            name: "random".to_string(),
            roles: vec![if focused {
                "admin"
            } else {
                random.pick(&roles)
            }
            .to_string()],
        };
        let finished = |i: &Instance| registry.get(&i.machine).unwrap().is_terminal(&i.state);
        if focused && tree.instances.values().all(finished) {
            tree = Tree::default();
        }
        let before = snapshot(&tree);
        // The store works on a copy as well and discards it after an error.
        let mut next = Tree::new(before.values().cloned());
        let ids: Vec<Uuid> = tree.instances.keys().copied().collect();
        let result = if ids.is_empty() || random.below(if focused { 60 } else { 12 }) == 0 {
            let machine = *random.pick(&machines);
            let fields = machine.fields.iter().filter(|(_, field)| !field.internal);
            let names: Vec<String> = fields.map(|(name, _)| name.clone()).collect();
            let new_child = |machine: &str, context: Value, children| NewInstance {
                machine: machine.to_string(),
                context: serde_json::from_value(context).unwrap(),
                children,
            };
            let task = || new_child("task", json!({ "domain": "network" }), Vec::new());
            let children = match (machine.machine.as_str(), random.below(4)) {
                (_, 0) => Vec::new(),
                ("order-composition", _) => {
                    vec![new_child("order", json!({ "name": "Fibre" }), vec![task()])]
                }
                (_, count) => (1..=count).map(|_| task()).collect(),
            };
            let new = NewInstance {
                machine: machine.machine.clone(),
                context: random.data(machine, &names),
                children,
            };
            let parent = (!ids.is_empty()).then(|| *random.pick(&ids));
            engine::create(registry, &mut next, parent, &new, &actor).map(|_| ())
        } else {
            let id = *random.pick(&ids);
            let instance = &before[&id];
            let machine = registry.get(&instance.machine).unwrap();
            if let (Some(due), 0) = (instance.due_at, random.below(4)) {
                engine::fire_timeout(registry, &mut next, id, due)
            } else if machine.transitions.is_empty() {
                continue;
            } else {
                let mut choice: Vec<&Transition> = machine.transitions.iter().collect();
                if focused && random.below(5) > 0 {
                    let offers = engine::available(registry, instance, &actor);
                    choice.retain(|t| offers.iter().any(|offer| offer.event == t.event));
                    // Ending everything at once would leave little to test.
                    if choice.iter().any(|t| !machine.is_terminal(&t.to)) && random.below(5) > 0 {
                        choice.retain(|t| !machine.is_terminal(&t.to));
                    }
                }
                if choice.is_empty() {
                    continue;
                }
                let transition = *random.pick(&choice);
                let mut names = transition.require.clone();
                names.extend(transition.inputs.iter().cloned());
                let data = random.data(machine, &names);
                let event = &transition.event;
                let result = engine::fire(registry, &mut next, id, event, &data, &actor);
                if result.is_ok() {
                    let offers = engine::available(registry, instance, &actor);
                    let offered = offers.iter().any(|offer| offer.event == event);
                    assert!(offered, "`{event}` worked but was not offered");
                }
                result
            }
        };
        match result {
            Ok(()) => {
                check(registry, &before, &next);
                for instance in next.instances.values() {
                    let state = format!("{}.{}", instance.machine, instance.state);
                    *reached.entry(state).or_default() += 1;
                }
                tree = Tree::new(next.instances.into_values());
            }
            Err(Error::Storage(error)) => panic!("internal error: {error:#}"),
            Err(_) => {}
        }
    }
}

#[test]
fn random_events_never_break_an_invariant() {
    let registry = Registry::load_dir(Path::new("machines")).unwrap();
    let mut reached = BTreeMap::new();
    for seed in 0..1_000 {
        let run = std::panic::AssertUnwindSafe(|| walk(&registry, seed, &mut reached));
        if let Err(panic) = std::panic::catch_unwind(run) {
            eprintln!("failed with seed {seed}");
            std::panic::resume_unwind(panic);
        }
    }
    // Otherwise the test would say little.
    for machine in registry.iter() {
        for state in machine.states.keys() {
            let state = format!("{}.{state}", machine.machine);
            assert!(reached.contains_key(&state), "never reached {state}");
        }
    }
}

#[test]
fn damaged_definitions_are_refused_without_a_panic() {
    let texts = ["ticket", "order", "task"]
        .map(|name| std::fs::read_to_string(format!("machines/{name}.yaml")).unwrap());
    let mut accepted = 0;
    for seed in 0..3_000 {
        let mut random = Random(seed);
        let text = random.pick(&texts);
        let mut lines: Vec<&str> = text.lines().collect();
        for _ in 0..=random.below(2) {
            let (a, b) = (random.below(lines.len()), random.below(lines.len()));
            match random.below(3) {
                0 => {
                    lines.remove(a);
                }
                1 => lines.swap(a, b),
                _ => lines[a] = lines[b],
            }
        }
        let Ok(machine) = Registry::parse(&lines.join("\n")) else {
            continue;
        };
        let name = machine.machine.clone();
        let Ok(registry) = Registry::new([machine]) else {
            continue;
        };
        accepted += 1;
        assert!(finestatemachine::guide::describe(&registry, &name).is_some());
        assert!(registry.mermaid(&name).is_some());
        let _ = finestatemachine::scenario::run(&registry, registry.get(&name).unwrap());
    }
    assert!(accepted > 50, "{accepted}");
}
