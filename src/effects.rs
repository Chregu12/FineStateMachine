//! Runs effects after their transition was stored and sends the result as the
//! next event. At-least-once: an effect may run again after a crash.
use std::sync::Arc;
use std::time::Duration;

use anyhow::{Context, Result};
use serde_json::{Map, Value};
use tokio::task::JoinSet;

use crate::cache::EffectCache;
use crate::definition::Registry;
use crate::dispatch::{signed_post, signing_key};
use crate::engine::Error;
use crate::extension::{EffectCall, EffectError, EffectResult, Outcome};
use crate::store::Store;

/// Must stay well below the lease of claimed outbox rows (5 minutes).
pub const MAX_EFFECT_TIME: Duration = Duration::from_secs(120);
const MAX_RESPONSE: usize = 1024 * 1024;

/// Runs one batch of due effects in parallel and returns its size.
pub async fn process_once(
    store: &Arc<Store>,
    registry: &Arc<Registry>,
    cache: Option<&EffectCache>,
) -> Result<usize, Error> {
    let claimed = store.claim_effects().await?;
    let count = claimed.len();
    let mut running = JoinSet::new();
    for claim in claimed {
        let (store, registry) = (Arc::clone(store), Arc::clone(registry));
        let cache = cache.cloned();
        running.spawn(async move {
            let result = execute(&registry, cache.as_ref(), claim.job.call.clone()).await;
            store.finish_effect(&registry, claim, result).await
        });
    }
    let mut outcome = Ok(count);
    while let Some(finished) = running.join_next().await {
        match finished {
            Ok(Ok(())) => {}
            Ok(Err(error)) => outcome = Err(error),
            Err(error) => outcome = Err(Error::Storage(error.into())),
        }
    }
    outcome
}

/// Runs the effect unless the cache knows its result from an earlier attempt.
pub async fn execute(
    registry: &Registry,
    cache: Option<&EffectCache>,
    call: EffectCall,
) -> EffectResult {
    let Some(cache) = cache else {
        return run(registry, call).await;
    };
    let id = call.id;
    if let Some(outcome) = cache.get(id).await {
        tracing::info!(%id, effect = %call.effect, "result known, effect not repeated");
        return Ok(outcome);
    }
    let result = run(registry, call).await;
    if let Ok(outcome) = &result {
        cache.put(id, outcome).await;
    }
    result
}

async fn run(registry: &Registry, call: EffectCall) -> EffectResult {
    let name = call.effect.clone();
    let Some(effect) = registry.extensions().effect(&name) else {
        return Err(EffectError::Retry(format!(
            "effect `{name}` is not registered"
        )));
    };
    // A task of its own contains panics. Dropping the set stops it.
    let mut task = JoinSet::new();
    task.spawn(async move { effect(call).await });
    match tokio::time::timeout(MAX_EFFECT_TIME, task.join_next()).await {
        Ok(Some(Ok(result))) => result,
        Ok(_) => Err(EffectError::Retry(format!(
            "effect `{name}` failed unexpectedly"
        ))),
        Err(_) => Err(EffectError::Retry(format!("effect `{name}` timed out"))),
    }
}

/// Calls another program, in whatever language, by HTTP POST.
///
/// Answers: 2xx with a JSON object (or nothing) is a success, 202 means the
/// result follows as an event via the API, 422 is a final failure with
/// `{"error": "…"}`; everything else is tried again.
#[derive(Debug, Clone)]
pub struct HttpEffect {
    client: reqwest::Client,
    url: String,
    token: Option<String>,
    key: Option<Vec<u8>>,
}

impl HttpEffect {
    /// `secret` signs requests as described by Standard Webhooks.
    pub fn new(
        url: &str,
        timeout: Duration,
        token: Option<String>,
        secret: Option<&str>,
    ) -> Result<Self> {
        Ok(Self {
            client: reqwest::Client::builder()
                .timeout(timeout)
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .context("failed to build HTTP client")?,
            url: reqwest::Url::parse(url)
                .context("the URL is not valid")?
                .to_string(),
            token,
            key: secret.map(signing_key).transpose()?,
        })
    }

    /// Runs the effect once.
    pub async fn call(self, call: EffectCall) -> EffectResult {
        let body = serde_json::to_vec(&call).context("cannot serialize call")?;
        let mut response = signed_post(
            &self.client,
            &self.url,
            self.token.as_deref(),
            self.key.as_deref(),
            &call.id.to_string(),
            body,
        )
        .await?;

        let status = response.status();
        if status == reqwest::StatusCode::ACCEPTED {
            return Ok(Outcome::Later);
        }
        if !status.is_success() && status != reqwest::StatusCode::UNPROCESSABLE_ENTITY {
            return Err(EffectError::Retry(format!("answered with status {status}")));
        }
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|error| error.without_url())
            .context("cannot read the answer")?
        {
            if body.len() + chunk.len() > MAX_RESPONSE {
                return Err(EffectError::Fail("the answer is too large".to_string()));
            }
            body.extend_from_slice(&chunk);
        }
        let answer = if body.is_empty() {
            Some(Map::new())
        } else {
            serde_json::from_slice(&body).ok()
        };
        if !status.is_success() {
            let reason = answer
                .as_ref()
                .and_then(|answer| answer.get("error"))
                .and_then(Value::as_str)
                .unwrap_or("rejected");
            return Err(EffectError::Fail(reason.to_string()));
        }
        answer
            .map(Outcome::Done)
            .ok_or_else(|| EffectError::Retry("the answer is not a JSON object".to_string()))
    }
}
