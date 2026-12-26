//! Extension points: functions that a project registers by name and machine
//! definitions refer to. See `Fsm` for how to register them.
use std::collections::BTreeMap;
use std::fmt;
use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::pin::Pin;
use std::sync::Arc;

use anyhow::{bail, Result};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::auth::{AuthenticatedUser, LoginRequest, BUILT_IN};
use crate::definition::identifier;
use crate::dispatch::OutboxMessage;

/// What a guard or action gets to see. `context` includes the event's inputs.
#[derive(Debug, Clone, Copy)]
pub struct Call<'a> {
    /// Name of the machine.
    pub machine: &'a str,
    /// Instance concerned.
    pub instance_id: Uuid,
    /// Its business key.
    pub key: Option<&'a str>,
    /// The state being left.
    pub state: &'a str,
    /// Event being examined.
    pub event: &'a str,
    /// Data of the instance including the inputs.
    pub context: &'a Map<String, Value>,
    /// Data sent with the event; empty when the UI asks what is possible.
    pub data: &'a Map<String, Value>,
    /// Who sends the event.
    pub actor: &'a str,
    /// Parameters from the definition.
    pub with: &'a Map<String, Value>,
}

/// What an effect gets to see: the instance right after the transition.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EffectCall {
    /// The same for every attempt; pass it on as idempotency key.
    pub id: Uuid,
    /// Name of the effect.
    pub effect: String,
    /// Starts at 1.
    #[serde(default)]
    pub attempt: i32,
    /// Name of the machine.
    pub machine: String,
    /// Instance concerned.
    pub instance_id: Uuid,
    /// Its business key.
    pub key: Option<String>,
    /// State after the transition.
    pub state: String,
    /// Event that started the effect.
    pub event: String,
    /// Data of the instance.
    pub context: Map<String, Value>,
    /// Data sent with the event.
    pub data: Map<String, Value>,
    /// Who sent the event.
    pub actor: String,
    /// Parameters from the definition.
    pub with: Map<String, Value>,
}

/// Result of an effect that worked.
#[derive(Debug, Clone, PartialEq)]
pub enum Outcome {
    /// Sends the `success` event with this data.
    Done(Map<String, Value>),
    /// Accepted, but the result comes later as a normal event via the API.
    Later,
}

impl Outcome {
    /// Success without data.
    pub fn done() -> Self {
        Self::Done(Map::new())
    }
}

impl From<Value> for Outcome {
    /// Anything but an object is wrapped as `{ "result": … }`.
    fn from(value: Value) -> Self {
        match value {
            Value::Object(map) => Self::Done(map),
            Value::Null => Self::done(),
            other => Self::Done(Map::from_iter([("result".to_string(), other)])),
        }
    }
}

/// Why an effect did not work.
#[derive(Debug, Clone, PartialEq)]
pub enum EffectError {
    /// Temporary: try again later, up to `attempts` times.
    Retry(String),
    /// Final: send the `failure` event now.
    Fail(String),
}

/// Unknown errors are considered temporary, so `?` works in effects.
impl From<anyhow::Error> for EffectError {
    fn from(error: anyhow::Error) -> Self {
        Self::Retry(format!("{error:#}"))
    }
}

/// What an effect returns.
pub type EffectResult = Result<Outcome, EffectError>;

type Boxed<T> = Pin<Box<dyn Future<Output = T> + Send>>;
type Guard = Arc<dyn Fn(&Call) -> Result<bool, String> + Send + Sync>;
type Action = Arc<dyn Fn(&Call) -> Result<Map<String, Value>, String> + Send + Sync>;
type FieldCheck = Arc<dyn Fn(&Value) -> Result<(), String> + Send + Sync>;
type Effect = Arc<dyn Fn(EffectCall) -> Boxed<EffectResult> + Send + Sync>;
pub(crate) type Target = Arc<dyn Fn(OutboxMessage) -> Boxed<Result<()>> + Send + Sync>;
pub(crate) type Login =
    Arc<dyn Fn(LoginRequest) -> Boxed<Result<Option<AuthenticatedUser>>> + Send + Sync>;

/// All registered functions by name.
#[derive(Clone, Default)]
pub struct Extensions {
    guards: BTreeMap<String, Guard>,
    actions: BTreeMap<String, Action>,
    field_checks: BTreeMap<String, FieldCheck>,
    effects: BTreeMap<String, Effect>,
    targets: BTreeMap<String, Target>,
    logins: BTreeMap<String, Login>,
}

impl fmt::Debug for Extensions {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Extensions")
            .field("guards", &self.guards.keys())
            .field("actions", &self.actions.keys())
            .field("field_checks", &self.field_checks.keys())
            .field("effects", &self.effects.keys())
            .field("targets", &self.targets.keys())
            .field("logins", &self.logins.keys())
            .finish()
    }
}

fn insert<T>(map: &mut BTreeMap<String, T>, kind: &str, name: &str, value: T) -> Result<()> {
    identifier(name)?;
    if map.insert(name.to_string(), value).is_some() {
        bail!("{kind} `{name}` is registered twice");
    }
    Ok(())
}

fn known<T>(map: &BTreeMap<String, T>, kind: &str, name: &str) -> Result<()> {
    if map.contains_key(name) {
        return Ok(());
    }
    let names: Vec<&str> = map.keys().map(String::as_str).collect();
    let names = if names.is_empty() {
        "none".to_string()
    } else {
        names.join(", ")
    };
    bail!("{kind} `{name}` is not registered (registered: {names})")
}

/// A bug in an extension must not take the server down.
fn shielded<T>(name: &str, run: impl FnOnce() -> Result<T, String>) -> Result<T, String> {
    catch_unwind(AssertUnwindSafe(run)).unwrap_or_else(|_| {
        tracing::error!(name, "extension panicked");
        Err(format!("`{name}` failed unexpectedly"))
    })
}

impl Extensions {
    /// See `Fsm::guard`.
    pub fn add_guard<F>(&mut self, name: &str, guard: F) -> Result<()>
    where
        F: Fn(&Call) -> Result<bool, String> + Send + Sync + 'static,
    {
        insert(&mut self.guards, "guard", name, Arc::new(guard))
    }

    /// See `Fsm::action`.
    pub fn add_action<F>(&mut self, name: &str, action: F) -> Result<()>
    where
        F: Fn(&Call) -> Result<Map<String, Value>, String> + Send + Sync + 'static,
    {
        insert(&mut self.actions, "action", name, Arc::new(action))
    }

    /// See `Fsm::field_check`.
    pub fn add_field_check<F>(&mut self, name: &str, check: F) -> Result<()>
    where
        F: Fn(&Value) -> Result<(), String> + Send + Sync + 'static,
    {
        insert(&mut self.field_checks, "field check", name, Arc::new(check))
    }

    /// See `Fsm::effect`.
    pub fn add_effect<F, Fut>(&mut self, name: &str, effect: F) -> Result<()>
    where
        F: Fn(EffectCall) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = EffectResult> + Send + 'static,
    {
        let effect: Effect = Arc::new(move |call| Box::pin(effect(call)));
        insert(&mut self.effects, "effect", name, effect)
    }

    /// See `Fsm::target`.
    pub fn add_target<F, Fut>(&mut self, name: &str, target: F) -> Result<()>
    where
        F: Fn(OutboxMessage) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        let target: Target = Arc::new(move |message| Box::pin(target(message)));
        insert(&mut self.targets, "target", name, target)
    }

    /// See `Fsm::login`.
    pub fn add_login<F, Fut>(&mut self, name: &str, login: F) -> Result<()>
    where
        F: Fn(LoginRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<AuthenticatedUser>>> + Send + 'static,
    {
        if BUILT_IN.contains(&name.to_ascii_lowercase().as_str()) {
            bail!("login `{name}` has the name of a built-in auth mode");
        }
        let login: Login = Arc::new(move |request| Box::pin(login(request)));
        insert(&mut self.logins, "login", name, login)
    }

    pub(crate) fn login(&self, name: &str) -> Option<Login> {
        self.logins.get(name).cloned()
    }

    pub(crate) fn targets(&self) -> &BTreeMap<String, Target> {
        &self.targets
    }

    pub(crate) fn know_guard(&self, name: &str) -> Result<()> {
        known(&self.guards, "guard", name)
    }

    pub(crate) fn know_action(&self, name: &str) -> Result<()> {
        known(&self.actions, "action", name)
    }

    pub(crate) fn know_field_check(&self, name: &str) -> Result<()> {
        known(&self.field_checks, "field check", name)
    }

    pub(crate) fn know_effect(&self, name: &str) -> Result<()> {
        known(&self.effects, "effect", name)
    }

    pub(crate) fn guard(&self, name: &str, call: &Call) -> Result<bool, String> {
        let guard = self.guards.get(name).ok_or("unknown guard")?;
        shielded(name, || guard(call))
    }

    pub(crate) fn action(&self, name: &str, call: &Call) -> Result<Map<String, Value>, String> {
        let action = self.actions.get(name).ok_or("unknown action")?;
        shielded(name, || action(call))
    }

    pub(crate) fn field_check(&self, name: &str, value: &Value) -> Result<(), String> {
        let check = self.field_checks.get(name).ok_or("unknown field check")?;
        shielded(name, || check(value))
    }

    pub(crate) fn effect(&self, name: &str) -> Option<Effect> {
        self.effects.get(name).cloned()
    }
}
