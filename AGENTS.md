# Working in this repository

FineStateMachine is a generic state machine server in Rust. Workflows are YAML.

**Read [src/guide.md](src/guide.md) first.** It explains the API, the YAML format
and how to add functions. It is also the crate documentation (`cargo doc`), the
output of `cargo run -- guide` and served at `GET /api`. For a single machine use
`cargo run -- guide <machine>`.

## Where does a change belong?

| Task | Place |
|---|---|
| new or changed workflow | `machines/*.yaml` with `tests:`; no Rust |
| own condition, computation, call to another system, login (LDAP, …) | a project like `examples/shop`; not this crate |
| server settings | `fsm.yaml`, secrets from the environment |
| new YAML key | `src/definition.rs` (type, validation), `src/engine.rs` (behaviour), `src/guide.md` |
| new API route | `src/web/api.rs`, `src/guide.md` |
| new command | `src/app.rs`, `src/console.rs`, `src/guide.md` |
| database schema | a **new** file in `migrations/`; never edit an existing one |

## Modules

`definition` YAML types and validation → `engine` pure logic without I/O →
`store` PostgreSQL or memory, one transaction per write → `web` API and UI.
`worker` runs timers, `effects`, outbox (`dispatch`) and cleanup in the background.
`service` starts all of it and can be embedded, `client` is the access from Rust.
`extension` and `app` hold the registered functions, `cache` results in Redis,
`scenario` the YAML tests, `guide` the generated instructions.

## Must stay true

- The core knows no particular user directory; logins are registered from outside.
- The engine does no I/O; everything it decides ends up in `Tree`.
- Every write locks the root of its tree and stores state, history, outbox and
  effects in one transaction.
- Guards, actions and field checks have no side effects. Other systems are
  called by effects only, after the commit.
- Effects and events are delivered at least once, with a stable id.
- Errors tell the caller what is wrong and what would be possible.

## Before you are done

```sh
cargo run -- schema > schema/machine.schema.json    # after changes to definition.rs
cargo fmt --check
cargo clippy --all-targets -- -D warnings           # also demands docs on public items
cargo run -- validate
cargo test        # needs initdb and redis-server, or TEST_DATABASE_URL
                  # and TEST_REDIS_URL
```

## Tests

| Kind | File |
|---|---|
| behaviour of the engine | `tests/workflows.rs`, `tests/random.rs` (invariants with random events) |
| functions, effects, Redis | `tests/extensions.rs` |
| HTTP and UI | `tests/http_api.rs` |
| PostgreSQL | `tests/postgres_persistence_e2e.rs` |
| the real program as a process: crash, settings, commands | `tests/server_e2e.rs` |
| use inside another application | `tests/embedding.rs` |
| guide matches the program | `tests/guide.rs` |
