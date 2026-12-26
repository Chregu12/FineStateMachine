# FineStateMachine

A generic state machine server written in Rust. Workflows are declared in YAML:
states, events, roles, guards and how a parent follows its children. The server
provides a JSON API, a web UI generated from the definitions, PostgreSQL
persistence, a full history and reliable event delivery.

Workflows need only YAML. Own functionality is added from **your** project,
without changing this one: see [Extending](#extending).

**New here, or a language model?** Start with the short guide
[src/guide.md](src/guide.md): how to use the API, define machines and add
functions. The program prints it with `cargo run -- guide`, explains a single
machine with `cargo run -- guide ticket`, and serves both at `GET /api` and
`GET /api/machines/{name}/guide`. Rules for changing this repository are in
[AGENTS.md](AGENTS.md).

## Quickstart

```sh
FSM_DEMO=1 cargo run          # in memory, open access on http://127.0.0.1:3000
cargo run -- validate         # check the machine definitions and run their tests
```

With PostgreSQL:

```sh
DATABASE_URL=postgres://user:password@127.0.0.1/fsm cargo run
```

## Commands

`cargo run -- <command>`, or the same with your own program or the container:

| Command | Purpose |
|---|---|
| `serve` | start the server (default) |
| `migrate`, `migrate:status` | apply or show database migrations |
| `make:machine <name>` | create a definition to start from |
| `copy <machine> <name>` | copy a YAML definition with its comments |
| `machine:list` | list machines and their states |
| `guide [machine]` | how to use the program or one machine |
| `validate [dir]`, `graph <machine>`, `schema` | check, draw, describe definitions |
| `queue:failed`, `queue:retry` | show or repeat events and effects that were given up |
| `hash-password`, `healthcheck`, `help` | |

`make:machine` and `copy` never overwrite a file and only write definitions that
are valid together with the others. The server applies migrations at start; with
`FSM_AUTO_MIGRATE=0` it refuses to start until `migrate` was run.

## Machine definitions

Every `*.yaml` (or `*.json`) file in `machines/` defines one machine. Changes take effect
after a restart; an invalid file stops the start with a message.

```yaml
machine: ticket              # name, used in URLs and event types
title: Support ticket
initial: open
create_roles: [operator]     # default: [integrator]

fields:                      # schema of an instance's context
  subject: { type: string, required: true, min: 3, max: 200 }
  priority: { type: string, one_of: [low, normal, high] }
  estimate_hours: { type: number, min: 0 }

states:
  open: {}
  in_progress: {}
  waiting_approval: { tone: warn }      # good | warn | bad
  closed: { terminal: true }

transitions:
  - { event: start, from: open, to: in_progress, inputs: [estimate_hours] }
  - event: finish
    from: in_progress
    to: waiting_approval
    when: [{ field: estimate_hours, op: gt, value: 8 }]
  - { event: finish, from: in_progress, to: closed }
  - { event: approve, from: waiting_approval, to: closed, roles: [approver] }
  - { event: close, from: "*", to: closed, require: [reason] }
```

| Key | Meaning |
|---|---|
| `fields.*.type` | `string`, `integer`, `number`, `boolean`, `object`, `array` |
| `fields.*.internal` | `true`: only the workflow writes it (`set`, `increment`, `inputs`, `spawn`), not the creator |
| `from` | state, list of states, or `"*"` for every non-terminal state |
| `roles` | who may send the event, default `[operator]`; `admin` always may |
| `require` | event data that must be present, e.g. `reason` |
| `inputs` | fields the event may write to the context |
| `when` | guard, see [Conditions](#conditions) |
| `set`, `increment` | write context values, see [Actions](#actions) |
| `auto` | taken by the system as soon as the guard holds |
| `run`, `effect` | own functions, see [Extending](#extending) |
| `notify` | outbox targets for this change, see [Events](#events) |
| `key` (machine) | string field with a unique business key |
| `children_event` | event forwarded to all children that accept it (no role check, but `require` and guards of the child apply; if a child refuses, nothing happens) |
| `states.*.spawn` | children created on entering: `{ machine, context, copy }` |

For completion and checks in the editor, start the file with

```yaml
# yaml-language-server: $schema=../schema/machine.schema.json
```

(VS Code: extension "YAML" by Red Hat). `cargo run -- schema` prints the schema.

### Conditions

All entries of `when` must hold. They see the context **including the `inputs`
sent with the event**.

```yaml
when:
  - { field: attempts, op: gte, value_field: max_attempts }   # two fields
  - any:                                                      # also: all, not
      - { field: priority, op: in, value: [high, urgent] }
      - not: { field: approved_by, op: exists }
```

Operators: `eq ne gt gte lt lte in not_in contains exists missing`. `gt` and the
like compare numbers, or strings such as timestamps.

### Actions

```yaml
- event: reject
  from: waiting_approval
  to: in_progress
  set: { rejected_at: $now, rejected_by: $actor, note: $data.reason, approved_by: null }
  increment: { rejections: 1 }
```

`set` takes literals, `null` (removes the field), `$now`, `$actor`,
`$data.<key>` and `$context.<field>`; without a source value the field stays as
it is. `increment` counts from 0. Results must satisfy `fields`, otherwise the
event is refused.

### Automatic transitions

```yaml
- { event: escalate, from: in_progress, to: escalated, auto: true,
    when: [{ field: rejections, op: gte, value: 3 }] }
```

They are checked after every change, before rollup rules, and appear in the
history as `system`. Definitions that never come to rest are refused at runtime.

### Business keys

`key: number` makes the string field `number` unique per machine. It is set at
creation and cannot change. Instances are then available under
`/api/machines/ticket/instances/T-1`, and creating a duplicate answers 409. The
key is optional unless the field is `required`. When you add `key` later, stored
instances get theirs at the next start, which fails if values are not unique.

### Tests

```yaml
tests:
  - name: the third rejection escalates
    context: { subject: Printer }
    steps:
      - { event: start, as: operator, expect: in_progress }
      - { event: approve, as: operator, error: forbidden }   # conflict, invalid
      - { timeout: true, expect: open }                      # let the timer fire
      - { at: "task#2", expect: planned, expect_context: { attempts: 1 } }
```

`cargo run -- validate` runs them without a server or database. `as` defaults to
`admin`, `at` (a descendant by machine and number) to the instance itself.
`children` creates children as in the API.

### Timeouts

```yaml
states:
  waiting_approval: { timeout: { after: 3d, event: expire } }   # s, m, h, d
transitions:
  - { event: expire, from: waiting_approval, to: in_progress, roles: [] }
```

The timer starts when the state is entered and survives restarts (checked about
once per second). It sends the event as `timer`, ignoring roles but respecting
guards. It fires once; a transition back into the same state does not restart
it. Instances already in a state when you add a timeout get no timer.

If several transitions share `event` and `from`, the first permitted one whose
guard holds is taken.

### Parents and children

Instances form trees. `rollup` derives a parent's state from its children:

```yaml
rollup:
  - { to: failed, children: task, any: [failed] }
  - { to: completed, from: [in_progress], children: task, all: [done] }
```

The first matching rule wins. `from` limits the own states a rule applies to
(default: all non-terminal ones), `children` limits which machine is looked at.
Rules are evaluated whenever the instance or one of its children changes.

The examples in `machines/` show an order process (`order-composition` →
`order` → `task`, plus a spawned `service`) and a standalone `ticket`.

### Changing definitions with existing data

Instances store their state by name. At startup the server compares stored
instances with the definitions and **refuses to start** if a state or machine in
use is missing. To rename a state, map the old name:

```yaml
renamed_states: { in_progress: working }
```

Stored instances are then moved and the change appears in their history.
Changed transitions and guards apply to existing instances immediately. Stop all
old replicas before starting one with renamed states.

### Diagrams

`cargo run -- graph order` prints a Mermaid state diagram; it is also available
at `GET /api/machines/{name}/graph` and on the machine page.

## Extending

Definitions refer to functions by name; your project registers them. This crate
stays an unchanged dependency:

```rust
use finestatemachine::Fsm;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    Fsm::new()
        .guard("within_limit", within_limit)
        .action("calc_total", calc_total)
        .field_check("email", email)
        .effect("charge_card", charge_card)
        .target("audit", audit)
        .login("company", company)
        .run()
        .await
}
```

```yaml
fields:
  email: { type: string, check: email }
transitions:
  - event: pay
    from: priced
    to: paying
    when: [{ call: within_limit, with: { limit: 1000 } }]
    run: [calc_total]                        # or { call: calc_total, with: {…} }
    effect: { call: charge_card, success: charged, failure: declined }
```

[examples/shop](examples/shop) is a complete project. Your program has the same
commands (`validate`, `graph`, …), configuration, API and UI. Unknown names stop
the start.

| Register | Purpose | Runs |
|---|---|---|
| `guard` | condition; may be combined with `any`, `all`, `not` | in the transaction |
| `action` | returns context fields to change, after `set` and `increment` | in the transaction |
| `field_check` | validates a field value | in the transaction |
| `effect` | calls other systems; the result is the next event | after the commit |
| `target` | receives change events, e.g. for a message broker | after the commit |
| `login` | checks name and password, returns the roles; used by `auth.mode: company` | at login |

Functions in the transaction must be fast and must not touch the outside world:
they may run although the event is refused later, and guards also run when the UI
asks which events are possible.

### Embedding

Another axum application can contain the state machines instead of running a
second server: `Fsm::start` returns a `Service` with `router("/fsm")` for API and
UI, `client(actor)` for use from Rust and `shutdown()`. Example and rules are in
[the guide](src/guide.md#embed-in-another-application).

### Effects

An effect starts once its transition is stored. Success sends the `success`
event with the returned data, failure the `failure` event with `reason`. Both
are optional; without `failure` a failed effect becomes a dead letter.

- `EffectError::Retry` (and any `?` on `anyhow` errors, panics and timeouts) is
  repeated with growing pauses, up to `attempts` times (default 10, about 17
  minutes). `EffectError::Fail` is final at once.
- `Outcome::Later` means the other system will send the event itself.
- An effect **may run more than once**, for example after a crash. `call.id` is
  the same every time: use it as idempotency key.
- With [Redis](#remembering-results-in-redis) this gets much rarer.
- One run may take two minutes.
- A result only counts while the instance is still in the state it was started
  for. If it left (by a timeout, say), the result is ignored and noted.
- A result the workflow refuses, e.g. for missing data, is a dead letter.
- Give the result events `roles: []` so that only the effect (or an admin) can
  send them.

Effects also run in demo mode and with outbox mode `off` or `log`. The `tests` of
a definition never run them: check with `expect_effect`, then send the result as
the next step.

### Remembering results in Redis

Set `REDIS_URL` (`redis://…` or `rediss://…`) and the server remembers every
successful effect under its `id`, for 24 hours or `cache.ttl` in `fsm.yaml`. If
the server stops after the effect worked but before the result was stored, the
next attempt takes the remembered result. The same goes for `queue:retry` after
the workflow refused a result.

This does **not** cover a crash while the effect is still running: nobody knows
then whether the other system did its work, and the effect runs again. Keep
passing `call.id` to payment providers. If Redis fails later on, effects continue
without it and the log says so. The entries contain the results of effects; do
not share the Redis with untrusted programs.

Incoming requests need no Redis: their `request_id` is kept in PostgreSQL.

### Effects in other languages

```yaml
# fsm.yaml
effects:
  charge_card: { type: http, url: "http://127.0.0.1:8000/charge", timeout: 30s }
```

The server POSTs `id`, `effect`, `attempt`, `machine`, `instance_id`, `key`,
`state`, `event`, `context`, `data`, `actor` and `with` as JSON. Answers:

| Status | Meaning |
|---|---|
| 200, 201, 204 | success; the JSON object in the body is the event data |
| 202 | accepted; the program sends the event itself via the API |
| 422 | final failure, reason in `{"error": "…"}` |
| other | try again |

`FSM_EFFECT_<NAME>_TOKEN` is sent as bearer token; with
`FSM_EFFECT_<NAME>_SECRET` requests are signed like [webhooks](#events). Guards,
actions and field checks have to be Rust, because they run in the transaction.

## API

| Method and path | Purpose |
|---|---|
| `GET /api/machines`, `/api/machines/{name}` | definitions |
| `GET /api/instances?machine=&state=&key=&roots_only=&limit=&offset=` | list |
| `GET /api/instances/{id}` | instance, its tree and history |
| `GET /api/instances/{id}/events` | events you may send now, with their data |
| `GET /api/machines/{name}/instances/{key}` | instance by business key |
| `POST /api/machines/{name}/instances/{key}/events/{event}` | send an event by business key |
| `POST /api/instances` | create |
| `POST /api/instances/{id}/children` | add a child |
| `POST /api/instances/{id}/events/{event}` | send an event |
| `GET /api/machines/{name}/graph` | Mermaid diagram |
| `GET /api`, `GET /api/machines/{name}/guide` | how to use the API or a machine, as Markdown |
| `GET /api/summary` | counts per state, outbox status |
| `GET /metrics` | Prometheus metrics (authenticated) |
| `GET /api/outbox/dead`, `POST /api/outbox/requeue` | dead letters (admin) |
| `GET /api/health`, `/api/ready` | liveness, readiness (public) |
| `POST /api/login`, `/api/logout`, `GET /api/whoami` | sessions |

```sh
curl -u support:PASSWORD -H 'Content-Type: application/json' \
  http://127.0.0.1:3000/api/instances -d '{
    "request_id": "6f9619ff-8b86-4d01-b42d-00cf4fc964ff",
    "machine": "order",
    "context": { "name": "Fibre" },
    "children": [{ "machine": "task", "context": { "domain": "network" } }]
  }'

curl -u support:PASSWORD -H 'Content-Type: application/json' \
  http://127.0.0.1:3000/api/instances/ID/events/request_cancel -d '{
    "request_id": "0b0a4a6e-58a4-4f55-9a2b-6c2f1f0f8d11",
    "expected_version": 3,
    "data": { "reason": "customer moved" }
  }'
```

Writes are idempotent: repeating a `request_id` returns the earlier result,
reusing it for something else answers 409. `expected_version` is optional and
rejects writes based on outdated data.

## Configuration

`fsm.yaml` (or the file in `FSM_CONFIG`) holds the server settings; environment
variables override it. See the comments in [fsm.yaml](fsm.yaml).

| Variable | Meaning |
|---|---|
| `DATABASE_URL` | PostgreSQL; required unless `FSM_DEMO=1` |
| `FSM_AUTO_MIGRATE` | `0`: do not migrate at start |
| `REDIS_URL` | remembers results of effects, optional |
| `FSM_LISTEN`, `FSM_MACHINES_DIR` | address, definitions |
| `FSM_OUTBOX_WEBHOOK_URL`, `FSM_OUTBOX_WEBHOOK_TOKEN` | event target and bearer token |
| `FSM_OUTBOX_WEBHOOK_SECRET` | `whsec_…`, signs webhooks |
| `FSM_TARGET_<NAME>_TOKEN`, `FSM_TARGET_<NAME>_SECRET` | the same for a target in `outbox.targets` |
| `FSM_EFFECT_<NAME>_TOKEN`, `FSM_EFFECT_<NAME>_SECRET` | the same for an effect in `effects` |
| `FSM_OUTBOX_MODE` | `webhook`, `log` or `off` |
| `DEMATO_AUTH_MODE`, `DEMATO_AUTH_FILE` | authentication |
| `DEMATO_TRUSTED_PROXY_SECRET` | required for `trusted_headers`, at least 32 characters |
| `DEMATO_SESSION_TTL_MINUTES`, `DEMATO_SESSION_SECURE` | browser sessions |
| `RUST_LOG` | log filter |

## Authentication

- `open`: everyone is admin; refused on non-loopback addresses.
- `local`: accounts with Argon2id hashes, see [auth.example.yaml](auth.example.yaml).
- `trusted_headers`: a reverse proxy sends `x-demato-user`, `x-demato-roles` and
  `x-demato-proxy-secret`. For single sign-on, e.g. with oauth2-proxy or Authelia.
- any other name: a login your project registers with `Fsm::login`, e.g. for a
  company directory. See [the guide](src/guide.md#own-login).

Every authenticated user can read all instances. Five failed logins lock a
username for five minutes.

## Events

Each change (`ticket.created`, `ticket.start`, `order.rollup`, …) is written to
an outbox in the same transaction and then sent as HTTP POST. Delivery is
at-least-once and not strictly ordered: deduplicate with `webhook-id` /
`Idempotency-Key`, and order by `payload.seq`.

By default everything goes to the target `default` (`outbox.webhook_url`).
Further targets are named in `fsm.yaml`:

```yaml
outbox:
  targets:
    billing: { type: webhook, url: "https://billing.example.org/fsm" }
```

Machines choose with `notify`, for all their changes or per transition:

```yaml
notify: []                                       # machine: nothing by default
transitions:
  - { event: finish, from: open, to: closed, notify: [default, billing] }
```

Delivered events and request ids are deleted after 30 days; change this under
`retention` in `fsm.yaml`. History, instances and dead letters are never deleted.

With `FSM_OUTBOX_WEBHOOK_SECRET` set, requests are signed as described by
[Standard Webhooks](https://www.standardwebhooks.com): `webhook-signature` is
`v1,` plus base64 HMAC-SHA256 of `{webhook-id}.{webhook-timestamp}.{body}`.
Receivers should verify it and reject old timestamps. Create a secret with:

```sh
echo "whsec_$(openssl rand -base64 32)"
```

After 20 failed attempts an entry is dead-lettered. An admin can deliver those
again from the overview page or with `POST /api/outbox/requeue`. Alert on
`fsm_outbox_events{status="dead"}` and `fsm_timers_overdue`.

## Deployment

```sh
cp .env.example .env                 # set POSTGRES_PASSWORD and the event target
cp auth.example.yaml auth.yaml       # set password hashes
docker compose up --build -d
```

Put a TLS terminating reverse proxy in front and back up the database. Sessions
are kept in memory, so they end on restart and only one instance should serve
browsers. A tree is limited to 500 instances.

The image contains no `fsm.yaml`. For additional targets or another retention,
mount your own file and set `FSM_CONFIG` to its path.

## Development

```sh
cargo fmt --check
cargo clippy --all-targets -- -D warnings
TEST_DATABASE_URL=postgres://postgres:pw@127.0.0.1:5432/postgres cargo test
```

Without `TEST_DATABASE_URL` and `TEST_REDIS_URL` the tests need `initdb` and
`redis-server` on the `PATH`.

| Module | Content |
|---|---|
| `definition` | YAML format and validation |
| `engine` | transitions, guards, actions, rollup, timeouts (no I/O) |
| `extension`, `app` | registered functions, `Fsm` builder and commands |
| `service`, `client` | embedding in another application, access from Rust |
| `effects`, `cache` | runs effects, HTTP effects, results in Redis |
| `console` | commands |
| `scenario` | runs the `tests` of the definitions |
| `store` | PostgreSQL and in-memory persistence, outbox |
| `web` | JSON API, UI, sessions |
| `auth`, `config`, `dispatch`, `worker` | supporting parts |
