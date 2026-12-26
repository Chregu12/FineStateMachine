//! The state machine engine. Pure: it changes an in-memory tree of instances
//! and reports what happened; storage is somebody else's job.
use std::collections::BTreeSet;

use chrono::{DateTime, Utc};
use indexmap::IndexMap;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use thiserror::Error;
use uuid::Uuid;

use crate::definition::{all_hold, Machine, Registry, SetValue, Transition};
use crate::extension::{Call, EffectCall};

const MAX_TREE: usize = 500;
const MAX_KEY_LENGTH: usize = 200;
const MAX_ROLLUP_STEPS: usize = 1_000;
/// Outbox target used unless a definition says otherwise.
pub const DEFAULT_TARGET: &str = "default";
/// Role that may do everything.
pub const ADMIN: &str = "admin";

/// Why an operation was refused. The message is meant for the caller.
#[derive(Debug, Error)]
pub enum Error {
    /// No such instance or machine (HTTP 404).
    #[error("{0}")]
    NotFound(String),
    /// Not possible in the current state (HTTP 409).
    #[error("{0}")]
    Conflict(String),
    /// Data is missing or wrong (HTTP 422).
    #[error("{0}")]
    Invalid(String),
    /// The roles of the actor do not suffice (HTTP 403).
    #[error("forbidden: {0}")]
    Forbidden(String),
    /// Database or internal problem (HTTP 500).
    #[error(transparent)]
    Storage(#[from] anyhow::Error),
}

impl From<sqlx::Error> for Error {
    fn from(error: sqlx::Error) -> Self {
        Self::Storage(error.into())
    }
}

/// One running case of a machine.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Instance {
    /// Identifies the instance.
    pub id: Uuid,
    /// Topmost ancestor; the id itself for a root.
    pub root_id: Uuid,
    /// Direct parent, if any.
    pub parent_id: Option<Uuid>,
    /// Name of its machine.
    pub machine: String,
    /// Business key, unique per machine.
    #[serde(default)]
    pub key: Option<String>,
    /// Current state; only events change it.
    pub state: String,
    /// Grows with every change; used for optimistic locking.
    pub version: i64,
    /// The version in which the current state was entered.
    #[serde(skip)]
    pub entered_version: i64,
    /// Its data as described by `fields`.
    pub context: Map<String, Value>,
    /// When the state's timeout fires.
    #[serde(default)]
    pub due_at: Option<DateTime<Utc>>,
    /// When it was created.
    pub created_at: DateTime<Utc>,
    /// When it last changed.
    pub updated_at: DateTime<Utc>,
}

/// One change of one instance.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct HistoryEntry {
    /// Instance that changed.
    pub instance_id: Uuid,
    /// Its machine.
    pub machine: String,
    /// `created`, `rollup` or the name of the event.
    pub event: String,
    /// State before; `None` on creation.
    pub from: Option<String>,
    /// State afterwards.
    pub to: String,
    /// Who sent the event; `system`, `timer` or `effect:<name>` for the server.
    pub actor: String,
    /// Data sent with the event.
    pub data: Map<String, Value>,
    /// When it happened.
    pub at: DateTime<Utc>,
    /// Outbox targets that receive this change.
    #[serde(skip)]
    pub notify: Vec<String>,
}

fn targets(definition: &Machine, transition: Option<&Transition>) -> Vec<String> {
    transition
        .and_then(|t| t.notify.clone())
        .or_else(|| definition.notify.clone())
        .unwrap_or_else(|| vec![DEFAULT_TARGET.to_string()])
}

/// An event an actor may send, with the data it takes.
#[derive(Debug, Clone, Serialize)]
pub struct Offer<'a> {
    /// Name for the URL.
    pub event: &'a str,
    /// Data that must be present.
    pub require: Vec<&'a str>,
    /// All data the event makes use of, including `require`.
    pub data: Vec<&'a str>,
}

/// An effect to run once the transition is stored.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectJob {
    /// What the effect gets to see.
    pub call: EffectCall,
    /// Event to send if it works.
    pub success: Option<String>,
    /// Event to send if it finally fails.
    pub failure: Option<String>,
    /// Attempts before giving up.
    pub attempts: i32,
    /// The result only counts while the instance is still in this visit of
    /// the state.
    pub entered_version: i64,
}

/// An instance to create, with optional children.
#[derive(Debug, Clone, Serialize, Deserialize, schemars::JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct NewInstance {
    /// Name of the machine.
    pub machine: String,
    /// Its data; must fit `fields`.
    #[serde(default)]
    pub context: Map<String, Value>,
    /// Children to create below it.
    #[serde(default)]
    pub children: Vec<NewInstance>,
}

/// Who sends an event.
#[derive(Debug, Clone)]
pub struct Actor {
    /// Shown in the history.
    pub name: String,
    /// Compared with `roles` and `create_roles`.
    pub roles: Vec<String>,
}

impl Actor {
    /// Whether one of the roles is allowed; `admin` always is.
    pub fn may(&self, allowed: &[String]) -> bool {
        self.roles
            .iter()
            .any(|role| role == ADMIN || allowed.contains(role))
    }
}

/// A root instance and all its descendants, plus what an operation changed.
#[derive(Debug, Clone, Default)]
pub struct Tree {
    /// All instances, parents before children.
    pub instances: IndexMap<Uuid, Instance>,
    /// Instances to store.
    pub changed: BTreeSet<Uuid>,
    /// What happened, in order.
    pub history: Vec<HistoryEntry>,
    /// Effects to run once the tree is stored.
    pub effects: Vec<EffectJob>,
}

impl Tree {
    /// A tree without changes.
    pub fn new(instances: impl IntoIterator<Item = Instance>) -> Self {
        Self {
            instances: instances.into_iter().map(|i| (i.id, i)).collect(),
            ..Self::default()
        }
    }

    /// The instance, or `NotFound`.
    pub fn get(&self, id: Uuid) -> Result<&Instance, Error> {
        self.instances
            .get(&id)
            .ok_or_else(|| Error::NotFound(format!("instance {id} not found")))
    }

    /// Direct children.
    pub fn children(&self, id: Uuid) -> impl Iterator<Item = &Instance> {
        self.instances
            .values()
            .filter(move |i| i.parent_id == Some(id))
    }

    fn depth(&self, mut id: Uuid) -> usize {
        let mut depth = 0;
        while let Some(parent) = self.instances.get(&id).and_then(|i| i.parent_id) {
            depth += 1;
            id = parent;
        }
        depth
    }
}

fn machine<'a>(registry: &'a Registry, name: &str) -> Result<&'a Machine, Error> {
    registry.get(name).ok_or_else(|| {
        let known: Vec<&str> = registry.iter().map(|m| m.machine.as_str()).collect();
        Error::Invalid(format!(
            "unknown machine `{name}` (known: {})",
            known.join(", ")
        ))
    })
}

fn check_field(
    registry: &Registry,
    machine: &Machine,
    name: &str,
    value: &Value,
) -> Result<(), Error> {
    let field = machine.fields.get(name).ok_or_else(|| {
        let known: Vec<&str> = machine.fields.keys().map(String::as_str).collect();
        Error::Invalid(format!(
            "`{}` has no field `{name}` (fields: {})",
            machine.machine,
            known.join(", ")
        ))
    })?;
    field.check(name, value).map_err(Error::Invalid)?;
    match &field.check {
        Some(check) => registry
            .extensions()
            .field_check(check, value)
            .map_err(|reason| Error::Invalid(format!("`{name}`: {reason}"))),
        None => Ok(()),
    }
}

fn validate_context(
    registry: &Registry,
    machine: &Machine,
    context: &Map<String, Value>,
) -> Result<(), Error> {
    for (name, value) in context {
        check_field(registry, machine, name, value)?;
    }
    if let Some((name, _)) = machine
        .fields
        .iter()
        .find(|(name, field)| field.required && !context.contains_key(*name))
    {
        return Err(Error::Invalid(format!("field `{name}` is required")));
    }
    Ok(())
}

fn business_key(
    definition: &Machine,
    context: &Map<String, Value>,
) -> Result<Option<String>, Error> {
    let Some(field) = &definition.key else {
        return Ok(None);
    };
    let Some(key) = context.get(field).and_then(Value::as_str) else {
        return Ok(None);
    };
    if key.trim().is_empty() || key.chars().count() > MAX_KEY_LENGTH {
        return Err(Error::Invalid(format!(
            "`{field}` must have 1 to {MAX_KEY_LENGTH} characters"
        )));
    }
    Ok(Some(key.to_string()))
}

fn due_at(definition: &Machine, state: &str, now: DateTime<Utc>) -> Option<DateTime<Utc>> {
    let timeout = definition.states.get(state)?.timeout.as_ref()?;
    Some(now + timeout.duration()?)
}

/// Creates an instance (and its children) below `parent`, or as a new root.
pub fn create(
    registry: &Registry,
    tree: &mut Tree,
    parent: Option<Uuid>,
    new: &NewInstance,
    actor: &Actor,
) -> Result<Uuid, Error> {
    check_create(registry, new, actor)?;
    if let Some(parent) = parent {
        let parent = tree.get(parent)?;
        if machine(registry, &parent.machine)?.is_terminal(&parent.state) {
            return Err(Error::Conflict(format!(
                "parent is already `{}`",
                parent.state
            )));
        }
    }
    let id = insert(registry, tree, parent, new, actor)?;
    settle(registry, tree)?;
    Ok(id)
}

fn check_create(registry: &Registry, new: &NewInstance, actor: &Actor) -> Result<(), Error> {
    let definition = machine(registry, &new.machine)?;
    if !actor.may(&definition.create_roles) {
        return Err(Error::Forbidden(format!(
            "not allowed to create `{}`",
            new.machine
        )));
    }
    if let Some(name) = new
        .context
        .keys()
        .find(|name| definition.fields.get(*name).is_some_and(|f| f.internal))
    {
        return Err(Error::Invalid(format!(
            "`{name}` is set by the workflow and cannot be given"
        )));
    }
    new.children
        .iter()
        .try_for_each(|child| check_create(registry, child, actor))
}

fn insert(
    registry: &Registry,
    tree: &mut Tree,
    parent: Option<Uuid>,
    new: &NewInstance,
    actor: &Actor,
) -> Result<Uuid, Error> {
    if tree.instances.len() >= MAX_TREE {
        return Err(Error::Invalid(format!(
            "a tree is limited to {MAX_TREE} instances"
        )));
    }
    let definition = machine(registry, &new.machine)?;
    validate_context(registry, definition, &new.context)?;
    let key = business_key(definition, &new.context)?;

    let id = Uuid::new_v4();
    let now = Utc::now();
    let root_id = match parent {
        Some(parent) => tree.get(parent)?.root_id,
        None => id,
    };
    tree.instances.insert(
        id,
        Instance {
            id,
            root_id,
            parent_id: parent,
            machine: new.machine.clone(),
            key,
            state: definition.initial.clone(),
            version: 1,
            entered_version: 1,
            context: new.context.clone(),
            due_at: due_at(definition, &definition.initial, now),
            created_at: now,
            updated_at: now,
        },
    );
    tree.changed.insert(id);
    tree.history.push(HistoryEntry {
        instance_id: id,
        machine: new.machine.clone(),
        event: "created".to_string(),
        from: None,
        to: definition.initial.clone(),
        actor: actor.name.clone(),
        data: Map::new(),
        at: now,
        notify: targets(definition, None),
    });
    for child in &new.children {
        insert(registry, tree, Some(id), child, actor)?;
    }
    spawn(registry, tree, id, actor)?;
    Ok(id)
}

/// Creates the children declared for the state the instance has just entered.
fn spawn(registry: &Registry, tree: &mut Tree, id: Uuid, actor: &Actor) -> Result<(), Error> {
    let instance = tree.get(id)?.clone();
    let definition = machine(registry, &instance.machine)?;
    let Some(state) = definition.states.get(&instance.state) else {
        return Ok(());
    };
    for spawn in &state.spawn {
        let mut context = spawn.context.clone();
        for field in &spawn.copy {
            if let Some(value) = instance.context.get(field) {
                context.insert(field.clone(), value.clone());
            }
        }
        let new = NewInstance {
            machine: spawn.machine.clone(),
            context,
            children: Vec::new(),
        };
        insert(registry, tree, Some(id), &new, actor)?;
    }
    Ok(())
}

/// The instance and event a transition is examined for.
struct Attempt<'a> {
    registry: &'a Registry,
    instance: &'a Instance,
    data: &'a Map<String, Value>,
    actor: &'a Actor,
}

impl<'a> Attempt<'a> {
    fn call(
        &'a self,
        transition: &'a Transition,
        context: &'a Map<String, Value>,
        with: &'a Map<String, Value>,
    ) -> Call<'a> {
        Call {
            machine: &self.instance.machine,
            instance_id: self.instance.id,
            key: self.instance.key.as_deref(),
            state: &self.instance.state,
            event: &transition.event,
            context,
            data: self.data,
            actor: &self.actor.name,
            with,
        }
    }

    fn passes(&self, transition: &Transition, context: &Map<String, Value>) -> Result<bool, Error> {
        all_hold(&transition.when, context, &|name, with| {
            self.registry
                .extensions()
                .guard(name, &self.call(transition, context, with))
        })
        .map_err(Error::Invalid)
    }

    /// The context with the event data the transition accepts.
    fn with_inputs(
        &self,
        definition: &Machine,
        transition: &Transition,
    ) -> Result<Map<String, Value>, Error> {
        let mut context = self.instance.context.clone();
        for name in &transition.inputs {
            if let Some(value) = self.data.get(name) {
                check_field(self.registry, definition, name, value)?;
                context.insert(name.clone(), value.clone());
            }
        }
        Ok(context)
    }

    /// The first transition whose guard holds, with the context including
    /// inputs.
    fn choose<'t>(
        &self,
        definition: &Machine,
        candidates: impl IntoIterator<Item = &'t Transition>,
    ) -> Result<Option<Chosen<'t>>, Error> {
        for transition in candidates {
            let context = self.with_inputs(definition, transition)?;
            if self.passes(transition, &context)? {
                return Ok(Some((transition, context)));
            }
        }
        Ok(None)
    }

    /// Executes `set`, `increment` and `run`.
    fn run_actions(
        &self,
        definition: &Machine,
        transition: &Transition,
        context: &mut Map<String, Value>,
    ) -> Result<(), Error> {
        // `$context` refers to the values before this transition's changes.
        let before = context.clone();
        for (name, source) in &transition.set {
            let value = match SetValue::parse(source)? {
                SetValue::Literal(Value::Null) => {
                    context.remove(name);
                    continue;
                }
                SetValue::Literal(value) => Some(value.clone()),
                SetValue::Now => {
                    let now = Utc::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, true);
                    Some(Value::String(now))
                }
                SetValue::Actor => Some(Value::String(self.actor.name.clone())),
                SetValue::Data(key) => self.data.get(key).cloned(),
                SetValue::Context(field) => before.get(field).cloned(),
            };
            // Without a source value the field keeps what it has.
            if let Some(value) = value.filter(|value| !value.is_null()) {
                check_field(self.registry, definition, name, &value)?;
                context.insert(name.clone(), value);
            }
        }
        for (name, by) in &transition.increment {
            let overflow = || Error::Invalid(format!("`{name}` is out of range"));
            let current = context.get(name).cloned().unwrap_or_else(|| 0.into());
            let sum = match (current.as_i64(), by.as_i64()) {
                (Some(a), Some(b)) => Value::from(a.checked_add(b).ok_or_else(overflow)?),
                _ => current
                    .as_f64()
                    .zip(by.as_f64())
                    .and_then(|(a, b)| serde_json::Number::from_f64(a + b))
                    .map(Value::Number)
                    .ok_or_else(overflow)?,
            };
            check_field(self.registry, definition, name, &sum)?;
            context.insert(name.clone(), sum);
        }
        for action in &transition.run {
            let changes = self
                .registry
                .extensions()
                .action(&action.call, &self.call(transition, context, &action.with))
                .map_err(Error::Invalid)?;
            for (name, value) in changes {
                if definition.key.as_ref() == Some(&name) {
                    return Err(Error::Invalid(format!("`{name}` is the key and fixed")));
                }
                if !value.is_null() {
                    check_field(self.registry, definition, &name, &value)?;
                    context.insert(name, value);
                } else if definition.fields.get(&name).is_some_and(|f| f.required) {
                    return Err(Error::Invalid(format!("field `{name}` is required")));
                } else {
                    context.remove(&name);
                }
            }
        }
        Ok(())
    }
}

type Chosen<'a> = (&'a Transition, Map<String, Value>);

fn check_required(transition: &Transition, data: &Map<String, Value>) -> Result<(), Error> {
    for key in &transition.require {
        let missing = match data.get(key) {
            None | Some(Value::Null) => true,
            Some(Value::String(text)) => text.trim().is_empty(),
            Some(_) => false,
        };
        if missing {
            return Err(Error::Invalid(format!(
                "`{key}` is required for `{}`",
                transition.event
            )));
        }
    }
    Ok(())
}

/// Events the actor could send to the instance right now. An event whose guard
/// depends on its own inputs is offered, because the data decides.
pub fn available<'a>(registry: &'a Registry, instance: &Instance, actor: &Actor) -> Vec<Offer<'a>> {
    let Some(definition) = registry.get(&instance.machine) else {
        return Vec::new();
    };
    let nothing = Map::new();
    let attempt = Attempt {
        registry,
        instance,
        data: &nothing,
        actor,
    };
    let mut variants: IndexMap<&str, Vec<&Transition>> = IndexMap::new();
    let mut decided = BTreeSet::new();
    for t in &definition.transitions {
        if !definition.leaves(t, &instance.state)
            || !actor.may(&t.roles)
            || decided.contains(t.event.as_str())
        {
            continue;
        }
        let open = t
            .when
            .iter()
            .flat_map(|c| c.fields())
            .any(|field| t.inputs.iter().any(|input| input == field))
            // A registered guard may look at any data.
            || (!(t.inputs.is_empty() && t.require.is_empty())
                && t.when.iter().any(|c| !c.calls().is_empty()));
        if open {
            variants.entry(&t.event).or_default().push(t);
        } else if attempt.passes(t, &instance.context).unwrap_or(false) {
            variants.entry(&t.event).or_default().push(t);
            decided.insert(t.event.as_str());
        }
    }
    variants
        .into_iter()
        .map(|(event, variants)| {
            let mut data: Vec<&str> = Vec::new();
            for name in variants
                .iter()
                .flat_map(|t| t.require.iter().chain(&t.inputs))
            {
                if !data.contains(&name.as_str()) {
                    data.push(name);
                }
            }
            let require = data
                .iter()
                .copied()
                .filter(|name| variants.iter().all(|t| t.require.iter().any(|r| r == name)))
                .collect();
            Offer {
                event,
                require,
                data,
            }
        })
        .collect()
}

/// Sends an event to an instance.
pub fn fire(
    registry: &Registry,
    tree: &mut Tree,
    id: Uuid,
    event: &str,
    data: &Map<String, Value>,
    actor: &Actor,
) -> Result<(), Error> {
    let instance = tree.get(id)?.clone();
    let definition = machine(registry, &instance.machine)?;
    let candidates: Vec<&Transition> = definition.candidates(&instance.state, event).collect();
    if candidates.is_empty() {
        let possible: BTreeSet<&str> = definition
            .transitions
            .iter()
            .filter(|t| !t.auto && definition.leaves(t, &instance.state))
            .map(|t| t.event.as_str())
            .collect();
        let hint = if possible.is_empty() {
            "the state is final or changes by itself".to_string()
        } else {
            let possible: Vec<&str> = possible.into_iter().collect();
            format!("possible events: {}", possible.join(", "))
        };
        return Err(Error::Conflict(format!(
            "event `{event}` is not allowed in state `{}` ({hint})",
            instance.state
        )));
    }
    // Authorize before evaluating guards, so they leak nothing.
    let permitted: Vec<&Transition> = candidates
        .into_iter()
        .filter(|t| actor.may(&t.roles))
        .collect();
    if permitted.is_empty() {
        return Err(Error::Forbidden(format!("not allowed to send `{event}`")));
    }
    let attempt = Attempt {
        registry,
        instance: &instance,
        data,
        actor,
    };
    let (transition, context) = attempt
        .choose(definition, permitted)?
        .ok_or_else(|| Error::Conflict(format!("conditions for `{event}` are not met")))?;
    check_required(transition, data)?;

    apply(registry, tree, id, transition, context, data, actor)?;
    settle(registry, tree)
}

/// Sends the timeout event of an overdue instance. Does nothing if it is not
/// (or no longer) due, so concurrent timer runs are harmless.
pub fn fire_timeout(
    registry: &Registry,
    tree: &mut Tree,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    let instance = tree.get(id)?.clone();
    if instance.due_at.is_none_or(|due| due > now) {
        return Ok(());
    }
    let definition = machine(registry, &instance.machine)?;
    let timer = Actor {
        name: "timer".to_string(),
        roles: vec![ADMIN.to_string()],
    };
    let nothing = Map::new();
    let attempt = Attempt {
        registry,
        instance: &instance,
        data: &nothing,
        actor: &timer,
    };
    let timeout = definition
        .states
        .get(&instance.state)
        .and_then(|state| state.timeout.as_ref());
    let chosen = match timeout {
        Some(timeout) => attempt.choose(
            definition,
            definition.candidates(&instance.state, &timeout.event),
        )?,
        None => None,
    };
    // The timer is consumed either way, also if no guard holds.
    if let Some(current) = tree.instances.get_mut(&id) {
        current.due_at = None;
        tree.changed.insert(id);
    }
    let Some((transition, context)) = chosen else {
        return Ok(());
    };
    apply(registry, tree, id, transition, context, &nothing, &timer)?;
    settle(registry, tree)
}

fn apply(
    registry: &Registry,
    tree: &mut Tree,
    id: Uuid,
    transition: &Transition,
    mut context: Map<String, Value>,
    data: &Map<String, Value>,
    actor: &Actor,
) -> Result<(), Error> {
    let instance = tree
        .instances
        .get_mut(&id)
        .ok_or_else(|| Error::NotFound(format!("instance {id} not found")))?;
    let definition = machine(registry, &instance.machine)?;
    Attempt {
        registry,
        instance,
        data,
        actor,
    }
    .run_actions(definition, transition, &mut context)?;
    instance.context = context;
    let change = Change {
        to: &transition.to,
        event: &transition.event,
        notify: targets(definition, Some(transition)),
    };
    enter(registry, tree, id, change, data, actor)?;
    if let Some(effect) = &transition.effect {
        let instance = tree.get(id)?;
        let job = EffectJob {
            call: EffectCall {
                id: Uuid::new_v4(),
                effect: effect.call.clone(),
                attempt: 1,
                machine: instance.machine.clone(),
                instance_id: id,
                key: instance.key.clone(),
                state: instance.state.clone(),
                event: transition.event.clone(),
                context: instance.context.clone(),
                data: data.clone(),
                actor: actor.name.clone(),
                with: effect.with.clone(),
            },
            success: effect.success.clone(),
            failure: effect.failure.clone(),
            attempts: effect.attempts,
            entered_version: instance.entered_version,
        };
        tree.effects.push(job);
    }

    // Forwarded events are a consequence of an authorized one: no role check.
    let Some(event) = &transition.children_event else {
        return Ok(());
    };
    let children: Vec<Instance> = tree.children(id).cloned().collect();
    for child in children {
        let definition = machine(registry, &child.machine)?;
        let candidates = definition.candidates(&child.state, event);
        let attempt = Attempt {
            registry,
            instance: &child,
            data,
            actor,
        };
        if let Some((next, context)) = attempt.choose(definition, candidates)? {
            check_required(next, data)?;
            apply(registry, tree, child.id, next, context, data, actor)?;
        }
    }
    Ok(())
}

struct Change<'a> {
    to: &'a str,
    event: &'a str,
    notify: Vec<String>,
}

fn enter(
    registry: &Registry,
    tree: &mut Tree,
    id: Uuid,
    Change { to, event, notify }: Change<'_>,
    data: &Map<String, Value>,
    actor: &Actor,
) -> Result<(), Error> {
    let now = Utc::now();
    let instance = tree
        .instances
        .get_mut(&id)
        .ok_or_else(|| Error::NotFound(format!("instance {id} not found")))?;
    let from = std::mem::replace(&mut instance.state, to.to_string());
    instance.version += 1;
    instance.updated_at = now;
    if from != to {
        instance.entered_version = instance.version;
        instance.due_at = due_at(machine(registry, &instance.machine)?, to, now);
    }
    tree.changed.insert(id);
    tree.history.push(HistoryEntry {
        instance_id: id,
        machine: instance.machine.clone(),
        event: event.to_string(),
        from: Some(from.clone()),
        to: to.to_string(),
        actor: actor.name.clone(),
        data: data.clone(),
        at: now,
        notify,
    });
    if from != to {
        spawn(registry, tree, id, actor)?;
    }
    Ok(())
}

enum Next<'a> {
    Auto(&'a Transition),
    Rollup(String),
}

/// The automatic transition or rollup rule due for the instance, if any.
fn next_step<'a>(
    registry: &'a Registry,
    tree: &Tree,
    id: Uuid,
    system: &Actor,
) -> Result<Option<Next<'a>>, Error> {
    let instance = tree.get(id)?;
    let definition = machine(registry, &instance.machine)?;
    let nothing = Map::new();
    let attempt = Attempt {
        registry,
        instance,
        data: &nothing,
        actor: system,
    };
    let auto = definition
        .transitions
        .iter()
        .filter(|t| t.auto && t.to != instance.state)
        .filter(|t| definition.leaves(t, &instance.state));
    match attempt.choose(definition, auto)? {
        Some((transition, _)) => Ok(Some(Next::Auto(transition))),
        None => Ok(rollup_target(registry, tree, id)?.map(Next::Rollup)),
    }
}

/// Applies automatic transitions and rollup rules until nothing moves, deepest
/// instances first.
fn settle(registry: &Registry, tree: &mut Tree) -> Result<(), Error> {
    let system = Actor {
        name: "system".to_string(),
        roles: vec![ADMIN.to_string()],
    };
    for _ in 0..MAX_ROLLUP_STEPS {
        // Only instances that changed, or whose children did, are re-evaluated.
        let mut dirty: Vec<Uuid> = tree
            .changed
            .iter()
            .flat_map(|id| {
                let parent = tree.instances.get(id).and_then(|i| i.parent_id);
                std::iter::once(*id).chain(parent)
            })
            .collect::<BTreeSet<_>>()
            .into_iter()
            .collect();
        dirty.sort_by_key(|id| std::cmp::Reverse(tree.depth(*id)));

        let mut step = None;
        for id in dirty {
            if let Some(next) = next_step(registry, tree, id, &system)? {
                step = Some((id, next));
                break;
            }
        }
        let data = Map::new();
        match step {
            None => return Ok(()),
            Some((id, Next::Auto(transition))) => {
                let context = tree.get(id)?.context.clone();
                apply(registry, tree, id, transition, context, &data, &system)?;
            }
            Some((id, Next::Rollup(to))) => {
                let definition = machine(registry, &tree.get(id)?.machine)?;
                let change = Change {
                    to: &to,
                    event: "rollup",
                    notify: targets(definition, None),
                };
                enter(registry, tree, id, change, &data, &system)?;
            }
        }
    }
    Err(Error::Conflict(
        "automatic transitions or rollup rules do not settle; check the machine definitions"
            .to_string(),
    ))
}

fn rollup_target(registry: &Registry, tree: &Tree, id: Uuid) -> Result<Option<String>, Error> {
    let instance = tree.get(id)?;
    let definition = machine(registry, &instance.machine)?;
    for rule in &definition.rollup {
        let applies = if rule.from.is_empty() {
            !definition.is_terminal(&instance.state)
        } else {
            rule.from.contains(&instance.state)
        };
        if !applies {
            continue;
        }
        let states: Vec<&String> = tree
            .children(id)
            .filter(|c| rule.children.as_ref().is_none_or(|m| m == &c.machine))
            .map(|c| &c.state)
            .collect();
        let matches = !states.is_empty()
            && (rule.any.is_empty() || states.iter().any(|s| rule.any.contains(s)))
            && (rule.all.is_empty() || states.iter().all(|s| rule.all.contains(s)));
        if matches {
            // The first matching rule decides, also when nothing changes.
            return Ok((rule.to != instance.state).then(|| rule.to.clone()));
        }
    }
    Ok(None)
}
