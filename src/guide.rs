//! Instructions for people and language models: a general guide and one that
//! is generated for each machine from its definition.
use std::fmt::Write;

use serde_json::{json, Map, Value};

use crate::definition::{Condition, Field, FieldType, Machine, Op, Registry, Transition};

/// The general guide. It is also the documentation of the crate, printed by
/// the `guide` command and served at `GET /api`.
pub const GUIDE: &str = include_str!("guide.md");

/// How to use one machine: its data, requests, states and events.
pub fn describe(registry: &Registry, name: &str) -> Option<String> {
    let m = registry.get(name)?;
    let mut out = String::new();
    // Writing to a string cannot fail.
    let _ = write_machine(&mut out, m);
    Some(out)
}

fn write_machine(out: &mut String, m: &Machine) -> std::fmt::Result {
    let name = &m.machine;
    writeln!(out, "# {} (`{name}`)\n", m.title())?;
    writeln!(
        out,
        "Starts in `{}`. Created by: {}. General rules: `GET /api`.",
        m.initial,
        roles(&m.create_roles)
    )?;
    if let Some(key) = &m.key {
        writeln!(
            out,
            "The field `{key}` is the unique business key: use \
             `/api/machines/{name}/instances/<{key}>` instead of an id."
        )?;
    }

    writeln!(out, "\n## Data\n")?;
    if m.fields.is_empty() {
        writeln!(out, "None.")?;
    }
    for (field, definition) in &m.fields {
        writeln!(out, "- `{field}`: {}", describe_field(definition))?;
    }

    let context: Map<String, Value> = m
        .fields
        .iter()
        .filter(|(field, f)| f.required || (m.key.as_ref() == Some(field) && !f.internal))
        .map(|(field, f)| (field.clone(), example(f)))
        .collect();
    let body = json!({ "request_id": "<new UUID>", "machine": name, "context": context });
    writeln!(out, "\n## Create\n\n```http\nPOST /api/instances\n")?;
    writeln!(out, "{body:#}\n```\n")?;

    writeln!(out, "## Send an event\n\n```http")?;
    writeln!(out, "POST /api/instances/<id>/events/<event>\n")?;
    let body = json!({ "request_id": "<new UUID>", "data": {} });
    writeln!(out, "{body:#}\n```\n")?;
    writeln!(
        out,
        "`GET /api/instances/<id>/events` lists what you may send right now.\n\n## States\n\n\
         If an event is listed twice in a state, the first one that applies is taken."
    )?;

    for (state, definition) in &m.states {
        writeln!(out, "\n### `{state}`\n")?;
        if definition.terminal {
            writeln!(out, "Final: nothing happens after this.")?;
        }
        for spawn in &definition.spawn {
            writeln!(out, "- Creates a child `{}`.", spawn.machine)?;
        }
        if let Some(timeout) = &definition.timeout {
            writeln!(
                out,
                "- After {} the server sends `{}`.",
                timeout.after, timeout.event
            )?;
        }
        for t in m.transitions.iter().filter(|t| m.leaves(t, state)) {
            writeln!(out, "- {}", describe_transition(t))?;
        }
    }

    if !m.rollup.is_empty() {
        writeln!(
            out,
            "\n## Follows its children\n\nNo event needed; the first match counts.\n"
        )?;
        for rule in &m.rollup {
            let who = rule.children.as_deref().unwrap_or("child");
            let mut conditions = Vec::new();
            if !rule.any.is_empty() {
                conditions.push(format!("any `{who}` is {}", names(&rule.any)));
            }
            if !rule.all.is_empty() {
                conditions.push(format!("every `{who}` is {}", names(&rule.all)));
            }
            let from = if rule.from.is_empty() {
                String::new()
            } else {
                format!(" (only from {})", names(&rule.from))
            };
            writeln!(
                out,
                "- `{}` when {}{from}",
                rule.to,
                conditions.join(" and ")
            )?;
        }
    }
    Ok(())
}

fn names(list: &[String]) -> String {
    let quoted: Vec<String> = list.iter().map(|name| format!("`{name}`")).collect();
    quoted.join(" or ")
}

fn roles(list: &[String]) -> String {
    if list.is_empty() {
        "nobody but `admin`".to_string()
    } else {
        names(list)
    }
}

fn describe_field(f: &Field) -> String {
    let mut parts = vec![format!("{:?}", f.kind).to_lowercase()];
    if f.required {
        parts.push("required".to_string());
    }
    if f.internal {
        parts.push("set by the workflow, do not send when creating".to_string());
    }
    let unit = match f.kind {
        FieldType::String => " characters",
        FieldType::Array => " entries",
        _ => "",
    };
    match (f.min, f.max) {
        (Some(min), Some(max)) => parts.push(format!("{min} to {max}{unit}")),
        (Some(min), None) => parts.push(format!("at least {min}{unit}")),
        (None, Some(max)) => parts.push(format!("at most {max}{unit}")),
        (None, None) => {}
    }
    if !f.one_of.is_empty() {
        let values: Vec<String> = f.one_of.iter().map(|v| format!("`{v}`")).collect();
        parts.push(format!("one of {}", values.join(", ")));
    }
    if let Some(check) = &f.check {
        parts.push(format!("must pass the check `{check}`"));
    }
    parts.join(", ")
}

/// A value of the right type; the reader replaces it.
fn example(f: &Field) -> Value {
    if let Some(value) = f.one_of.first() {
        return value.clone();
    }
    match f.kind {
        FieldType::String => json!("<text>"),
        FieldType::Integer => json!(f.min.or(f.max).unwrap_or(1.0).ceil() as i64),
        FieldType::Number => json!(f.min.or(f.max).unwrap_or(1.0)),
        FieldType::Boolean => json!(true),
        FieldType::Object => json!({}),
        FieldType::Array => json!([]),
    }
}

fn describe_transition(t: &Transition) -> String {
    let mut text = format!("`{}` → `{}`", t.event, t.to);
    let mut parts = Vec::new();
    if t.auto {
        parts.push("happens by itself".to_string());
    } else {
        parts.push(format!("by {}", roles(&t.roles)));
    }
    if !t.require.is_empty() {
        let needed: Vec<String> = t.require.iter().map(|r| format!("`{r}`")).collect();
        parts.push(format!("needs data {}", needed.join(", ")));
    }
    let optional: Vec<String> = t
        .inputs
        .iter()
        .filter(|input| !t.require.contains(input))
        .map(|input| format!("`{input}`"))
        .collect();
    if !optional.is_empty() {
        parts.push(format!("takes data {}", optional.join(", ")));
    }
    if !t.when.is_empty() {
        let all: Vec<String> = t.when.iter().map(describe_condition).collect();
        parts.push(format!("only if {}", all.join(" and ")));
    }
    if let Some(effect) = &t.effect {
        let mut part = format!("then runs `{}`", effect.call);
        if let Some(event) = &effect.success {
            part += &format!(", which sends `{event}` on success");
        }
        if let Some(event) = &effect.failure {
            part += &format!(", `{event}` on failure");
        }
        parts.push(part);
    }
    if let Some(event) = &t.children_event {
        parts.push(format!("passes `{event}` on to its children"));
    }
    text += &format!(": {}", parts.join("; "));
    text
}

fn describe_condition(c: &Condition) -> String {
    let join = |list: &[Condition], word: &str| {
        let parts: Vec<String> = list.iter().map(describe_condition).collect();
        format!("({})", parts.join(word))
    };
    if let Some(call) = &c.call {
        let with = if c.with.is_empty() {
            String::new()
        } else {
            format!(" with {}", Value::Object(c.with.clone()))
        };
        return format!("the check `{call}`{with} agrees");
    }
    if let Some(not) = &c.not {
        return format!("not ({})", describe_condition(not));
    }
    if !c.any.is_empty() {
        return join(&c.any, " or ");
    }
    if !c.all.is_empty() {
        return join(&c.all, " and ");
    }
    let (Some(field), Some(op)) = (&c.field, c.op) else {
        return String::new();
    };
    let value = match &c.value_field {
        Some(other) => format!("`{other}`"),
        None => c.value.to_string(),
    };
    match op {
        Op::Exists => format!("`{field}` is set"),
        Op::Missing => format!("`{field}` is not set"),
        Op::Eq => format!("`{field}` = {value}"),
        Op::Ne => format!("`{field}` ≠ {value}"),
        Op::Gt => format!("`{field}` > {value}"),
        Op::Gte => format!("`{field}` ≥ {value}"),
        Op::Lt => format!("`{field}` < {value}"),
        Op::Lte => format!("`{field}` ≤ {value}"),
        Op::In => format!("`{field}` is one of {value}"),
        Op::NotIn => format!("`{field}` is none of {value}"),
        Op::Contains => format!("`{field}` contains {value}"),
    }
}
