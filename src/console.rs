//! Commands besides the server itself.
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use crate::definition::{identifier, Machine, Registry};
use crate::scenario;
use crate::store::Store;

/// Text of the `help` command.
pub const HELP: &str = "\
FineStateMachine

  serve                    start the server (default)
  guide [machine]          how to use this program, or one machine

  migrate                  apply pending database migrations
  migrate:status           show which migrations are applied

  make:machine <name>      create a new machine definition
  copy <machine> <name>    copy a machine definition under a new name
  machine:list             list all machines
  validate [dir]           check all definitions and run their tests
  graph <machine>          print a Mermaid diagram
  schema                   print the JSON Schema of definitions

  queue:failed             list events and effects that were given up
  queue:retry              run all of them again

  hash-password            create a password hash for auth.yaml
  healthcheck              check a running server
  help                     show this text
";

/// Prints all machines with their states.
pub fn list(registry: &Registry) {
    for machine in registry.iter() {
        let states: Vec<&str> = machine.states.keys().map(String::as_str).collect();
        println!("{:<24} {}", machine.machine, states.join(", "));
    }
}

/// Runs the `tests` of all definitions, which are already checked.
pub fn validate(registry: &Registry) -> Result<()> {
    for machine in registry.iter() {
        scenario::run(registry, machine)?;
        println!(
            "ok  {} ({} states, {} transitions, {} rollup rules, {} tests)",
            machine.machine,
            machine.states.len(),
            machine.transitions.len(),
            machine.rollup.len(),
            machine.tests.len()
        );
    }
    Ok(())
}

/// Prints a Mermaid diagram of a machine.
pub fn graph(registry: &Registry, name: &str) -> Result<()> {
    let diagram = registry
        .mermaid(name)
        .with_context(|| format!("unknown machine `{name}`"))?;
    print!("{diagram}");
    Ok(())
}

/// Creates a small definition to start from.
pub fn make_machine(registry: &Registry, dir: &Path, name: &str) -> Result<PathBuf> {
    identifier(name)?;
    let schema = "../schema/machine.schema.json";
    let hint = if dir.join(schema).exists() {
        format!("# yaml-language-server: $schema={schema}\n")
    } else {
        String::new()
    };
    let text = format!(
        "{hint}machine: {name}
title: {name}
initial: open
create_roles: [operator]

fields:
  name: {{ type: string, required: true, min: 1, max: 200 }}

states:
  open: {{}}
  in_progress: {{}}
  done: {{ terminal: true, tone: good }}

transitions:
  - {{ event: start, from: open, to: in_progress }}
  - {{ event: finish, from: in_progress, to: done }}

tests:
  - name: runs through
    context: {{ name: Example }}
    steps:
      - {{ event: start, as: operator, expect: in_progress }}
      - {{ event: finish, as: operator, expect: done }}
"
    );
    add(registry, dir, name, &text)
}

/// Copies a YAML definition including its comments.
pub fn copy(registry: &Registry, dir: &Path, from: &str, to: &str) -> Result<PathBuf> {
    identifier(to)?;
    if registry.get(from).is_none() {
        bail!("unknown machine `{from}`");
    }
    let text = source(dir, from)?;
    let mut renamed = false;
    let lines: Vec<String> = text
        .lines()
        .map(|line| {
            if !renamed && line.starts_with("machine:") {
                renamed = true;
                return format!("machine: {to}");
            }
            line.to_string()
        })
        .collect();
    add(registry, dir, to, &(lines.join("\n") + "\n"))
}

fn source(dir: &Path, name: &str) -> Result<String> {
    for entry in fs::read_dir(dir)? {
        let path = entry?.path();
        let extension = path.extension().and_then(|e| e.to_str());
        if !matches!(extension, Some("yaml" | "yml")) {
            continue;
        }
        let text = fs::read_to_string(&path)?;
        if Registry::parse(&text).is_ok_and(|machine| machine.machine == name) {
            return Ok(text);
        }
    }
    bail!(
        "`{name}` is not defined in a YAML file of {}",
        dir.display()
    )
}

/// Writes a new definition, but only if everything still fits together.
fn add(registry: &Registry, dir: &Path, name: &str, text: &str) -> Result<PathBuf> {
    let machine: Machine = Registry::parse(text)?;
    if machine.machine != name {
        bail!("could not set the name of the machine");
    }
    let all = registry.iter().cloned().chain([machine]);
    let extended = Registry::with_extensions(all, registry.extensions().clone())?;
    if let Some(machine) = extended.get(name) {
        scenario::run(&extended, machine)?;
    }
    let path = dir.join(format!("{name}.yaml"));
    // Never overwrites a file.
    let mut file =
        fs::File::create_new(&path).with_context(|| format!("cannot create {}", path.display()))?;
    file.write_all(text.as_bytes())?;
    Ok(path)
}

/// Applies pending migrations and names them.
pub async fn migrate(store: &Store) -> Result<()> {
    let pending: Vec<String> = pending(store).await?;
    store.migrate().await?;
    if pending.is_empty() {
        println!("nothing to migrate");
    }
    for name in pending {
        println!("migrated  {name}");
    }
    Ok(())
}

/// Prints all migrations and whether they are applied.
pub async fn migrate_status(store: &Store) -> Result<()> {
    for (name, applied) in store.migrations().await? {
        println!("{}  {name}", if applied { "applied" } else { "pending" });
    }
    Ok(())
}

/// Names of migrations that are not applied yet.
pub async fn pending(store: &Store) -> Result<Vec<String>> {
    let all = store.migrations().await?;
    Ok(all
        .into_iter()
        .filter(|(_, applied)| !applied)
        .map(|(name, _)| name)
        .collect())
}

/// Prints events and effects that were given up.
pub async fn queue_failed(store: &Store) -> Result<()> {
    let letters = store.dead_letters().await?;
    if letters.is_empty() {
        println!("nothing failed");
    }
    for letter in letters {
        println!(
            "{}  {}  {}  {}",
            letter.id,
            letter.target,
            letter.event_type,
            letter.last_error.unwrap_or_default()
        );
    }
    Ok(())
}

/// Queues all of them again.
pub async fn queue_retry(store: &Store) -> Result<()> {
    println!("{} queued again", store.requeue_dead_letters().await?);
    Ok(())
}
