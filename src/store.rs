//! Persistence. Both variants run the same engine on a tree of instances; a
//! write locks the tree's root, so concurrent events are serialized.
use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, PoisonError};

use anyhow::Context;
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sqlx::postgres::{PgPool, PgPoolOptions, PgRow};
use sqlx::{Postgres, Row, Transaction};
use uuid::Uuid;

use crate::config::Retention;
use crate::definition::Registry;
use crate::dispatch::{Dispatcher, OutboxMessage};
use crate::engine::{
    self, Actor, EffectJob, Error, HistoryEntry, Instance, NewInstance, Tree, ADMIN,
};
use crate::extension::{EffectError, EffectResult, Outcome};

static MIGRATIONS: sqlx::migrate::Migrator = sqlx::migrate!();

const MAX_OUTBOX_ATTEMPTS: i32 = 20;
const HISTORY_LIMIT: usize = 200;
const TIMER_BATCH: i64 = 50;
const TIMER_RETRY_SECONDS: i64 = 300;
const CLEANUP_BATCH: i64 = 1_000;

/// A write request. `request_id` makes it safe to repeat.
#[derive(Debug, Clone, Serialize)]
pub enum Command {
    /// Creates a root instance, or a child if `parent` is set.
    Create {
        /// Parent of the new instance.
        parent: Option<Uuid>,
        /// What to create.
        instance: NewInstance,
    },
    /// Sends an event to an instance.
    Fire {
        /// Receiver of the event.
        id: Uuid,
        /// Name of the event.
        event: String,
        /// Data for `require`, `inputs` and `$data`.
        data: Map<String, Value>,
        /// Refuse if the instance has another version.
        expected_version: Option<i64>,
    },
}

/// Selects instances to list.
#[derive(Debug, Default, Deserialize)]
pub struct Filter {
    /// Only this machine.
    pub machine: Option<String>,
    /// Only this state.
    pub state: Option<String>,
    /// Only this business key.
    pub key: Option<String>,
    /// Only instances without a parent.
    #[serde(default)]
    pub roots_only: bool,
    /// At most this many, 1 to 200; default 50.
    pub limit: Option<i64>,
    /// Skip this many.
    pub offset: Option<i64>,
}

impl Filter {
    fn limit(&self) -> i64 {
        self.limit.unwrap_or(50).clamp(1, 200)
    }

    fn offset(&self) -> i64 {
        self.offset.unwrap_or(0).max(0)
    }

    fn matches(&self, i: &Instance) -> bool {
        self.machine.as_ref().is_none_or(|m| m == &i.machine)
            && self.state.as_ref().is_none_or(|s| s == &i.state)
            && self.key.as_ref().is_none_or(|k| Some(k) == i.key.as_ref())
            && (!self.roots_only || i.parent_id.is_none())
    }
}

/// One instance with its whole tree and recent history (newest first).
#[derive(Debug, Serialize)]
pub struct Detail {
    /// The instance asked for.
    pub instance: Instance,
    /// It and all relatives, oldest first.
    pub tree: Vec<Instance>,
    /// Changes of the whole tree.
    pub history: Vec<HistoryEntry>,
}

/// How many instances are in a state.
#[derive(Debug, Serialize)]
pub struct StateCount {
    /// Name of the machine.
    pub machine: String,
    /// One of its states.
    pub state: String,
    /// Instances in it.
    pub count: i64,
}

/// Numbers of outbox entries, effects included.
#[derive(Debug, Default, Serialize)]
pub struct OutboxSummary {
    /// Waiting for delivery.
    pub pending: i64,
    /// Delivered.
    pub published: i64,
    /// Given up.
    pub dead: i64,
}

/// An event or effect that was given up.
#[derive(Debug, Serialize)]
pub struct DeadLetter {
    /// Identifies the entry.
    pub id: Uuid,
    /// Outbox target, or `effect:<name>`.
    pub target: String,
    /// `<machine>.<event>`.
    pub event_type: String,
    /// Instance concerned.
    pub aggregate_id: Uuid,
    /// How often it was tried.
    pub attempts: i32,
    /// Why it was given up.
    pub last_error: Option<String>,
}

/// Content of the in-memory store.
#[derive(Debug, Default)]
pub struct Memory {
    instances: BTreeMap<Uuid, Instance>,
    history: Vec<HistoryEntry>,
    requests: HashMap<Uuid, (String, Uuid)>,
    effects: Vec<PendingEffect>,
}

#[derive(Debug)]
struct PendingEffect {
    job: EffectJob,
    due: DateTime<Utc>,
    running: bool,
}

/// An effect this process is allowed to run now.
#[derive(Debug)]
pub struct ClaimedEffect {
    /// What to run.
    pub job: EffectJob,
    /// Identifies the claim in the outbox.
    lease: Uuid,
}

/// What becomes of an effect once it ran.
enum Verdict {
    Done { note: Option<String> },
    Retry { reason: String, at: DateTime<Utc> },
    Dead { reason: String },
}

/// The event that reports the result, or the verdict if there is none.
fn conclude(
    job: &EffectJob,
    result: EffectResult,
) -> Result<(String, Map<String, Value>), Verdict> {
    let (reason, last) = match result {
        Ok(Outcome::Later) => return Err(Verdict::Done { note: None }),
        Ok(Outcome::Done(data)) => {
            return match &job.success {
                Some(event) => Ok((event.clone(), data)),
                None => Err(Verdict::Done { note: None }),
            }
        }
        Err(EffectError::Retry(reason)) => (reason, job.call.attempt >= job.attempts),
        Err(EffectError::Fail(reason)) => (reason, true),
    };
    tracing::warn!(
        id = %job.call.id, effect = %job.call.effect, attempt = job.call.attempt, %reason,
        "effect failed"
    );
    match &job.failure {
        _ if !last => Err(Verdict::Retry {
            reason,
            at: Utc::now() + backoff(job.call.attempt),
        }),
        Some(event) => Ok((
            event.clone(),
            Map::from_iter([("reason".to_string(), Value::String(reason))]),
        )),
        None => Err(Verdict::Dead { reason }),
    }
}

fn backoff(attempts: i32) -> Duration {
    Duration::seconds(2_i64.saturating_pow(attempts.clamp(0, 12) as u32).min(3600))
}

/// Sends the result event. `Ok(false)` if the instance has moved on.
fn report(
    registry: &Registry,
    tree: &mut Tree,
    job: &EffectJob,
    event: &str,
    data: &Map<String, Value>,
) -> Result<bool, Error> {
    let id = job.call.instance_id;
    if tree.get(id)?.entered_version != job.entered_version {
        return Ok(false);
    }
    let actor = Actor {
        name: format!("effect:{}", job.call.effect),
        roles: vec![ADMIN.to_string()],
    };
    engine::fire(registry, tree, id, event, data, &actor)?;
    Ok(true)
}

fn ignored(event: &str) -> Verdict {
    let note = format!("result `{event}` ignored: the instance has left the state");
    Verdict::Done { note: Some(note) }
}

impl Memory {
    /// All instances below a root, oldest first like in PostgreSQL.
    fn tree(&self, root: Uuid) -> Vec<Instance> {
        let mut tree: Vec<Instance> = self
            .instances
            .values()
            .filter(|i| i.root_id == root)
            .cloned()
            .collect();
        tree.sort_by_key(|i| (i.created_at, i.id));
        tree
    }

    /// Takes over the changes of a tree, or nothing if a key is not unique.
    fn commit(&mut self, mut tree: Tree) -> Result<(), Error> {
        let keys = |i: &Instance| i.key.clone().map(|key| (i.machine.clone(), key));
        let mut taken: HashMap<(String, String), Uuid> = self
            .instances
            .values()
            .filter_map(|i| Some((keys(i)?, i.id)))
            .collect();
        for id in &tree.changed {
            if let Some(key) = keys(&tree.instances[id]) {
                if taken.insert(key, *id).is_some_and(|owner| owner != *id) {
                    return Err(duplicate_key(&tree.instances[id]));
                }
            }
        }
        for id in &tree.changed {
            self.instances.insert(*id, tree.instances[id].clone());
        }
        self.history.append(&mut tree.history);
        self.effects
            .extend(tree.effects.into_iter().map(|job| PendingEffect {
                job,
                due: Utc::now(),
                running: false,
            }));
        Ok(())
    }
}

fn duplicate_key(i: &Instance) -> Error {
    let key = i.key.as_deref().unwrap_or_default();
    Error::Conflict(format!("`{}` with key `{key}` already exists", i.machine))
}

/// Where instances live. Both variants behave the same.
pub enum Store {
    /// Volatile; for trying out machine definitions.
    Memory(Mutex<Memory>),
    /// Durable; for everything else.
    Postgres(PgPool),
}

fn fingerprint(command: &Command, actor: &Actor) -> Result<String, Error> {
    let value = serde_json::json!({ "actor": actor.name, "command": command });
    Ok(serde_json::to_string(&value).context("cannot serialize request")?)
}

fn replayed(stored: &str, sent: &str, instance: Uuid) -> Result<Uuid, Error> {
    if stored == sent {
        Ok(instance)
    } else {
        Err(Error::Conflict(
            "request_id was already used for a different request".to_string(),
        ))
    }
}

/// Runs the command on the loaded tree and returns the affected instance.
fn execute(
    registry: &Registry,
    tree: &mut Tree,
    command: &Command,
    actor: &Actor,
) -> Result<Uuid, Error> {
    match command {
        Command::Create { parent, instance } => {
            engine::create(registry, tree, *parent, instance, actor)
        }
        Command::Fire {
            id,
            event,
            data,
            expected_version,
        } => {
            let current = tree.get(*id)?.version;
            if expected_version.is_some_and(|expected| expected != current) {
                return Err(Error::Conflict(format!(
                    "instance was changed meanwhile (version {current})"
                )));
            }
            engine::fire(registry, tree, *id, event, data, actor)?;
            Ok(*id)
        }
    }
}

/// The instance whose tree a command works on.
fn anchor(command: &Command) -> Option<Uuid> {
    match command {
        Command::Create { parent, .. } => *parent,
        Command::Fire { id, .. } => Some(*id),
    }
}

impl Store {
    /// An empty in-memory store.
    pub fn memory() -> Self {
        Self::Memory(Mutex::default())
    }

    /// Connects and applies pending migrations.
    pub async fn postgres(url: &str) -> anyhow::Result<Self> {
        let store = Self::connect(url).await?;
        store.migrate().await?;
        Ok(store)
    }

    /// Connects without touching the schema.
    pub async fn connect(url: &str) -> anyhow::Result<Self> {
        let pool = PgPoolOptions::new()
            .max_connections(10)
            .acquire_timeout(std::time::Duration::from_secs(10))
            .connect(url)
            .await
            .context("failed to connect to postgres (check DATABASE_URL)")?;
        Ok(Self::Postgres(pool))
    }

    /// Applies pending migrations from `migrations/`.
    pub async fn migrate(&self) -> anyhow::Result<()> {
        if let Self::Postgres(pool) = self {
            MIGRATIONS
                .run(pool)
                .await
                .context("database migration failed")?;
        }
        Ok(())
    }

    /// All migrations of this version and whether they are applied.
    pub async fn migrations(&self) -> anyhow::Result<Vec<(String, bool)>> {
        let Self::Postgres(pool) = self else {
            return Ok(Vec::new());
        };
        let exists: bool = sqlx::query_scalar("SELECT to_regclass('_sqlx_migrations') IS NOT NULL")
            .fetch_one(pool)
            .await?;
        let applied: Vec<i64> = if exists {
            sqlx::query_scalar("SELECT version FROM _sqlx_migrations WHERE success")
                .fetch_all(pool)
                .await?
        } else {
            Vec::new()
        };
        Ok(MIGRATIONS
            .iter()
            .map(|m| {
                let name = format!("{:04} {}", m.version, m.description);
                (name, applied.contains(&m.version))
            })
            .collect())
    }

    /// Whether the database answers.
    pub async fn ready(&self) -> Result<(), Error> {
        if let Self::Postgres(pool) = self {
            sqlx::query("SELECT 1").execute(pool).await?;
        }
        Ok(())
    }

    /// Executes a write once and returns the affected instance id.
    pub async fn write(
        &self,
        registry: &Registry,
        request_id: Uuid,
        command: Command,
        actor: &Actor,
    ) -> Result<Uuid, Error> {
        let fingerprint = fingerprint(&command, actor)?;
        match self {
            Self::Memory(memory) => {
                let mut memory = memory.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some((stored, id)) = memory.requests.get(&request_id) {
                    return replayed(stored, &fingerprint, *id);
                }
                let mut tree = match anchor(&command) {
                    Some(id) => {
                        let root = memory
                            .instances
                            .get(&id)
                            .ok_or_else(|| Error::NotFound(format!("instance {id} not found")))?
                            .root_id;
                        Tree::new(memory.tree(root))
                    }
                    None => Tree::default(),
                };
                let id = execute(registry, &mut tree, &command, actor)?;
                memory.commit(tree)?;
                memory.requests.insert(request_id, (fingerprint, id));
                Ok(id)
            }
            Self::Postgres(pool) => {
                let mut tx = pool.begin().await?;
                // A concurrent duplicate blocks here until we commit or roll back.
                let claimed = sqlx::query(
                    "INSERT INTO requests (request_id, fingerprint) VALUES ($1, $2)
                     ON CONFLICT (request_id) DO NOTHING",
                )
                .bind(request_id)
                .bind(&fingerprint)
                .execute(&mut *tx)
                .await?
                .rows_affected();
                if claimed == 0 {
                    let row = sqlx::query(
                        "SELECT fingerprint, instance_id FROM requests WHERE request_id = $1",
                    )
                    .bind(request_id)
                    .fetch_one(&mut *tx)
                    .await?;
                    let stored: String = row.try_get("fingerprint")?;
                    return replayed(&stored, &fingerprint, row.try_get("instance_id")?);
                }

                let mut tree = match anchor(&command) {
                    Some(id) => lock_tree(&mut tx, id).await?,
                    None => Tree::default(),
                };
                let id = execute(registry, &mut tree, &command, actor)?;
                save(&mut tx, &tree, request_id).await?;
                sqlx::query("UPDATE requests SET instance_id = $2 WHERE request_id = $1")
                    .bind(request_id)
                    .bind(id)
                    .execute(&mut *tx)
                    .await?;
                tx.commit().await?;
                Ok(id)
            }
        }
    }

    /// An instance with its tree and history.
    pub async fn detail(&self, id: Uuid) -> Result<Detail, Error> {
        let (tree, history) = match self {
            Self::Memory(memory) => {
                let memory = memory.lock().unwrap_or_else(PoisonError::into_inner);
                let root = memory.instances.get(&id).map(|i| i.root_id);
                let tree = root.map(|root| memory.tree(root)).unwrap_or_default();
                let history = memory
                    .history
                    .iter()
                    .rev()
                    .filter(|h| tree.iter().any(|i| i.id == h.instance_id))
                    .take(HISTORY_LIMIT)
                    .cloned()
                    .collect();
                (tree, history)
            }
            Self::Postgres(pool) => {
                let tree = sqlx::query(
                    "SELECT * FROM instances
                     WHERE root_id = (SELECT root_id FROM instances WHERE id = $1)
                     ORDER BY created_at, id",
                )
                .bind(id)
                .fetch_all(pool)
                .await?
                .iter()
                .map(instance)
                .collect::<Result<Vec<_>, _>>()?;
                let root = tree.first().map(|i| i.root_id);
                let history = sqlx::query(
                    "SELECT * FROM history WHERE root_id = $1 ORDER BY seq DESC LIMIT $2",
                )
                .bind(root)
                .bind(HISTORY_LIMIT as i64)
                .fetch_all(pool)
                .await?
                .iter()
                .map(history_entry)
                .collect::<Result<Vec<_>, _>>()?;
                (tree, history)
            }
        };
        let instance = tree
            .iter()
            .find(|i| i.id == id)
            .cloned()
            .ok_or_else(|| Error::NotFound(format!("instance {id} not found")))?;
        Ok(Detail {
            instance,
            tree,
            history,
        })
    }

    /// The instance of a machine with the given business key.
    pub async fn find(&self, machine: &str, key: &str) -> Result<Uuid, Error> {
        let filter = Filter {
            machine: Some(machine.to_string()),
            key: Some(key.to_string()),
            ..Filter::default()
        };
        let found = self.list(&filter).await?;
        found
            .first()
            .map(|i| i.id)
            .ok_or_else(|| Error::NotFound(format!("no `{machine}` with key `{key}`")))
    }

    /// Instances, most recently changed first.
    pub async fn list(&self, filter: &Filter) -> Result<Vec<Instance>, Error> {
        match self {
            Self::Memory(memory) => {
                let memory = memory.lock().unwrap_or_else(PoisonError::into_inner);
                let mut list: Vec<Instance> = memory
                    .instances
                    .values()
                    .filter(|i| filter.matches(i))
                    .cloned()
                    .collect();
                list.sort_by_key(|i| std::cmp::Reverse((i.updated_at, i.id)));
                Ok(list
                    .into_iter()
                    .skip(filter.offset() as usize)
                    .take(filter.limit() as usize)
                    .collect())
            }
            Self::Postgres(pool) => sqlx::query(
                "SELECT * FROM instances
                 WHERE ($1::text IS NULL OR machine = $1)
                   AND ($2::text IS NULL OR state = $2)
                   AND (NOT $3 OR parent_id IS NULL)
                   AND ($6::text IS NULL OR key = $6)
                 ORDER BY updated_at DESC, id DESC
                 LIMIT $4 OFFSET $5",
            )
            .bind(&filter.machine)
            .bind(&filter.state)
            .bind(filter.roots_only)
            .bind(filter.limit())
            .bind(filter.offset())
            .bind(&filter.key)
            .fetch_all(pool)
            .await?
            .iter()
            .map(instance)
            .collect(),
        }
    }

    /// Instances per machine and state.
    pub async fn counts(&self) -> Result<Vec<StateCount>, Error> {
        match self {
            Self::Memory(memory) => {
                let memory = memory.lock().unwrap_or_else(PoisonError::into_inner);
                let mut counts = BTreeMap::new();
                for i in memory.instances.values() {
                    *counts
                        .entry((i.machine.clone(), i.state.clone()))
                        .or_insert(0) += 1;
                }
                Ok(counts
                    .into_iter()
                    .map(|((machine, state), count)| StateCount {
                        machine,
                        state,
                        count,
                    })
                    .collect())
            }
            Self::Postgres(pool) => sqlx::query(
                "SELECT machine, state, COUNT(*) AS count FROM instances
                 GROUP BY machine, state ORDER BY machine, state",
            )
            .fetch_all(pool)
            .await?
            .iter()
            .map(|row| {
                Ok(StateCount {
                    machine: row.try_get("machine")?,
                    state: row.try_get("state")?,
                    count: row.try_get("count")?,
                })
            })
            .collect(),
        }
    }

    /// `None` in memory mode, which has no outbox.
    pub async fn outbox_summary(&self) -> Result<Option<OutboxSummary>, Error> {
        let Self::Postgres(pool) = self else {
            return Ok(None);
        };
        let row = sqlx::query(
            "SELECT
               COUNT(*) FILTER (WHERE published_at IS NULL AND failed_at IS NULL) AS pending,
               COUNT(*) FILTER (WHERE published_at IS NOT NULL) AS published,
               COUNT(*) FILTER (WHERE failed_at IS NOT NULL) AS dead
             FROM outbox",
        )
        .fetch_one(pool)
        .await?;
        Ok(Some(OutboxSummary {
            pending: row.try_get("pending")?,
            published: row.try_get("published")?,
            dead: row.try_get("dead")?,
        }))
    }

    /// The latest 100 entries that were given up.
    pub async fn dead_letters(&self) -> Result<Vec<DeadLetter>, Error> {
        let Self::Postgres(pool) = self else {
            return Ok(Vec::new());
        };
        sqlx::query(
            "SELECT id, target, event_type, aggregate_id, attempts, last_error FROM outbox
             WHERE failed_at IS NOT NULL ORDER BY failed_at DESC LIMIT 100",
        )
        .fetch_all(pool)
        .await?
        .iter()
        .map(|row| {
            Ok(DeadLetter {
                id: row.try_get("id")?,
                target: row.try_get("target")?,
                event_type: row.try_get("event_type")?,
                aggregate_id: row.try_get("aggregate_id")?,
                attempts: row.try_get("attempts")?,
                last_error: row.try_get("last_error")?,
            })
        })
        .collect()
    }

    /// Schedules all dead-lettered events for delivery again.
    pub async fn requeue_dead_letters(&self) -> Result<u64, Error> {
        let Self::Postgres(pool) = self else {
            return Ok(0);
        };
        Ok(sqlx::query(
            "UPDATE outbox SET failed_at = NULL, attempts = 0, next_retry_at = NOW()
             WHERE failed_at IS NOT NULL",
        )
        .execute(pool)
        .await?
        .rows_affected())
    }

    /// Timeouts that should have fired already.
    pub async fn overdue_timers(&self) -> Result<i64, Error> {
        match self {
            Self::Memory(memory) => {
                let memory = memory.lock().unwrap_or_else(PoisonError::into_inner);
                let now = Utc::now();
                Ok(memory
                    .instances
                    .values()
                    .filter(|i| i.due_at.is_some_and(|due| due <= now))
                    .count() as i64)
            }
            Self::Postgres(pool) => Ok(sqlx::query(
                "SELECT COUNT(*) AS count FROM instances WHERE due_at <= NOW()",
            )
            .fetch_one(pool)
            .await?
            .try_get("count")?),
        }
    }

    /// Fires one batch of due timeouts and returns its size.
    pub async fn process_timers_once(&self, registry: &Registry) -> Result<usize, Error> {
        let now = Utc::now();
        match self {
            Self::Memory(memory) => {
                let mut memory = memory.lock().unwrap_or_else(PoisonError::into_inner);
                let due: Vec<(Uuid, Uuid)> = memory
                    .instances
                    .values()
                    .filter(|i| i.due_at.is_some_and(|due| due <= now))
                    .take(TIMER_BATCH as usize)
                    .map(|i| (i.id, i.root_id))
                    .collect();
                for (id, root) in &due {
                    let mut tree = Tree::new(memory.tree(*root));
                    let fired = engine::fire_timeout(registry, &mut tree, *id, now)
                        .and_then(|()| memory.commit(tree));
                    if let Err(error) = fired {
                        tracing::error!(%id, %error, "timeout failed");
                        if let Some(i) = memory.instances.get_mut(id) {
                            i.due_at = Some(now + Duration::seconds(TIMER_RETRY_SECONDS));
                        }
                    }
                }
                Ok(due.len())
            }
            Self::Postgres(pool) => {
                let due = sqlx::query(
                    "SELECT id FROM instances WHERE due_at <= $1 ORDER BY due_at LIMIT $2",
                )
                .bind(now)
                .bind(TIMER_BATCH)
                .fetch_all(pool)
                .await?;
                for row in &due {
                    let id: Uuid = row.try_get("id")?;
                    if let Err(error) = fire_timer(pool, registry, id, now).await {
                        // Postpone, so one broken instance cannot block the rest.
                        tracing::error!(%id, %error, "timeout failed");
                        sqlx::query("UPDATE instances SET due_at = $2 WHERE id = $1")
                            .bind(id)
                            .bind(now + Duration::seconds(TIMER_RETRY_SECONDS))
                            .execute(pool)
                            .await?;
                    }
                }
                Ok(due.len())
            }
        }
    }

    /// Deletes one batch of delivered events and old request ids; dead letters
    /// and history stay. Returns whether there may be more to delete.
    pub async fn cleanup_once(&self, retention: &Retention) -> Result<bool, Error> {
        let Self::Postgres(pool) = self else {
            return Ok(false);
        };
        let mut more = false;
        for (keep, sql) in [
            (
                retention.outbox,
                "DELETE FROM outbox WHERE id IN (
                     SELECT id FROM outbox WHERE published_at < $1 LIMIT $2)",
            ),
            (
                retention.requests,
                "DELETE FROM requests WHERE request_id IN (
                     SELECT request_id FROM requests WHERE received_at < $1 LIMIT $2)",
            ),
        ] {
            let Some(keep) = keep else { continue };
            let deleted = sqlx::query(sql)
                .bind(Utc::now() - keep)
                .bind(CLEANUP_BATCH)
                .execute(pool)
                .await?
                .rows_affected();
            more |= deleted >= CLEANUP_BATCH as u64;
        }
        Ok(more)
    }

    /// Checks stored instances against the definitions at startup: applies
    /// `renamed_states` and refuses to run with states nobody defines.
    pub async fn reconcile(&self, registry: &Registry) -> anyhow::Result<()> {
        let Self::Postgres(pool) = self else {
            return Ok(());
        };
        let mut tx = pool.begin().await?;
        for machine in registry.iter() {
            for (old, new) in &machine.renamed_states {
                sqlx::query(
                    "WITH renamed AS (
                         UPDATE instances
                         SET state = $3, version = version + 1, updated_at = NOW()
                         WHERE machine = $1 AND state = $2
                         RETURNING id, root_id, machine
                     )
                     INSERT INTO history
                       (root_id, instance_id, machine, event, from_state, to_state,
                        actor, data, occurred_at)
                     SELECT root_id, id, machine, 'renamed', $2, $3, 'system', '{}', NOW()
                     FROM renamed",
                )
                .bind(&machine.machine)
                .bind(old)
                .bind(new)
                .execute(&mut *tx)
                .await?;
            }
            // Follows a `key` that was added, changed or removed.
            sqlx::query(
                "UPDATE instances SET key = NULLIF(context ->> $2, '')
                 WHERE machine = $1 AND key IS DISTINCT FROM NULLIF(context ->> $2, '')",
            )
            .bind(&machine.machine)
            .bind(&machine.key)
            .execute(&mut *tx)
            .await
            .with_context(|| {
                format!(
                    "cannot apply the key of machine `{}`; are the stored values unique?",
                    machine.machine
                )
            })?;
        }
        let used = sqlx::query("SELECT DISTINCT machine, state FROM instances")
            .fetch_all(&mut *tx)
            .await?;
        let mut unknown = Vec::new();
        for row in used {
            let machine: String = row.try_get("machine")?;
            let state: String = row.try_get("state")?;
            if !registry
                .get(&machine)
                .is_some_and(|m| m.states.contains_key(&state))
            {
                unknown.push(format!("{machine}.{state}"));
            }
        }
        if !unknown.is_empty() {
            anyhow::bail!(
                "stored instances use undefined states: {} (restore them or add `renamed_states`)",
                unknown.join(", ")
            );
        }
        tx.commit().await?;
        Ok(())
    }

    /// Takes a batch of due effects; `finish_effect` must follow for each.
    pub async fn claim_effects(&self) -> Result<Vec<ClaimedEffect>, Error> {
        let lease = Uuid::new_v4();
        let pool = match self {
            Self::Memory(memory) => {
                let mut memory = memory.lock().unwrap_or_else(PoisonError::into_inner);
                let now = Utc::now();
                return Ok(memory
                    .effects
                    .iter_mut()
                    .filter(|effect| !effect.running && effect.due <= now)
                    .take(10)
                    .map(|effect| {
                        effect.running = true;
                        ClaimedEffect {
                            job: effect.job.clone(),
                            lease,
                        }
                    })
                    .collect());
            }
            Self::Postgres(pool) => pool,
        };
        let rows = sqlx::query(
            "UPDATE outbox
             SET locked_at = NOW(), locked_by = $1, attempts = attempts + 1
             WHERE id IN (
                 SELECT id FROM outbox
                 WHERE target LIKE 'effect:%'
                   AND published_at IS NULL
                   AND failed_at IS NULL
                   AND (locked_at IS NULL OR locked_at < NOW() - INTERVAL '5 minutes')
                   AND next_retry_at <= NOW()
                 ORDER BY next_retry_at ASC
                 FOR UPDATE SKIP LOCKED
                 LIMIT 10
             )
             RETURNING payload, attempts",
        )
        .bind(lease)
        .fetch_all(pool)
        .await?;
        rows.iter()
            .map(|row| {
                let mut job: EffectJob = serde_json::from_value(row.try_get("payload")?)
                    .context("invalid effect in the outbox")?;
                job.call.attempt = row.try_get("attempts")?;
                Ok(ClaimedEffect { job, lease })
            })
            .collect()
    }

    /// Sends the result of an effect as event and closes the effect in the
    /// same transaction, or schedules the next attempt.
    pub async fn finish_effect(
        &self,
        registry: &Registry,
        claim: ClaimedEffect,
        result: EffectResult,
    ) -> Result<(), Error> {
        let job = &claim.job;
        let concluded = conclude(job, result);
        match self {
            Self::Memory(memory) => {
                let mut memory = memory.lock().unwrap_or_else(PoisonError::into_inner);
                let verdict = match concluded {
                    Err(verdict) => verdict,
                    Ok((event, data)) => {
                        let mut tree = match memory.instances.get(&job.call.instance_id) {
                            Some(i) => Tree::new(memory.tree(i.root_id)),
                            None => Tree::default(),
                        };
                        let reported = report(registry, &mut tree, job, &event, &data)
                            .and_then(|sent| memory.commit(tree).map(|()| sent));
                        match reported {
                            Ok(true) => Verdict::Done { note: None },
                            Ok(false) => ignored(&event),
                            Err(error) => Verdict::Dead {
                                reason: format!("result `{event}` refused: {error}"),
                            },
                        }
                    }
                };
                let position = memory
                    .effects
                    .iter()
                    .position(|effect| effect.job.call.id == job.call.id);
                let Some(position) = position else {
                    return Ok(());
                };
                match verdict {
                    Verdict::Retry { at, .. } => {
                        let effect = &mut memory.effects[position];
                        effect.job.call.attempt += 1;
                        effect.due = at;
                        effect.running = false;
                    }
                    Verdict::Done { note } => {
                        memory.effects.remove(position);
                        if let Some(note) = note {
                            tracing::warn!(id = %job.call.id, note);
                        }
                    }
                    Verdict::Dead { reason } => {
                        memory.effects.remove(position);
                        tracing::error!(id = %job.call.id, reason, "effect given up");
                    }
                }
                Ok(())
            }
            Self::Postgres(pool) => {
                let mut tx = pool.begin().await?;
                // Only the holder of the lease may report, and only once.
                let ours = sqlx::query(
                    "SELECT id FROM outbox
                     WHERE id = $1 AND locked_by = $2 AND published_at IS NULL
                     FOR UPDATE",
                )
                .bind(job.call.id)
                .bind(claim.lease)
                .fetch_optional(&mut *tx)
                .await?;
                if ours.is_none() {
                    return Ok(());
                }
                let verdict = match concluded {
                    Err(verdict) => verdict,
                    Ok((event, data)) => {
                        // Undo a refused event, but keep the lock on the row.
                        sqlx::query("SAVEPOINT report").execute(&mut *tx).await?;
                        let reported = async {
                            let mut tree = lock_tree(&mut tx, job.call.instance_id).await?;
                            let sent = report(registry, &mut tree, job, &event, &data)?;
                            if sent {
                                save(&mut tx, &tree, job.call.id).await?;
                            }
                            Ok(sent)
                        }
                        .await;
                        match reported {
                            Ok(true) => Verdict::Done { note: None },
                            Ok(false) => ignored(&event),
                            // The lease expires and the effect runs again.
                            Err(Error::Storage(error)) => return Err(Error::Storage(error)),
                            Err(error) => {
                                sqlx::query("ROLLBACK TO SAVEPOINT report")
                                    .execute(&mut *tx)
                                    .await?;
                                Verdict::Dead {
                                    reason: format!("result `{event}` refused: {error}"),
                                }
                            }
                        }
                    }
                };
                let (published, failed, retry_at, note) = match verdict {
                    Verdict::Done { note } => (true, false, None, note),
                    Verdict::Retry { reason, at } => (false, false, Some(at), Some(reason)),
                    Verdict::Dead { reason } => (false, true, None, Some(reason)),
                };
                sqlx::query(
                    "UPDATE outbox
                     SET published_at = CASE WHEN $2 THEN NOW() END,
                         failed_at = CASE WHEN $3 THEN NOW() END,
                         next_retry_at = COALESCE($4, next_retry_at),
                         last_error = $5,
                         locked_at = NULL,
                         locked_by = NULL
                     WHERE id = $1",
                )
                .bind(job.call.id)
                .bind(published)
                .bind(failed)
                .bind(retry_at)
                .bind(note)
                .execute(&mut *tx)
                .await?;
                tx.commit().await?;
                Ok(())
            }
        }
    }

    /// Delivers one batch of due outbox entries and returns its size.
    pub async fn process_outbox_once(&self, dispatcher: &Dispatcher) -> Result<usize, Error> {
        let Self::Postgres(pool) = self else {
            return Ok(0);
        };
        let lease = Uuid::new_v4();
        // A single statement commits the lease before any network traffic.
        // The batch is small enough to finish well within the 5 minute lease.
        let rows = sqlx::query(
            "UPDATE outbox
             SET locked_at = NOW(), locked_by = $1, attempts = attempts + 1
             WHERE id IN (
                 SELECT id FROM outbox
                 WHERE target NOT LIKE 'effect:%'
                   AND published_at IS NULL
                   AND failed_at IS NULL
                   AND (locked_at IS NULL OR locked_at < NOW() - INTERVAL '5 minutes')
                   AND next_retry_at <= NOW()
                 ORDER BY next_retry_at ASC
                 FOR UPDATE SKIP LOCKED
                 LIMIT 10
             )
             RETURNING id, target, aggregate_id, aggregate_type, event_type, correlation_id,
                       payload, attempts",
        )
        .bind(lease)
        .fetch_all(pool)
        .await?;

        let processed = rows.len();
        for row in rows {
            let message = OutboxMessage {
                id: row.try_get("id")?,
                target: row.try_get("target")?,
                aggregate_id: row.try_get("aggregate_id")?,
                aggregate_type: row.try_get("aggregate_type")?,
                event_type: row.try_get("event_type")?,
                correlation_id: row.try_get("correlation_id")?,
                payload: row.try_get("payload")?,
            };
            let attempts: i32 = row.try_get("attempts")?;

            match dispatcher.dispatch(&message).await {
                Ok(()) => {
                    sqlx::query(
                        "UPDATE outbox
                         SET published_at = NOW(), locked_at = NULL, locked_by = NULL
                         WHERE id = $1 AND locked_by = $2",
                    )
                    .bind(message.id)
                    .bind(lease)
                    .execute(pool)
                    .await?;
                }
                Err(error) => {
                    let error = format!("{error:#}");
                    tracing::warn!(id = %message.id, attempts, %error, "outbox dispatch failed");
                    sqlx::query(
                        "UPDATE outbox
                         SET failed_at = CASE WHEN $3 THEN NOW() END,
                             next_retry_at = $4,
                             last_error = $5,
                             locked_at = NULL,
                             locked_by = NULL
                         WHERE id = $1 AND locked_by = $2",
                    )
                    .bind(message.id)
                    .bind(lease)
                    .bind(attempts >= MAX_OUTBOX_ATTEMPTS)
                    .bind(Utc::now() + backoff(attempts))
                    .bind(error)
                    .execute(pool)
                    .await?;
                }
            }
        }
        Ok(processed)
    }
}

async fn fire_timer(
    pool: &PgPool,
    registry: &Registry,
    id: Uuid,
    now: DateTime<Utc>,
) -> Result<(), Error> {
    let mut tx = pool.begin().await?;
    // The root lock serializes with events and with other replicas.
    let mut tree = lock_tree(&mut tx, id).await?;
    engine::fire_timeout(registry, &mut tree, id, now)?;
    save(&mut tx, &tree, Uuid::new_v4()).await?;
    tx.commit().await?;
    Ok(())
}

async fn lock_tree(tx: &mut Transaction<'_, Postgres>, id: Uuid) -> Result<Tree, Error> {
    let missing = || Error::NotFound(format!("instance {id} not found"));
    let root: Uuid = sqlx::query("SELECT root_id FROM instances WHERE id = $1")
        .bind(id)
        .fetch_optional(&mut **tx)
        .await?
        .ok_or_else(missing)?
        .try_get("root_id")?;
    sqlx::query("SELECT id FROM instances WHERE id = $1 FOR UPDATE")
        .bind(root)
        .execute(&mut **tx)
        .await?;
    let rows = sqlx::query("SELECT * FROM instances WHERE root_id = $1 ORDER BY created_at, id")
        .bind(root)
        .fetch_all(&mut **tx)
        .await?;
    Ok(Tree::new(
        rows.iter().map(instance).collect::<Result<Vec<_>, _>>()?,
    ))
}

async fn save(
    tx: &mut Transaction<'_, Postgres>,
    tree: &Tree,
    request_id: Uuid,
) -> Result<(), Error> {
    // Insertion order of the tree keeps parents ahead of their children.
    for (id, i) in &tree.instances {
        if !tree.changed.contains(id) {
            continue;
        }
        sqlx::query(
            "INSERT INTO instances
               (id, root_id, parent_id, machine, state, version, context, created_at, updated_at,
                due_at, key, entered_version)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9, $10, $11, $12)
             ON CONFLICT (id) DO UPDATE
             SET entered_version = $12, state = $5, version = $6, context = $7, updated_at = $9, due_at = $10",
        )
        .bind(i.id)
        .bind(i.root_id)
        .bind(i.parent_id)
        .bind(&i.machine)
        .bind(&i.state)
        .bind(i.version)
        .bind(Value::Object(i.context.clone()))
        .bind(i.created_at)
        .bind(i.updated_at)
        .bind(i.due_at)
        .bind(&i.key)
        .bind(i.entered_version)
        .execute(&mut **tx)
        .await
        .map_err(|error| match error.as_database_error() {
            Some(cause) if cause.constraint() == Some("idx_instances_key") => duplicate_key(i),
            _ => error.into(),
        })?;
    }
    for entry in &tree.history {
        let instance = &tree.instances[&entry.instance_id];
        let seq: i64 = sqlx::query(
            "INSERT INTO history
               (root_id, instance_id, machine, event, from_state, to_state, actor, data, occurred_at)
             VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)
             RETURNING seq",
        )
        .bind(instance.root_id)
        .bind(entry.instance_id)
        .bind(&entry.machine)
        .bind(&entry.event)
        .bind(&entry.from)
        .bind(&entry.to)
        .bind(&entry.actor)
        .bind(Value::Object(entry.data.clone()))
        .bind(entry.at)
        .fetch_one(&mut **tx)
        .await?
        .try_get("seq")?;

        // `seq` grows with every change of a tree, so consumers can order events.
        let payload = serde_json::json!({ "seq": seq, "change": entry, "instance": instance });
        for target in &entry.notify {
            sqlx::query(
                "INSERT INTO outbox
                   (id, aggregate_id, aggregate_type, event_type, payload, correlation_id, target)
                 VALUES ($1, $2, $3, $4, $5, $6, $7)",
            )
            .bind(Uuid::new_v4())
            .bind(entry.instance_id)
            .bind(&entry.machine)
            .bind(format!("{}.{}", entry.machine, entry.event))
            .bind(&payload)
            .bind(request_id)
            .bind(target)
            .execute(&mut **tx)
            .await?;
        }
    }
    for job in &tree.effects {
        sqlx::query(
            "INSERT INTO outbox
               (id, aggregate_id, aggregate_type, event_type, payload, correlation_id, target)
             VALUES ($1, $2, $3, $4, $5, $6, $7)",
        )
        .bind(job.call.id)
        .bind(job.call.instance_id)
        .bind(&job.call.machine)
        .bind(format!("{}.{}", job.call.machine, job.call.event))
        .bind(serde_json::to_value(job).context("cannot serialize effect")?)
        .bind(request_id)
        .bind(format!("effect:{}", job.call.effect))
        .execute(&mut **tx)
        .await?;
    }
    Ok(())
}

fn object(value: Value) -> Map<String, Value> {
    match value {
        Value::Object(map) => map,
        _ => Map::new(),
    }
}

fn instance(row: &PgRow) -> Result<Instance, Error> {
    Ok(Instance {
        id: row.try_get("id")?,
        root_id: row.try_get("root_id")?,
        parent_id: row.try_get("parent_id")?,
        machine: row.try_get("machine")?,
        key: row.try_get("key")?,
        state: row.try_get("state")?,
        version: row.try_get("version")?,
        entered_version: row.try_get("entered_version")?,
        context: object(row.try_get("context")?),
        due_at: row.try_get("due_at")?,
        created_at: row.try_get("created_at")?,
        updated_at: row.try_get("updated_at")?,
    })
}

fn history_entry(row: &PgRow) -> Result<HistoryEntry, Error> {
    Ok(HistoryEntry {
        instance_id: row.try_get("instance_id")?,
        machine: row.try_get("machine")?,
        event: row.try_get("event")?,
        from: row.try_get("from_state")?,
        to: row.try_get("to_state")?,
        actor: row.try_get("actor")?,
        data: object(row.try_get("data")?),
        at: row.try_get("occurred_at")?,
        notify: Vec::new(),
    })
}
