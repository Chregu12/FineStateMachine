//! Runs the `tests` of machine definitions against the engine.
use anyhow::{bail, Context, Result};
use serde_json::Value;

use crate::definition::{same, ErrorKind, Machine, Registry, Scenario, Step};
use crate::engine::{self, Actor, Error, Instance, NewInstance, Tree, ADMIN};

/// Runs all scenarios of a machine; the error names the failing step.
pub fn run(registry: &Registry, machine: &Machine) -> Result<()> {
    machine.tests.iter().try_for_each(|scenario| {
        run_one(registry, machine, scenario)
            .with_context(|| format!("machine `{}`, test `{}`", machine.machine, scenario.name))
    })
}

fn run_one(registry: &Registry, machine: &Machine, scenario: &Scenario) -> Result<()> {
    let admin = Actor {
        name: "test".to_string(),
        roles: vec![ADMIN.to_string()],
    };
    let new = NewInstance {
        machine: machine.machine.clone(),
        context: scenario.context.clone(),
        children: scenario.children.clone(),
    };
    let mut tree = Tree::default();
    engine::create(registry, &mut tree, None, &new, &admin).context("creation failed")?;
    for (index, step) in scenario.steps.iter().enumerate() {
        tree = run_step(registry, tree, step).with_context(|| format!("step {}", index + 1))?;
    }
    Ok(())
}

/// Finds `task` (the first one) or `task#2`; the root comes first.
fn find<'a>(tree: &'a Tree, at: Option<&str>) -> Result<&'a Instance> {
    let Some(at) = at else {
        return tree.instances.values().next().context("empty tree");
    };
    let (machine, number) = match at.split_once('#') {
        Some((machine, number)) => (machine, number.parse::<usize>().ok().filter(|n| *n > 0)),
        None => (at, Some(1)),
    };
    let number = number.with_context(|| format!("`{at}` is not of the form machine#1"))?;
    tree.instances
        .values()
        .filter(|i| i.machine == machine)
        .nth(number - 1)
        .with_context(|| format!("there is no `{at}`"))
}

fn run_step(registry: &Registry, tree: Tree, step: &Step) -> Result<Tree> {
    // Like the store, start every event with a clean change set.
    let before = Tree::new(tree.instances.into_values());
    let mut after = before.clone();
    let target = find(&before, step.at.as_deref())?;
    let result = match (&step.event, step.timeout) {
        (Some(_), true) => bail!("use either `event` or `timeout`"),
        (Some(event), false) => {
            let actor = Actor {
                name: "test".to_string(),
                roles: step.roles.0.clone(),
            };
            engine::fire(registry, &mut after, target.id, event, &step.data, &actor)
        }
        (None, true) => {
            let due = target
                .due_at
                .with_context(|| format!("state `{}` has no timeout", target.state))?;
            engine::fire_timeout(registry, &mut after, target.id, due)
        }
        (None, false) => Ok(()),
    };

    let after = match (result, step.error) {
        (Ok(()), None) => after,
        (Ok(()), Some(expected)) => bail!("expected the error {expected:?}, but it worked"),
        (Err(error), Some(expected)) if kind(&error) == Some(expected) => before,
        (Err(error), _) => return Err(error.into()),
    };
    if let Some(expected) = &step.expect_effect {
        if !after.effects.iter().any(|job| job.call.effect == *expected) {
            bail!("expected the effect `{expected}` to be triggered");
        }
    }
    let target = find(&after, step.at.as_deref())?;
    if let Some(expected) = &step.expect {
        if *expected != target.state {
            bail!("expected state `{expected}`, got `{}`", target.state);
        }
    }
    for (field, expected) in &step.expect_context {
        let actual = target.context.get(field).unwrap_or(&Value::Null);
        if !same(actual, expected) {
            bail!("expected `{field}` to be {expected}, got {actual}");
        }
    }
    Ok(after)
}

fn kind(error: &Error) -> Option<ErrorKind> {
    match error {
        Error::Forbidden(_) => Some(ErrorKind::Forbidden),
        Error::Conflict(_) => Some(ErrorKind::Conflict),
        Error::Invalid(_) => Some(ErrorKind::Invalid),
        Error::NotFound(_) | Error::Storage(_) => None,
    }
}
