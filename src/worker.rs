//! Background work: state timeouts, effects, outbox delivery and cleanup.
//! Each runs in its own loop, so a slow one does not hold up the others.
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::watch;

use crate::cache::EffectCache;
use crate::config::Retention;
use crate::definition::Registry;
use crate::dispatch::Dispatcher;
use crate::effects;
use crate::engine::Error;
use crate::store::Store;

const POLL: Duration = Duration::from_secs(1);
const CLEANUP_INTERVAL: Duration = Duration::from_secs(3_600);

/// Runs until `shutdown` changes. Without a dispatcher no outbox events are
/// delivered; everything else still happens.
pub async fn run_worker(
    store: Arc<Store>,
    registry: Arc<Registry>,
    dispatcher: Option<Dispatcher>,
    cache: Option<EffectCache>,
    retention: Retention,
    shutdown: watch::Receiver<bool>,
) {
    tokio::join!(
        repeat("timers", POLL, shutdown.clone(), || async {
            Ok(store.process_timers_once(&registry).await? > 0)
        }),
        repeat("effects", POLL, shutdown.clone(), || async {
            Ok(effects::process_once(&store, &registry, cache.as_ref()).await? > 0)
        }),
        async {
            if let Some(dispatcher) = &dispatcher {
                repeat("outbox", POLL, shutdown.clone(), || async {
                    Ok(store.process_outbox_once(dispatcher).await? > 0)
                })
                .await;
            }
        },
        repeat("cleanup", CLEANUP_INTERVAL, shutdown.clone(), || {
            store.cleanup_once(&retention)
        }),
    );
}

/// Calls `step` until shutdown and pauses for `idle` when it reports no more
/// work. Errors, for example a database restart, are logged and retried.
async fn repeat<F, Fut>(
    name: &str,
    idle: Duration,
    mut shutdown: watch::Receiver<bool>,
    mut step: F,
) where
    F: FnMut() -> Fut,
    Fut: Future<Output = Result<bool, Error>>,
{
    let mut failures = 0u32;
    while !*shutdown.borrow() {
        let pause = match step().await {
            Ok(more) => {
                failures = 0;
                if more {
                    Duration::from_millis(100)
                } else {
                    idle
                }
            }
            Err(error) => {
                failures = failures.saturating_add(1);
                tracing::error!(name, %error, failures, "background work failed");
                Duration::from_secs(2u64.saturating_pow(failures.min(6)))
            }
        };
        tokio::select! {
            _ = tokio::time::sleep(pause) => {}
            changed = shutdown.changed() => {
                if changed.is_err() {
                    break;
                }
            }
        }
    }
}
