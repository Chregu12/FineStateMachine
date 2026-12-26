//! Delivery of outbox entries to the outside world (at-least-once).
use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{bail, Context, Result};
use base64::engine::general_purpose::STANDARD as BASE64;
use base64::Engine as _;
use hmac::{Hmac, Mac};
use serde::Serialize;
use sha2::Sha256;
use uuid::Uuid;

use crate::config::OutboxTarget;
use crate::extension::Extensions;

/// A change event as receivers get it.
#[derive(Debug, Clone, Serialize)]
pub struct OutboxMessage {
    /// Stable across retries; consumers use it to deduplicate.
    pub id: Uuid,
    /// Outbox target it is meant for.
    #[serde(skip)]
    pub target: String,
    /// Instance that changed.
    pub aggregate_id: Uuid,
    /// Its machine.
    pub aggregate_type: String,
    /// `<machine>.<event>`.
    pub event_type: String,
    /// `request_id` of the write that caused the change.
    pub correlation_id: Option<Uuid>,
    /// `seq` (for ordering), `change` (history entry) and `instance`.
    pub payload: serde_json::Value,
}

/// Sends each message to the target it names.
#[derive(Clone)]
pub struct Dispatcher {
    targets: BTreeMap<String, Target>,
}

#[derive(Clone)]
enum Target {
    Custom(crate::extension::Target),
    Log,
    Webhook {
        client: reqwest::Client,
        url: String,
        token: Option<String>,
        key: Option<Vec<u8>>,
    },
}

/// Decodes a `whsec_` secret (24 to 64 random bytes, base64).
pub(crate) fn signing_key(secret: &str) -> Result<Vec<u8>> {
    let encoded = secret
        .strip_prefix("whsec_")
        .context("the webhook secret must start with `whsec_`")?;
    let key = BASE64
        .decode(encoded)
        .context("the webhook secret is not valid base64")?;
    if !(24..=64).contains(&key.len()) {
        bail!("the webhook secret must decode to 24 to 64 bytes");
    }
    Ok(key)
}

/// The `webhook-signature` value of the Standard Webhooks specification.
pub fn sign(key: &[u8], id: &str, timestamp: i64, body: &[u8]) -> Result<String> {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).context("invalid signing key")?;
    mac.update(format!("{id}.{timestamp}.").as_bytes());
    mac.update(body);
    Ok(format!("v1,{}", BASE64.encode(mac.finalize().into_bytes())))
}

impl Dispatcher {
    /// Configured targets plus those registered by the project; a configured
    /// one wins, which `log` mode uses to send nothing.
    pub fn new(targets: &BTreeMap<String, OutboxTarget>, extensions: &Extensions) -> Result<Self> {
        let mut all: BTreeMap<String, Target> = extensions
            .targets()
            .iter()
            .map(|(name, target)| (name.clone(), Target::Custom(Arc::clone(target))))
            .collect();
        for (name, target) in targets {
            let target = Target::new(target).with_context(|| format!("outbox target `{name}`"))?;
            all.insert(name.clone(), target);
        }
        Ok(Self { targets: all })
    }

    /// Delivers one message; an error means try again.
    pub async fn dispatch(&self, message: &OutboxMessage) -> Result<()> {
        self.targets
            .get(&message.target)
            .with_context(|| format!("outbox target `{}` is not configured", message.target))?
            .send(message)
            .await
    }
}

/// POSTs JSON, signed as described by Standard Webhooks if there is a key.
pub(crate) async fn signed_post(
    client: &reqwest::Client,
    url: &str,
    token: Option<&str>,
    key: Option<&[u8]>,
    id: &str,
    body: Vec<u8>,
) -> Result<reqwest::Response> {
    let mut request = client
        .post(url)
        .header("Content-Type", "application/json")
        .header("Idempotency-Key", id);
    // Sign exactly the bytes that are sent.
    if let Some(key) = key {
        let timestamp = chrono::Utc::now().timestamp();
        request = request
            .header("webhook-id", id)
            .header("webhook-timestamp", timestamp.to_string())
            .header("webhook-signature", sign(key, id, timestamp, &body)?);
    }
    if let Some(token) = token {
        request = request.bearer_auth(token);
    }
    request
        .body(body)
        .send()
        .await
        .map_err(|error| error.without_url())
        .context("HTTP request failed")
}

/// Limit for targets registered by the project; a batch has to finish within
/// the lease of its rows.
const CUSTOM_TARGET_TIME: Duration = Duration::from_secs(20);

impl Target {
    fn new(target: &OutboxTarget) -> Result<Self> {
        Ok(match target {
            OutboxTarget::Log => Self::Log,
            OutboxTarget::Webhook { url, token, secret } => Self::Webhook {
                client: reqwest::Client::builder()
                    .timeout(Duration::from_secs(10))
                    .redirect(reqwest::redirect::Policy::none())
                    .build()
                    .context("failed to build webhook client")?,
                url: reqwest::Url::parse(url)
                    .context("the webhook URL is not valid")?
                    .to_string(),
                token: token.clone(),
                key: secret.as_deref().map(signing_key).transpose()?,
            },
        })
    }

    async fn send(&self, message: &OutboxMessage) -> Result<()> {
        match self {
            Self::Custom(target) => {
                // A task of its own contains panics; dropping the set stops it.
                let mut task = tokio::task::JoinSet::new();
                task.spawn(target(message.clone()));
                tokio::time::timeout(CUSTOM_TARGET_TIME, task.join_next())
                    .await
                    .context("the target took too long")?
                    .context("the target did not run")?
                    .context("the target failed unexpectedly")?
            }
            Self::Log => {
                tracing::info!(
                    id = %message.id,
                    target = %message.target,
                    event_type = %message.event_type,
                    aggregate_id = %message.aggregate_id,
                    "outbox event"
                );
                Ok(())
            }
            Self::Webhook {
                client,
                url,
                token,
                key,
            } => {
                let body = serde_json::to_vec(message).context("cannot serialize event")?;
                let id = message.id.to_string();
                let status = signed_post(client, url, token.as_deref(), key.as_deref(), &id, body)
                    .await?
                    .status();
                if !status.is_success() {
                    bail!("webhook answered with status {status}");
                }
                Ok(())
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Expected value computed independently with Python's `hmac` module.
    #[test]
    fn signs_like_standard_webhooks() {
        let key = signing_key("whsec_MDEyMzQ1Njc4OWFiY2RlZjAxMjM0NTY3").unwrap();
        assert_eq!(
            sign(&key, "msg_1", 1_700_000_000, b"{}").unwrap(),
            "v1,DjijpYnPcWcWSiPdvC93sCoKwGNWcH97A32JApk39OU="
        );
        assert!(signing_key("whsec_dG9vc2hvcnQ=").is_err());
        assert!(signing_key("plain").is_err());
    }
}
