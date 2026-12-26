# How to work with FineStateMachine

A server for state machines. A **machine** is a YAML file: states, events, who
may send them and what happens then. An **instance** is one running case of a
machine, for example one ticket. It has a `state` and a `context` (its data) and
changes only through **events**.

Choose your task:

| You want to | Go to |
|---|---|
| use a running server | [Use the API](#use-the-api) |
| define or change a workflow | [Define a machine](#define-a-machine) |
| add your own functions | [Extend with code](#extend-with-code) |
| use it inside another Rust application | [Embed](#embed-in-another-application) |
| run or operate the server | [Commands](#commands) |

## Rules that always apply

1. Never write a state directly. Send an event; the machine decides the state.
2. Ask what is possible instead of guessing: `GET /api/instances/{id}/events`.
3. Every write needs a new `request_id` (UUID). Repeat the *same* one only to
   repeat the same request after a lost answer; it is then executed once.
4. Do not change this crate to add a workflow or a function. Workflows are YAML,
   functions are registered from your own project.
5. After every change to a definition run `validate`.

## Use the API

Log in with HTTP Basic, or `POST /api/login` with `username` and `password` for
a session cookie. Bodies and answers are JSON.

1. Find the machine: `GET /api/machines`. Its own instructions, with fields,
   events, roles and ready-made requests: `GET /api/machines/{name}/guide`.
2. Create an instance with `POST /api/instances`:

   ```json
   {
     "request_id": "6f9619ff-8b86-4d01-b42d-00cf4fc964ff",
     "machine": "ticket",
     "context": { "subject": "Printer is broken", "number": "T-1" }
   }
   ```

   The answer has `instance` (with `id`, `state`, `version`), `tree` (it and all
   relatives) and `history` (newest first).
3. Ask what you may do now: `GET /api/instances/{id}/events`. Each entry has the
   `event`, the data it can take (`data`) and what it must have (`require`).
4. Send one with `POST /api/instances/{id}/events/{event}`:

   ```json
   {
     "request_id": "0b0a4a6e-58a4-4f55-9a2b-6c2f1f0f8d11",
     "data": { "estimate_hours": 3 },
     "expected_version": 1
   }
   ```

   `expected_version` is optional and refuses the event if somebody else changed
   the instance since you read it.
5. Read the new `state` in the answer and go back to step 3.

With a business key you need no id: `GET /api/machines/{name}/instances/{key}`
and `POST /api/machines/{name}/instances/{key}/events/{event}`.

| Also | |
|---|---|
| `GET /api` | this guide (no login) |
| `GET /api/machines/{name}`, `GET /api/machines/{name}/graph` | definition, Mermaid diagram |
| `GET /api/instances` | list; filters `machine`, `state`, `key`, `roots_only`, `limit`, `offset` |
| `GET /api/instances/{id}` | instance, tree and history |
| `POST /api/instances/{id}/children` | add a child; same body as creating |
| `GET /api/summary`, `GET /metrics` | counts as JSON or for Prometheus |
| `GET /api/outbox/dead`, `POST /api/outbox/requeue` | failed deliveries (admin) |
| `GET /api/health`, `GET /api/ready` | is the server alive, is the database reachable |
| `POST /api/logout`, `GET /api/whoami` | session, own roles |

Errors are `{"error": "…"}`:

| Status | Meaning | What to do |
|---|---|---|
| 401 | not logged in | log in |
| 403 | your roles may not do this | do not repeat; somebody else has to |
| 404 | no such instance or machine | check the id |
| 409 | not possible in this state, outdated `expected_version`, or key exists | read the instance again, then decide |
| 422 | data missing or wrong | correct what the message names |
| 500 | server problem | repeat with the same `request_id` |

## Define a machine

`make:machine <name>` creates a file, `copy <machine> <name>` starts from an
existing one. This one is complete:

```yaml
machine: vacation                 # name in URLs and events
title: Vacation request
initial: requested
create_roles: [employee]          # who may create; default [integrator]
key: number                       # field with a unique business key

fields:                           # everything the context may contain
  number: { type: string }
  days: { type: integer, required: true, min: 1, max: 30 }
  rounds: { type: integer, internal: true }      # only the workflow writes it
  decided_by: { type: string, internal: true }

states:
  requested: { timeout: { after: 7d, event: expire } }
  approved: { terminal: true, tone: good }
  rejected: { tone: bad }
  expired: { terminal: true }

transitions:
  - event: approve
    from: requested
    to: approved
    roles: [manager]              # default [operator]; admin always may
    set: { decided_by: $actor }
  - event: reject
    from: requested
    to: rejected
    roles: [manager]
    require: [reason]             # must be sent as data
    set: { decided_by: $actor }
  - event: revise
    from: rejected
    to: requested
    roles: [employee]
    inputs: [days]                # data that is written to the context
    when: [{ not: { field: rounds, op: gte, value: 2 } }]
    increment: { rounds: 1 }
  - { event: expire, from: requested, to: expired, roles: [] }   # timer only

tests:                            # run by `validate`
  - name: rejected, shortened and approved
    context: { days: 20 }
    steps:
      - { event: approve, as: employee, error: forbidden }
      - { event: reject, as: manager, data: { reason: too long }, expect: rejected }
      - { event: revise, as: employee, data: { days: 10 }, expect: requested }
      - { event: approve, as: manager, expect: approved, expect_context: { rounds: 1 } }
```

If several transitions share `event` and `from`, the first permitted one whose
`when` holds is taken. All keys:

| Where | Keys |
|---|---|
| machine | `machine` `title` `initial` `create_roles` `key` `fields` `states` `transitions` `rollup` `notify` `renamed_states` `tests` |
| field | `type` (`string` `integer` `number` `boolean` `object` `array`) `required` `internal` `min` `max` `one_of` `check` |
| state | `terminal` `tone` (`good` `warn` `bad`) `timeout` (`after` `event`) `spawn` (`machine` `context` `copy`) |
| transition | `event` `from` (`"*"` = every state that is not terminal) `to` `roles` `require` `inputs` `when` `auto` `set` `increment` `run` `effect` `children_event` `notify` |
| `when` entry | `field` `op` and `value` or `value_field`; or `any`, `all`, `not`; or `call` `with` |
| `op` | `eq` `ne` `gt` `gte` `lt` `lte` `in` `not_in` `contains` `exists` `missing` |
| `set` value | a literal, `null` (remove), `$now`, `$actor`, `$data.<key>`, `$context.<field>` |
| `effect` | `call` `with` `success` `failure` `attempts` |
| `rollup` entry | `to` `from` `children` `any` `all`: follow the states of the children |
| test | `name` `context` `children` `steps` |
| test step | `at` `event` `timeout` `data` `as` `expect` `expect_context` `expect_effect` `error` (`forbidden` `conflict` `invalid`) |

`schema` prints the same as JSON Schema with explanations. Renaming or removing
a state that stored instances use needs `renamed_states: { old: new }`.

## Extend with code

Your project depends on this crate and registers functions under a name.
Definitions use the names; a name nobody registered stops the start.

```rust,no_run
use finestatemachine::{Call, EffectCall, EffectError, EffectResult, Fsm};
use serde_json::{json, Map, Value};

/// `when: [{ call: within_limit, with: { limit: 1000 } }]`
fn within_limit(call: &Call) -> Result<bool, String> {
    let number = |map: &Map<String, Value>, name: &str| map.get(name).and_then(Value::as_f64);
    let limit = number(call.with, "limit").ok_or("`limit` is missing")?;
    Ok(number(call.context, "total").is_some_and(|total| total <= limit))
}

/// `run: [add_tax]` returns the fields to change.
fn add_tax(call: &Call) -> Result<Map<String, Value>, String> {
    let net = call.context.get("net").and_then(Value::as_f64).ok_or("`net` is missing")?;
    Ok(Map::from_iter([("total".to_string(), json!(net * 1.081))]))
}

/// `effect: { call: charge_card, success: charged, failure: declined }`
async fn charge_card(call: EffectCall) -> EffectResult {
    // Pass `call.id` to the other system as idempotency key: the effect may
    // run again after a crash.
    if call.context.get("card").is_none() {
        return Err(EffectError::Fail("no card".to_string())); // sends `declined`
    }
    Ok(json!({ "receipt": call.id }).into()) // sends `charged` with this data
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    Fsm::new()
        .guard("within_limit", within_limit)
        .action("add_tax", add_tax)
        .effect("charge_card", charge_card)
        .run()
        .await
}
```

| Need | Use | May talk to other systems |
|---|---|---|
| decide whether an event is allowed | `Fsm::guard` | no, runs in the transaction |
| compute values | `Fsm::action` | no, runs in the transaction |
| check a field (`check: name`) | `Fsm::field_check` | no, runs in the transaction |
| call another system and react to the result | `Fsm::effect` | yes, after the commit |
| be told about changes (`notify: [name]`) | `Fsm::target` | yes, after the commit |
| check name and password (`auth.mode: name`) | `Fsm::login` | yes |

Effects can also be HTTP services in any language: `effects` in `fsm.yaml`. A
complete project is in `examples/shop`.

### Own login

Built in are `open`, `local` (accounts in `auth.yaml`) and `trusted_headers` (a
reverse proxy or your application has authenticated the user). For anything else,
such as a company directory, register a login and set `auth.mode: company`:

```rust,no_run
use finestatemachine::{AuthenticatedUser, Fsm, LoginRequest};

/// `None` = wrong name or password; an error is logged and refuses the login.
async fn company(login: LoginRequest) -> anyhow::Result<Option<AuthenticatedUser>> {
    // Ask your directory here.
    let known = login.username == "alice" && login.password == "wonderland";
    Ok(known.then(|| AuthenticatedUser::new("alice", ["operator"])))
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    Fsm::new().login("company", company).run().await
}
```

Sessions, the lock after failed attempts and the role checks stay the same.

## Embed in another application

`Fsm::start` does the same as `Fsm::run` without a server of its own. Your
application (axum 0.8) mounts API and UI below a path and uses a `Client` in its
own code. Settings come from `fsm.yaml` and the environment as usual.

```rust,no_run
use finestatemachine::{engine::Actor, Fsm};
use serde_json::json;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let fsm = Fsm::new().start().await?; // register functions before `start`
    let app = axum::Router::new()
        .route("/", axum::routing::get(|| async { "my application" }))
        .merge(fsm.router("/fsm")?);

    // The application decides who acts; the machine checks the roles.
    let client = fsm.client(Actor { name: "shop".into(), roles: vec!["operator".into()] });
    let ticket = client.create("ticket", json!({ "subject": "Printer", "number": "T-1" })).await?;
    client.fire(ticket.instance.id, "start", json!({ "estimate_hours": 3 })).await?;
    client.fire_by_key("ticket", "T-1", "close", json!({ "reason": "solved" })).await?;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:3000").await?;
    axum::serve(listener, app).await?;
    fsm.shutdown().await // lets running effects finish
}
```

- `router` refuses the auth mode `open`. If the application has its own login,
  use `trusted_headers` and set the headers in a middleware that also removes
  the ones a client sent.
- Sharing a database: create a schema and append
  `?options=-csearch_path%3Dfsm` to `DATABASE_URL`, so that the tables do not
  collide with those of the application.
- `Client::write` with a `request_id` you keep makes a repeated call harmless.

## Commands

Without a database: `FSM_DEMO=1 cargo run`, then <http://127.0.0.1:3000>.

| Command | Purpose |
|---|---|
| `serve` | start the server (default) |
| `guide`, `guide <machine>` | this text, or how to use one machine |
| `make:machine`, `copy`, `machine:list` | create, copy, list definitions |
| `validate` | check all definitions and run their tests |
| `graph`, `schema` | diagram, JSON Schema |
| `migrate`, `migrate:status` | database migrations |
| `queue:failed`, `queue:retry` | effects and events that were given up |
| `hash-password`, `healthcheck`, `help` | |

Settings are explained in `fsm.yaml`, operation in `README.md`.
