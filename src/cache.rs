//! Remembers results of effects in Redis for a while. If the server stops
//! after an effect worked but before the result reached the database, the next
//! attempt finds the result here instead of running the effect again.
use std::time::Duration;

use anyhow::{Context, Result};
use redis::aio::{ConnectionManager, ConnectionManagerConfig};
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use uuid::Uuid;

use crate::extension::Outcome;

/// Redis is close by; do not hold up effects if it hangs.
const TIMEOUT: Duration = Duration::from_secs(2);

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Stored {
    Done(Map<String, Value>),
    Later,
}

/// Connection to Redis with the time to live of entries.
#[derive(Clone)]
pub struct EffectCache {
    connection: ConnectionManager,
    ttl: Duration,
}

impl EffectCache {
    /// Fails if Redis cannot be reached, so a wrong address shows at start.
    pub async fn connect(url: &str, ttl: Duration) -> Result<Self> {
        // More than one rustls backend is linked, so `rediss://` needs an
        // explicit choice. An error means that one is installed already.
        let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
        let client = redis::Client::open(url).context("REDIS_URL is not valid")?;
        let config = ConnectionManagerConfig::new()
            .set_connection_timeout(Some(TIMEOUT))
            .set_response_timeout(Some(TIMEOUT))
            .set_number_of_retries(1);
        let connection = tokio::time::timeout(
            TIMEOUT * 3,
            ConnectionManager::new_with_config(client, config),
        )
        .await
        .context("Redis does not answer (check REDIS_URL)")?
        .context("cannot connect to Redis (check REDIS_URL)")?;
        Ok(Self { connection, ttl })
    }

    fn key(id: Uuid) -> String {
        format!("fsm:effect:{id}")
    }

    /// The remembered result, if any. Without Redis effects still run: then
    /// they are as safe as without a cache.
    pub async fn get(&self, id: Uuid) -> Option<Outcome> {
        let mut connection = self.connection.clone();
        let found: redis::RedisResult<Option<String>> = connection.get(Self::key(id)).await;
        let text = found
            .inspect_err(|error| tracing::warn!(%id, %error, "effect cache not readable"))
            .ok()??;
        match serde_json::from_str(&text) {
            Ok(Stored::Done(data)) => Some(Outcome::Done(data)),
            Ok(Stored::Later) => Some(Outcome::Later),
            Err(error) => {
                tracing::warn!(%id, %error, "invalid entry in the effect cache");
                None
            }
        }
    }

    /// Remembers a result; problems are only logged.
    pub async fn put(&self, id: Uuid, outcome: &Outcome) {
        let stored = match outcome {
            Outcome::Done(data) => Stored::Done(data.clone()),
            Outcome::Later => Stored::Later,
        };
        let mut connection = self.connection.clone();
        let written = async {
            let text = serde_json::to_string(&stored)?;
            let () = connection
                .set_ex(Self::key(id), text, self.ttl.as_secs())
                .await?;
            anyhow::Ok(())
        };
        if let Err(error) = written.await {
            tracing::warn!(%id, %error, "effect result not remembered");
        }
    }
}
