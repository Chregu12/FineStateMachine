//! The guide must not drift away from the program.
use std::path::Path;

use finestatemachine::console::HELP;
use finestatemachine::definition::Registry;
use finestatemachine::engine::NewInstance;
use finestatemachine::guide::{describe, GUIDE};
use finestatemachine::scenario;
use serde_json::Value;

/// Contents of the fenced blocks of a language, also indented ones.
fn blocks(text: &str, language: &str) -> Vec<String> {
    let mut found = Vec::new();
    let mut current: Option<String> = None;
    for line in text.lines() {
        match (&mut current, line.trim()) {
            (None, fence) if fence == format!("```{language}") => current = Some(String::new()),
            (Some(_), "```") => found.extend(current.take()),
            (Some(block), _) => *block += &format!("{line}\n"),
            _ => {}
        }
    }
    found
}

#[test]
fn every_route_command_and_yaml_key_is_explained() {
    let api = include_str!("../src/web/api.rs");
    let mut routes = 0;
    for part in api.split("\"/").skip(1) {
        let route = format!("/{}", part.split('"').next().unwrap());
        if route.starts_with("/api") || route == "/metrics" {
            let quoted = GUIDE.contains(&format!("{route}`"));
            assert!(quoted, "route {route} is missing");
            routes += 1;
        }
    }
    assert!(routes > 20);

    for line in HELP.lines().filter(|line| line.starts_with("  ")) {
        let command = line.split_whitespace().next().unwrap();
        assert!(GUIDE.contains(&format!("`{command}`")), "command {command}");
    }

    let schema: Value = serde_json::from_str(&Registry::json_schema()).unwrap();
    let mut keys = vec![&schema["properties"]];
    keys.extend(
        schema["$defs"]
            .as_object()
            .unwrap()
            .values()
            .map(|d| &d["properties"]),
    );
    let keys = keys.into_iter().filter_map(Value::as_object);
    for key in keys.flat_map(|properties| properties.keys()) {
        assert!(GUIDE.contains(&format!("`{key}`")), "YAML key {key}");
    }
}

#[test]
fn the_examples_of_the_guide_work() {
    let yaml = blocks(GUIDE, "yaml");
    assert_eq!(yaml.len(), 1);
    let registry = Registry::new([Registry::parse(&yaml[0]).unwrap()]).unwrap();
    scenario::run(&registry, registry.get("vacation").unwrap()).unwrap();
    for json in blocks(GUIDE, "json") {
        serde_json::from_str::<Value>(&json).unwrap();
    }
}

#[test]
fn every_machine_explains_itself_with_a_valid_request() {
    let registry = Registry::load_dir(Path::new("machines")).unwrap();
    for machine in registry.iter() {
        let text = describe(&registry, &machine.machine).unwrap();
        for state in machine.states.keys() {
            assert!(text.contains(&format!("### `{state}`")), "{state}");
        }
        let request = &blocks(&text, "http")[0];
        let (_, body) = request.split_once("\n\n").unwrap();
        let mut body: Value = serde_json::from_str(body).unwrap();
        body.as_object_mut().unwrap().remove("request_id").unwrap();
        let new: NewInstance = serde_json::from_value(body).unwrap();
        let admin = finestatemachine::engine::Actor {
            name: "test".to_string(),
            roles: vec!["admin".to_string()],
        };
        let mut tree = Default::default();
        finestatemachine::engine::create(&registry, &mut tree, None, &new, &admin).unwrap();
    }
    let ticket = describe(&registry, "ticket").unwrap();
    for expected in [
        "- `reject` → `in_progress`: by `approver`; needs data `reason`",
        "happens by itself; only if `rejections` ≥ 3",
        "After 3d the server sends `expire`",
        "`expire` → `in_progress`: by nobody but `admin`",
    ] {
        assert!(ticket.contains(expected), "{expected}\n{ticket}");
    }
}
