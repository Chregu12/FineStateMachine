//! Using the state machines from Rust, without HTTP.
use std::sync::Arc;

use serde_json::{Map, Value};
use uuid::Uuid;

use crate::definition::Registry;
use crate::engine::{self, Actor, Error, Instance, NewInstance, Offer};
use crate::service::Running;
use crate::store::{Command, Detail, Filter, Store};

/// Creates instances and sends events on behalf of one [`Actor`]. The same
/// rules apply as for the HTTP API, including roles. Get one from
/// [`Service::client`](crate::Service::client); cloning is cheap.
#[derive(Clone)]
pub struct Client {
    pub(crate) store: Arc<Store>,
    pub(crate) registry: Arc<Registry>,
    pub(crate) actor: Actor,
    pub(crate) _running: Arc<Running>,
}

impl Client {
    /// Creates a root instance. `context` is a JSON object with its fields.
    pub async fn create(&self, machine: &str, context: Value) -> Result<Detail, Error> {
        let instance = NewInstance {
            machine: machine.to_string(),
            context: object(context)?,
            children: Vec::new(),
        };
        let command = Command::Create {
            parent: None,
            instance,
        };
        self.write(Uuid::new_v4(), command).await
    }

    /// Sends an event. `data` is a JSON object, `json!({})` if there is none.
    pub async fn fire(&self, id: Uuid, event: &str, data: Value) -> Result<Detail, Error> {
        let command = Command::Fire {
            id,
            event: event.to_string(),
            data: object(data)?,
            expected_version: None,
        };
        self.write(Uuid::new_v4(), command).await
    }

    /// Like [`fire`](Self::fire), with the business key instead of the id.
    pub async fn fire_by_key(
        &self,
        machine: &str,
        key: &str,
        event: &str,
        data: Value,
    ) -> Result<Detail, Error> {
        let id = self.store.find(machine, key).await?;
        self.fire(id, event, data).await
    }

    /// Every kind of write. The same `request_id` is executed only once, so a
    /// caller that may run twice should keep it instead of creating a new one.
    pub async fn write(&self, request_id: Uuid, command: Command) -> Result<Detail, Error> {
        let id = self
            .store
            .write(&self.registry, request_id, command, &self.actor)
            .await?;
        self.store.detail(id).await
    }

    /// An instance with its tree and history.
    pub async fn get(&self, id: Uuid) -> Result<Detail, Error> {
        self.store.detail(id).await
    }

    /// Like [`get`](Self::get), with the business key instead of the id.
    pub async fn get_by_key(&self, machine: &str, key: &str) -> Result<Detail, Error> {
        self.store
            .detail(self.store.find(machine, key).await?)
            .await
    }

    /// Instances, most recently changed first.
    pub async fn list(&self, filter: &Filter) -> Result<Vec<Instance>, Error> {
        self.store.list(filter).await
    }

    /// The events the actor may send to this instance right now.
    pub fn available(&self, instance: &Instance) -> Vec<Offer<'_>> {
        engine::available(&self.registry, instance, &self.actor)
    }
}

fn object(value: Value) -> Result<Map<String, Value>, Error> {
    match value {
        Value::Object(map) => Ok(map),
        _ => Err(Error::Invalid("a JSON object is expected".to_string())),
    }
}
