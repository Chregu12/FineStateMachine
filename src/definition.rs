//! Machine definitions loaded from YAML and validated as a whole at startup.
use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use anyhow::{bail, Context, Result};
use indexmap::IndexMap;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::engine::{NewInstance, ADMIN};
use crate::extension::Extensions;

/// One workflow, the content of a file in the machines directory.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Machine {
    /// Name, used in URLs, event types and other definitions.
    pub machine: String,
    /// Name for people; default: `machine`.
    #[serde(default)]
    pub title: Option<String>,
    /// State of a new instance.
    pub initial: String,
    /// Roles allowed to create instances. `admin` may always.
    #[serde(default = "integrator")]
    pub create_roles: Vec<String>,
    /// Schema of the instance context.
    #[serde(default)]
    pub fields: IndexMap<String, Field>,
    /// All states by name.
    pub states: IndexMap<String, State>,
    /// What can happen. For the same `event` and `from` the first permitted
    /// transition whose `when` holds is taken.
    #[serde(default)]
    pub transitions: Vec<Transition>,
    /// Old state name → new one. Applied to stored instances at startup.
    #[serde(default)]
    pub renamed_states: IndexMap<String, String>,
    /// Derives this machine's state from its children. First match wins.
    #[serde(default)]
    pub rollup: Vec<Rollup>,
    /// String field holding a business key, unique per machine and immutable.
    #[serde(default)]
    pub key: Option<String>,
    /// Outbox targets for changes of this machine; default: `[default]`.
    #[serde(default)]
    pub notify: Option<Vec<String>>,
    /// Scenarios checked by the `validate` command.
    #[serde(default, skip_serializing)]
    pub tests: Vec<Scenario>,
}

/// An example run of a machine with the expected results.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Scenario {
    /// What the test shows; printed if it fails.
    pub name: String,
    /// Data of the new instance.
    #[serde(default)]
    pub context: serde_json::Map<String, Value>,
    /// Children created with it.
    #[serde(default)]
    pub children: Vec<NewInstance>,
    /// Run in order; the first difference fails the test.
    pub steps: Vec<Step>,
}

/// Sends an event (or lets the timeout pass) and checks the result. Without
/// either it only checks.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Step {
    /// Descendant to address, `task` or `task#2`; default: the root.
    #[serde(default)]
    pub at: Option<String>,
    /// Event to send.
    #[serde(default)]
    pub event: Option<String>,
    /// Let the state's timeout pass instead of sending an event.
    #[serde(default)]
    pub timeout: bool,
    /// Data sent with the event.
    #[serde(default)]
    pub data: serde_json::Map<String, Value>,
    /// Role(s) of the sender.
    #[serde(default = "admin", rename = "as")]
    pub roles: Names,
    /// Expected state afterwards.
    #[serde(default)]
    pub expect: Option<String>,
    /// Expected context values; `null` means the field is absent.
    #[serde(default)]
    pub expect_context: serde_json::Map<String, Value>,
    /// The event must be refused like this; the state then stays.
    #[serde(default)]
    pub error: Option<ErrorKind>,
    /// Effect the step must have triggered. Tests never run effects; send
    /// their result as the next event.
    #[serde(default)]
    pub expect_effect: Option<String>,
}

/// Why an event is refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum ErrorKind {
    /// The role may not send the event (HTTP 403).
    Forbidden,
    /// Not possible in this state, or no condition holds (HTTP 409).
    Conflict,
    /// Data is missing or wrong (HTTP 422).
    Invalid,
}

fn admin() -> Names {
    Names(vec![ADMIN.to_string()])
}

impl Machine {
    /// Title, or the name if there is none.
    pub fn title(&self) -> &str {
        self.title.as_deref().unwrap_or(&self.machine)
    }

    /// Whether the state is final.
    pub fn is_terminal(&self, state: &str) -> bool {
        self.states.get(state).is_some_and(|state| state.terminal)
    }

    /// Transitions for `event` leaving `state`, in file order.
    pub fn candidates<'a>(
        &'a self,
        state: &'a str,
        event: &'a str,
    ) -> impl Iterator<Item = &'a Transition> {
        self.transitions
            .iter()
            .filter(move |t| t.event == event && self.leaves(t, state))
    }

    /// Whether the transition can start in `state`, considering `*`.
    pub fn leaves(&self, transition: &Transition, state: &str) -> bool {
        transition
            .from
            .0
            .iter()
            .any(|from| from == state || (from == "*" && !self.is_terminal(state)))
    }
}

/// Type of a context field.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum FieldType {
    /// Text; `min` and `max` count characters.
    String,
    /// Whole number.
    Integer,
    /// Any number.
    Number,
    /// `true` or `false`.
    Boolean,
    /// JSON object, not checked further.
    Object,
    /// JSON array; `min` and `max` count entries.
    Array,
}

/// One entry of the context.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Field {
    /// Type of the value.
    #[serde(rename = "type")]
    pub kind: FieldType,
    /// Must be given when creating an instance.
    #[serde(default)]
    pub required: bool,
    /// Written by transitions and `spawn` only, never by whoever creates the
    /// instance.
    #[serde(default)]
    pub internal: bool,
    /// Bounds the value of numbers and the length of strings and arrays.
    #[serde(default)]
    pub min: Option<f64>,
    /// Upper bound, see `min`.
    #[serde(default)]
    pub max: Option<f64>,
    /// The only values allowed.
    #[serde(default)]
    pub one_of: Vec<Value>,
    /// Registered field check that must accept the value as well.
    #[serde(default)]
    pub check: Option<String>,
}

impl Field {
    /// Checks type, bounds and `one_of`; registered checks run in the engine.
    pub fn check(&self, name: &str, value: &Value) -> Result<(), String> {
        let size = match (self.kind, value) {
            (FieldType::String, Value::String(text)) => Some(text.chars().count() as f64),
            (FieldType::Integer, Value::Number(n)) if n.is_i64() || n.is_u64() => n.as_f64(),
            (FieldType::Number, Value::Number(n)) => n.as_f64(),
            (FieldType::Boolean, Value::Bool(_)) => None,
            (FieldType::Object, Value::Object(_)) => None,
            (FieldType::Array, Value::Array(items)) => Some(items.len() as f64),
            _ => return Err(format!("`{name}` must be of type {:?}", self.kind).to_lowercase()),
        };
        if let Some(size) = size {
            if self.min.is_some_and(|min| size < min) || self.max.is_some_and(|max| size > max) {
                return Err(format!("`{name}` is out of range"));
            }
        }
        if !self.one_of.is_empty() && !self.one_of.contains(value) {
            return Err(format!("`{name}` is not one of the allowed values"));
        }
        Ok(())
    }
}

/// Color of a state in the UI; has no other effect.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Tone {
    /// Green.
    Good,
    /// Yellow.
    Warn,
    /// Red.
    Bad,
}

/// A state and what happens on entering it.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct State {
    /// Final: no event leaves this state.
    #[serde(default)]
    pub terminal: bool,
    /// Color in the UI.
    #[serde(default)]
    pub tone: Option<Tone>,
    /// Event sent automatically if the state is not left in time.
    #[serde(default)]
    pub timeout: Option<Timeout>,
    /// Child instances created when this state is entered.
    #[serde(default)]
    pub spawn: Vec<Spawn>,
}

/// Limits the time in a state.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Timeout {
    /// A number with unit: `45s`, `30m`, `12h`, `3d`.
    pub after: String,
    /// Sent by the server as `timer`; needs a transition from this state.
    pub event: String,
}

impl Timeout {
    /// The parsed `after`, or `None` if it is not valid.
    pub fn duration(&self) -> Option<chrono::Duration> {
        parse_duration(&self.after)
    }
}

/// Parses `45s`, `30m`, `12h` or `3d`.
pub fn parse_duration(text: &str) -> Option<chrono::Duration> {
    let split = text.len().checked_sub(1)?;
    let (number, unit) = text.split_at_checked(split)?;
    let seconds = match unit {
        "s" => 1,
        "m" => 60,
        "h" => 3_600,
        "d" => 86_400,
        _ => return None,
    };
    let number: i64 = number.parse().ok().filter(|n| *n > 0)?;
    // Ten years is plenty and keeps date arithmetic in range.
    let total = number.checked_mul(seconds).filter(|s| *s <= 315_360_000)?;
    chrono::Duration::try_seconds(total)
}

/// A child created automatically.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Spawn {
    /// Machine of the child.
    pub machine: String,
    /// Fixed context values of the child.
    #[serde(default)]
    pub context: serde_json::Map<String, Value>,
    /// Context fields copied from the parent.
    #[serde(default)]
    pub copy: Vec<String>,
}

/// A single name or a list of names.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(from = "OneOrMany")]
pub struct Names(pub Vec<String>);

#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
enum OneOrMany {
    One(String),
    Many(Vec<String>),
}

impl From<OneOrMany> for Names {
    fn from(value: OneOrMany) -> Self {
        match value {
            OneOrMany::One(name) => Self(vec![name]),
            OneOrMany::Many(names) => Self(names),
        }
    }
}

/// An event that leads from one state to another.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Transition {
    /// Name of the event, used in the URL.
    pub event: String,
    /// State names; `*` means every non-terminal state.
    pub from: Names,
    /// State afterwards.
    pub to: String,
    /// Roles allowed to send the event. `admin` may always.
    #[serde(default = "operator")]
    pub roles: Vec<String>,
    /// Event data keys that must be present and not empty.
    #[serde(default)]
    pub require: Vec<String>,
    /// Fields that may be written to the context from the event data.
    #[serde(default)]
    pub inputs: Vec<String>,
    /// Guard: all conditions must hold for the context including `inputs`.
    #[serde(default)]
    pub when: Vec<Condition>,
    /// Taken by the system as soon as the guard holds.
    #[serde(default)]
    pub auto: bool,
    /// Context values written by the transition: literals, `null` to remove,
    /// or `$now`, `$actor`, `$data.<key>`, `$context.<field>`.
    #[serde(default)]
    pub set: IndexMap<String, Value>,
    /// Numbers added to context fields; a missing field counts as 0.
    #[serde(default)]
    pub increment: IndexMap<String, serde_json::Number>,
    /// Registered actions that compute context values, after `set` and
    /// `increment`.
    #[serde(default)]
    pub run: Vec<FunctionCall>,
    /// Work outside this server, started once the transition is stored.
    #[serde(default)]
    pub effect: Option<EffectSpec>,
    /// Outbox targets for this change; overrides the machine's `notify`.
    #[serde(default)]
    pub notify: Option<Vec<String>>,
    /// Event forwarded to every child that accepts it in its current state.
    #[serde(default)]
    pub children_event: Option<String>,
}

/// A registered function: its name, or `{ call, with }` to pass parameters.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(from = "NameOrCall")]
pub struct FunctionCall {
    /// Registered name.
    pub call: String,
    /// Parameters, available as `call.with`.
    pub with: serde_json::Map<String, Value>,
}

#[derive(Deserialize, JsonSchema)]
#[serde(untagged)]
enum NameOrCall {
    Name(String),
    Call {
        call: String,
        #[serde(default)]
        with: serde_json::Map<String, Value>,
    },
}

impl From<NameOrCall> for FunctionCall {
    fn from(value: NameOrCall) -> Self {
        match value {
            NameOrCall::Name(call) => Self {
                call,
                with: Default::default(),
            },
            NameOrCall::Call { call, with } => Self { call, with },
        }
    }
}

/// Calls another system after the transition was stored.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct EffectSpec {
    /// Name of a registered or configured effect.
    pub call: String,
    /// Parameters, available as `call.with`.
    #[serde(default)]
    pub with: serde_json::Map<String, Value>,
    /// Event sent with the result; it must leave the target state.
    #[serde(default)]
    pub success: Option<String>,
    /// Event sent with `reason` when the effect finally failed.
    #[serde(default)]
    pub failure: Option<String>,
    /// Attempts before giving up.
    #[serde(default = "ten")]
    pub attempts: i32,
}

fn ten() -> i32 {
    10
}

/// Comparison in a condition. `gt` and the like compare numbers, or strings
/// such as timestamps; anything else does not hold.
#[derive(Debug, Clone, Copy, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Op {
    /// Equal.
    Eq,
    /// Not equal; also true if the field is absent.
    Ne,
    /// Greater than.
    Gt,
    /// Greater than or equal.
    Gte,
    /// Less than.
    Lt,
    /// Less than or equal.
    Lte,
    /// The value is a list and contains the field.
    In,
    /// The value is a list and does not contain the field.
    NotIn,
    /// The field, a list or a string, contains the value.
    Contains,
    /// The field is set.
    Exists,
    /// The field is not set.
    Missing,
}

/// The source of a `set` value.
pub enum SetValue<'a> {
    /// The value as written; `null` removes the field.
    Literal(&'a Value),
    /// `$now`: time in UTC, RFC 3339.
    Now,
    /// `$actor`: who sent the event.
    Actor,
    /// `$data.<key>`: from the event.
    Data(&'a str),
    /// `$context.<field>`: another field before the transition.
    Context(&'a str),
}

impl<'a> SetValue<'a> {
    /// Recognizes the `$` variables.
    pub fn parse(value: &'a Value) -> Result<Self> {
        let Some(name) = value.as_str().and_then(|text| text.strip_prefix('$')) else {
            return Ok(Self::Literal(value));
        };
        Ok(match (name, name.split_once('.')) {
            ("now", _) => Self::Now,
            ("actor", _) => Self::Actor,
            (_, Some(("data", key))) => Self::Data(key),
            (_, Some(("context", field))) => Self::Context(field),
            _ => bail!("unknown variable `${name}`"),
        })
    }
}

/// Either a comparison (`field`, `op`, `value`), a registered guard (`call`,
/// `with`) or one of `any`, `all`, `not`.
#[derive(Debug, Clone, Default, Serialize, Deserialize, JsonSchema)]
#[serde(default, deny_unknown_fields)]
pub struct Condition {
    /// Context field to look at.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub field: Option<String>,
    /// How to compare; needs `field`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub op: Option<Op>,
    /// What to compare with.
    #[serde(skip_serializing_if = "Value::is_null")]
    pub value: Value,
    /// Compare with another context field instead of `value`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub value_field: Option<String>,
    /// At least one of these holds.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub any: Vec<Condition>,
    /// All of these hold.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub all: Vec<Condition>,
    /// This does not hold.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub not: Option<Box<Condition>>,
    /// Name of a registered guard.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub call: Option<String>,
    /// Parameters for `call`.
    #[serde(skip_serializing_if = "serde_json::Map::is_empty")]
    pub with: serde_json::Map<String, Value>,
}

/// Evaluates a registered guard by name and parameters.
pub type GuardCaller<'a> =
    &'a dyn Fn(&str, &serde_json::Map<String, Value>) -> Result<bool, String>;

/// Equality in which `8` and `8.0` are the same.
pub fn same(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Number(x), Value::Number(y)) => x == y || x.as_f64() == y.as_f64(),
        _ => a == b,
    }
}

/// Orders numbers, and strings such as timestamps; anything else is unordered.
fn order(a: &Value, b: &Value) -> Option<std::cmp::Ordering> {
    match (a, b) {
        (Value::String(a), Value::String(b)) => Some(a.cmp(b)),
        _ => a.as_f64()?.partial_cmp(&b.as_f64()?),
    }
}

/// Whether every condition holds; errors come from registered guards.
pub fn all_hold(
    conditions: &[Condition],
    context: &serde_json::Map<String, Value>,
    guard: GuardCaller,
) -> Result<bool, String> {
    for condition in conditions {
        if !condition.holds(context, guard)? {
            return Ok(false);
        }
    }
    Ok(true)
}

impl Condition {
    /// Evaluates the condition for a context.
    pub fn holds(
        &self,
        context: &serde_json::Map<String, Value>,
        guard: GuardCaller,
    ) -> Result<bool, String> {
        if let Some(call) = &self.call {
            return guard(call, &self.with);
        }
        if let Some(not) = &self.not {
            return Ok(!not.holds(context, guard)?);
        }
        if !self.any.is_empty() {
            for condition in &self.any {
                if condition.holds(context, guard)? {
                    return Ok(true);
                }
            }
            return Ok(false);
        }
        if !self.all.is_empty() {
            return all_hold(&self.all, context, guard);
        }
        let (Some(field), Some(op)) = (&self.field, self.op) else {
            return Ok(false);
        };
        let get = |name: &String| context.get(name).unwrap_or(&Value::Null);
        let actual = get(field);
        let wanted = self.value_field.as_ref().map_or(&self.value, get);
        let listed = || {
            wanted
                .as_array()
                .is_some_and(|list| list.iter().any(|item| same(item, actual)))
        };
        Ok(match op {
            Op::Exists => !actual.is_null(),
            Op::Missing => actual.is_null(),
            Op::Eq => same(actual, wanted),
            Op::Ne => !same(actual, wanted),
            Op::Gt => order(actual, wanted).is_some_and(|o| o.is_gt()),
            Op::Gte => order(actual, wanted).is_some_and(|o| o.is_ge()),
            Op::Lt => order(actual, wanted).is_some_and(|o| o.is_lt()),
            Op::Lte => order(actual, wanted).is_some_and(|o| o.is_le()),
            Op::In => listed(),
            Op::NotIn => !listed(),
            Op::Contains => match (actual, wanted) {
                (Value::Array(items), _) => items.iter().any(|item| same(item, wanted)),
                (Value::String(text), Value::String(part)) => text.contains(part.as_str()),
                _ => false,
            },
        })
    }

    /// All registered guards the condition calls.
    pub fn calls(&self) -> Vec<&str> {
        let nested = self.any.iter().chain(&self.all).chain(self.not.as_deref());
        self.call
            .as_deref()
            .into_iter()
            .chain(nested.flat_map(Condition::calls))
            .collect()
    }

    /// All context fields the condition looks at.
    pub fn fields(&self) -> Vec<&str> {
        let own = self.field.iter().chain(&self.value_field);
        let nested = self.any.iter().chain(&self.all).chain(self.not.as_deref());
        own.map(String::as_str)
            .chain(nested.flat_map(Condition::fields))
            .collect()
    }

    fn validate(&self) -> Result<()> {
        let forms = [
            self.field.is_some(),
            !self.any.is_empty(),
            !self.all.is_empty(),
            self.not.is_some(),
            self.call.is_some(),
        ];
        if forms.iter().filter(|used| **used).count() != 1 {
            bail!("a condition needs exactly one of `field`, `call`, `any`, `all`, `not`");
        }
        if self.call.is_none() && !self.with.is_empty() {
            bail!("`with` needs a `call`");
        }
        if self.field.is_none() {
            if self.op.is_some() || !self.value.is_null() || self.value_field.is_some() {
                bail!("`op`, `value` and `value_field` need a `field`");
            }
            return self
                .any
                .iter()
                .chain(&self.all)
                .chain(self.not.as_deref())
                .try_for_each(Condition::validate);
        }
        let Some(op) = self.op else {
            bail!("a condition on a field needs `op`");
        };
        if self.value_field.is_some() {
            if !self.value.is_null() {
                bail!("use either `value` or `value_field`");
            }
            return Ok(());
        }
        let fits = match op {
            Op::Gt | Op::Gte | Op::Lt | Op::Lte => self.value.is_number() || self.value.is_string(),
            Op::In | Op::NotIn => self.value.is_array(),
            Op::Contains => !self.value.is_null(),
            Op::Eq | Op::Ne | Op::Exists | Op::Missing => true,
        };
        if !fits {
            bail!("`value` does not fit the operator {op:?}");
        }
        Ok(())
    }
}

/// Moves an instance according to the states of its children.
#[derive(Debug, Clone, Serialize, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub struct Rollup {
    /// State to take over.
    pub to: String,
    /// Own states the rule applies to; empty means every non-terminal state.
    #[serde(default)]
    pub from: Vec<String>,
    /// Only consider children of this machine.
    #[serde(default)]
    pub children: Option<String>,
    /// At least one child is in one of these states.
    #[serde(default)]
    pub any: Vec<String>,
    /// Every child is in one of these states.
    #[serde(default)]
    pub all: Vec<String>,
}

fn integrator() -> Vec<String> {
    vec!["integrator".to_string()]
}

fn operator() -> Vec<String> {
    vec!["operator".to_string()]
}

/// All machines known to the server, by name.
#[derive(Debug, Clone, Default)]
pub struct Registry {
    machines: BTreeMap<String, Machine>,
    extensions: Extensions,
}

impl Registry {
    /// Loads all definitions of a directory that need no extensions.
    pub fn load_dir(dir: &Path) -> Result<Self> {
        Self::load_dir_with(dir, Extensions::default())
    }

    /// Loads every `*.yaml`, `*.yml` and `*.json` file of a directory.
    pub fn load_dir_with(dir: &Path, extensions: Extensions) -> Result<Self> {
        let mut paths = Vec::new();
        let entries = std::fs::read_dir(dir)
            .with_context(|| format!("cannot read machine directory {}", dir.display()))?;
        for entry in entries {
            let path = entry?.path();
            if matches!(
                path.extension().and_then(|e| e.to_str()),
                Some("yaml" | "yml" | "json")
            ) {
                paths.push(path);
            }
        }
        paths.sort();

        let mut machines = Vec::new();
        for path in paths {
            let text = std::fs::read_to_string(&path)
                .with_context(|| format!("cannot read {}", path.display()))?;
            let machine = if path.extension().is_some_and(|e| e == "json") {
                serde_json::from_str(&text).context("invalid machine definition")
            } else {
                Self::parse(&text)
            };
            machines.push(machine.with_context(|| format!("in {}", path.display()))?);
        }
        if machines.is_empty() {
            bail!("no machine definitions found in {}", dir.display());
        }
        Self::with_extensions(machines, extensions)
    }

    /// Reads one definition; `new` checks it.
    pub fn parse(yaml: &str) -> Result<Machine> {
        serde_saphyr::from_str(yaml).context("invalid machine definition")
    }

    /// JSON Schema of a definition file, for completion in editors.
    pub fn json_schema() -> String {
        let schema = schemars::schema_for!(Machine);
        format!("{:#}\n", schema.as_value())
    }

    /// Checks definitions that need no extensions.
    pub fn new(list: impl IntoIterator<Item = Machine>) -> Result<Self> {
        Self::with_extensions(list, Extensions::default())
    }

    /// Checks the definitions together with the registered functions.
    pub fn with_extensions(
        list: impl IntoIterator<Item = Machine>,
        extensions: Extensions,
    ) -> Result<Self> {
        let mut machines = BTreeMap::new();
        for machine in list {
            let name = machine.machine.clone();
            if machines.insert(name.clone(), machine).is_some() {
                bail!("machine `{name}` is defined twice");
            }
        }
        let registry = Self {
            machines,
            extensions,
        };
        registry.validate()?;
        Ok(registry)
    }

    /// The registered functions.
    pub fn extensions(&self) -> &Extensions {
        &self.extensions
    }

    /// The machine with this name.
    pub fn get(&self, name: &str) -> Option<&Machine> {
        self.machines.get(name)
    }

    /// Mermaid state diagram, e.g. for documentation and reviews.
    pub fn mermaid(&self, name: &str) -> Option<String> {
        let machine = self.get(name)?;
        // Mermaid ids may not contain `-`; the label keeps the real name.
        let id = |state: &str| format!("s_{}", state.replace('-', "__"));
        let mut lines = vec!["stateDiagram-v2".to_string()];
        for state in machine.states.keys() {
            lines.push(format!("    state \"{state}\" as {}", id(state)));
        }
        lines.push(format!("    [*] --> {}", id(&machine.initial)));
        for (from, state) in &machine.states {
            for t in machine
                .transitions
                .iter()
                .filter(|t| machine.leaves(t, from))
            {
                let timer = state
                    .timeout
                    .as_ref()
                    .filter(|timeout| timeout.event == t.event)
                    .map(|timeout| format!(" (after {})", timeout.after))
                    .unwrap_or_else(|| if t.auto { " (auto)" } else { "" }.to_string());
                let effect = t.effect.as_ref().map(|e| format!(" / {}", e.call));
                lines.push(format!(
                    "    {} --> {} : {}{timer}{}",
                    id(from),
                    id(&t.to),
                    t.event,
                    effect.unwrap_or_default()
                ));
            }
            if state.terminal {
                lines.push(format!("    {} --> [*]", id(from)));
            }
        }
        for rule in &machine.rollup {
            lines.push(format!(
                "    note right of {} : reached by rollup",
                id(&rule.to)
            ));
        }
        lines.dedup();
        Some(lines.join("\n") + "\n")
    }

    /// All machines by name.
    pub fn iter(&self) -> impl Iterator<Item = &Machine> {
        self.machines.values()
    }

    /// Fails if a definition notifies a target that is not configured.
    pub fn check_targets(&self, known: &BTreeSet<String>) -> Result<()> {
        for machine in self.iter() {
            let all = machine.transitions.iter().map(|t| &t.notify);
            for target in all.chain([&machine.notify]).flatten().flatten() {
                if !known.contains(target) {
                    bail!(
                        "machine `{}` notifies unknown target `{target}` (see outbox.targets)",
                        machine.machine
                    );
                }
            }
        }
        Ok(())
    }

    fn validate(&self) -> Result<()> {
        for machine in self.machines.values() {
            self.validate_machine(machine)
                .with_context(|| format!("machine `{}`", machine.machine))?;
        }
        for name in self.machines.keys() {
            self.check_spawn_cycle(name, &mut BTreeSet::new())?;
        }
        Ok(())
    }

    fn check_spawn_cycle<'a>(&'a self, name: &'a str, path: &mut BTreeSet<&'a str>) -> Result<()> {
        if !path.insert(name) {
            bail!("machine `{name}` spawns itself, directly or indirectly");
        }
        let spawns = self.machines[name].states.values().flat_map(|s| &s.spawn);
        for spawn in spawns {
            self.check_spawn_cycle(&spawn.machine, path)?;
        }
        path.remove(name);
        Ok(())
    }

    fn validate_machine(&self, machine: &Machine) -> Result<()> {
        identifier(&machine.machine)?;
        if machine.states.is_empty() {
            bail!("needs at least one state");
        }
        for (name, state) in &machine.states {
            identifier(name)?;
            for spawn in &state.spawn {
                let child = self
                    .machines
                    .get(&spawn.machine)
                    .with_context(|| format!("spawns unknown machine `{}`", spawn.machine))?;
                for field in spawn.copy.iter().chain(spawn.context.keys()) {
                    if !child.fields.contains_key(field) {
                        bail!("spawns `{}` with unknown field `{field}`", spawn.machine);
                    }
                }
                for field in &spawn.copy {
                    if !machine.fields.contains_key(field) {
                        bail!("copies unknown field `{field}`");
                    }
                }
            }
        }
        for (name, field) in &machine.fields {
            identifier(name)?;
            if let Some(check) = &field.check {
                self.extensions
                    .know_field_check(check)
                    .with_context(|| format!("field `{name}`"))?;
            }
            if field.internal && (field.required || machine.key.as_ref() == Some(name)) {
                bail!("field `{name}` cannot be internal and required, or the key");
            }
        }
        for (name, state) in &machine.states {
            let Some(timeout) = &state.timeout else {
                continue;
            };
            if timeout.duration().is_none() {
                bail!("state `{name}`: invalid duration `{}`", timeout.after);
            }
            if machine.candidates(name, &timeout.event).next().is_none() {
                bail!(
                    "state `{name}`: no transition for timeout event `{}`",
                    timeout.event
                );
            }
        }
        for (old, new) in &machine.renamed_states {
            if machine.states.contains_key(old) || !machine.states.contains_key(new) {
                bail!("renamed_states: `{old}` must be gone and `{new}` must exist");
            }
        }

        if let Some(key) = &machine.key {
            let field = machine
                .fields
                .get(key)
                .with_context(|| format!("key: unknown field `{key}`"))?;
            if field.kind != FieldType::String {
                bail!("key: field `{key}` must be a string");
            }
            let writes = |t: &Transition| {
                t.inputs.contains(key) || t.set.contains_key(key) || t.increment.contains_key(key)
            };
            if let Some(t) = machine.transitions.iter().find(|t| writes(t)) {
                bail!("transition `{}` must not change the key `{key}`", t.event);
            }
        }

        let state = |name: &str| {
            if machine.states.contains_key(name) {
                Ok(())
            } else {
                Err(anyhow::anyhow!("unknown state `{name}`"))
            }
        };
        state(&machine.initial)?;

        for t in &machine.transitions {
            identifier(&t.event)?;
            let context = || format!("transition `{}`", t.event);
            state(&t.to).with_context(context)?;
            if t.from.0.is_empty() {
                bail!("transition `{}` has no source state", t.event);
            }
            for from in t.from.0.iter().filter(|from| *from != "*") {
                state(from).with_context(context)?;
                if machine.is_terminal(from) {
                    bail!("transition `{}` leaves terminal state `{from}`", t.event);
                }
            }
            let used = t.when.iter().flat_map(Condition::fields);
            for field in t.inputs.iter().map(String::as_str).chain(used) {
                if !machine.fields.contains_key(field) {
                    bail!("transition `{}` uses unknown field `{field}`", t.event);
                }
            }
            for condition in &t.when {
                condition.validate().with_context(context)?;
            }
            if t.auto {
                if !t.require.is_empty() || !t.inputs.is_empty() {
                    bail!(
                        "automatic transition `{}` cannot have `require` or `inputs`",
                        t.event
                    );
                }
                if t.from.0.contains(&t.to) {
                    bail!("automatic transition `{}` leads to itself", t.event);
                }
            }
            validate_actions(machine, t).with_context(context)?;
            self.validate_calls(machine, t).with_context(context)?;
        }

        for rule in &machine.rollup {
            state(&rule.to).context("rollup")?;
            for from in &rule.from {
                state(from).context("rollup")?;
            }
            if rule.any.is_empty() && rule.all.is_empty() {
                bail!("rollup to `{}` needs `any` or `all`", rule.to);
            }
            let children: Vec<&Machine> = match &rule.children {
                Some(name) => vec![self
                    .machines
                    .get(name)
                    .with_context(|| format!("rollup over unknown machine `{name}`"))?],
                None => self.machines.values().collect(),
            };
            for wanted in rule.any.iter().chain(&rule.all) {
                if !children.iter().any(|c| c.states.contains_key(wanted)) {
                    bail!("rollup refers to child state `{wanted}` which no child machine has");
                }
            }
        }

        self.check_reachable(machine)
    }

    fn validate_calls(&self, machine: &Machine, t: &Transition) -> Result<()> {
        for guard in t.when.iter().flat_map(Condition::calls) {
            self.extensions.know_guard(guard)?;
        }
        for action in &t.run {
            self.extensions.know_action(&action.call)?;
        }
        let Some(effect) = &t.effect else {
            return Ok(());
        };
        self.extensions.know_effect(&effect.call)?;
        if !(1..=100).contains(&effect.attempts) {
            bail!("effect: `attempts` must be between 1 and 100");
        }
        for event in effect.success.iter().chain(&effect.failure) {
            if machine.candidates(&t.to, event).next().is_none() {
                bail!(
                    "effect: state `{}` has no transition for the result `{event}`",
                    t.to
                );
            }
        }
        Ok(())
    }

    /// Every state must be reachable, which catches most typos in workflows.
    fn check_reachable(&self, machine: &Machine) -> Result<()> {
        let mut seen = BTreeSet::from([machine.initial.as_str()]);
        loop {
            let before = seen.len();
            for t in &machine.transitions {
                if seen.iter().any(|state| machine.leaves(t, state)) {
                    seen.insert(&t.to);
                }
            }
            for rule in &machine.rollup {
                seen.insert(&rule.to);
            }
            if seen.len() == before {
                break;
            }
        }
        if let Some(state) = machine.states.keys().find(|s| !seen.contains(s.as_str())) {
            bail!("state `{state}` can never be reached");
        }
        Ok(())
    }
}

/// Checks `set` and `increment` as far as possible without data.
fn validate_actions(machine: &Machine, t: &Transition) -> Result<()> {
    let field = |name: &str| {
        machine
            .fields
            .get(name)
            .with_context(|| format!("unknown field `{name}`"))
    };
    for (name, value) in &t.set {
        let target = field(name)?;
        match SetValue::parse(value)? {
            SetValue::Literal(Value::Null) if target.required => {
                bail!("`{name}` is required and cannot be removed")
            }
            SetValue::Literal(Value::Null) | SetValue::Data(_) => {}
            SetValue::Literal(value) => target.check(name, value).map_err(anyhow::Error::msg)?,
            SetValue::Now | SetValue::Actor => {
                if target.kind != FieldType::String {
                    bail!("`{name}` must be a string to hold {value}");
                }
            }
            SetValue::Context(source) => {
                if field(source)?.kind != target.kind {
                    bail!("`{source}` and `{name}` have different types");
                }
            }
        }
    }
    for (name, by) in &t.increment {
        match field(name)?.kind {
            FieldType::Number => {}
            FieldType::Integer if by.is_i64() => {}
            _ => bail!("cannot add {by} to `{name}`"),
        }
        if t.set.contains_key(name) {
            bail!("`{name}` is both set and incremented");
        }
    }
    Ok(())
}

/// Names appear in URLs and event types.
pub fn identifier(name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name.len() <= 64
        && name
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-');
    if !ok {
        bail!("`{name}` is not a valid name (letters, digits, `_`, `-`)");
    }
    Ok(())
}
