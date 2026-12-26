//! The running state machines without a server of their own, so that another
//! application can embed them.
use std::sync::Arc;

use anyhow::{bail, Result};
use axum::Router;
use tokio::sync::watch;
use tokio::task::JoinHandle;

use crate::auth::DematoAuth;
use crate::cache::EffectCache;
use crate::client::Client;
use crate::config::Config;
use crate::console;
use crate::definition::Registry;
use crate::dispatch::Dispatcher;
use crate::engine::Actor;
use crate::store::Store;
use crate::web::{router, AppState};
use crate::worker::run_worker;

/// Keeps the background work alive while anybody holds it.
pub(crate) struct Running {
    stop: watch::Sender<bool>,
}

/// Database, definitions and background work (timers, effects, events). Start
/// it with [`Fsm::start`](crate::Fsm::start).
///
/// The background work runs until [`shutdown`](Self::shutdown), or until the
/// service and all routers and clients made from it are dropped.
pub struct Service {
    store: Arc<Store>,
    registry: Arc<Registry>,
    state: AppState,
    allow_open: bool,
    running: Arc<Running>,
    worker: JoinHandle<()>,
}

impl Service {
    /// Connects to the database and starts the background work. For settings
    /// made in code; [`Fsm::start`](crate::Fsm::start) reads them as usual.
    pub async fn start(registry: Registry, config: Config) -> Result<Self> {
        let registry = Arc::new(registry);
        let store = Arc::new(match &config.database_url {
            Some(url) => {
                let store = Store::connect(url).await?;
                if config.auto_migrate {
                    store.migrate().await?;
                } else if !console::pending(&store).await?.is_empty() {
                    bail!("the database needs the command `migrate` first");
                }
                store
            }
            None => Store::memory(),
        });
        store.reconcile(&registry).await?;

        let cache = match &config.redis_url {
            Some(url) => Some(EffectCache::connect(url, config.cache_ttl).await?),
            None => None,
        };
        let dispatcher = config
            .outbox
            .as_ref()
            .map(|targets| Dispatcher::new(targets, registry.extensions()))
            .transpose()?;

        let (stop, stopped) = watch::channel(false);
        let worker = tokio::spawn(run_worker(
            Arc::clone(&store),
            Arc::clone(&registry),
            dispatcher,
            cache,
            config.retention,
            stopped,
        ));
        let running = Arc::new(Running { stop });
        let state = AppState::new(
            Arc::clone(&store),
            Arc::clone(&registry),
            config.auth,
            config.session_ttl_minutes,
            config.secure_cookie,
        )
        .keep(Arc::clone(&running));
        Ok(Self {
            store,
            registry,
            state,
            allow_open: config.allow_open,
            running,
            worker,
        })
    }

    /// API and UI below `prefix`, for example `/fsm`, to merge into the router
    /// of the application. An empty prefix puts them at the root.
    ///
    /// Refuses the auth mode `open`, because this crate cannot know who reaches
    /// the application; `DEMATO_ALLOW_INSECURE_OPEN=1` permits it.
    pub fn router(&self, prefix: &str) -> Result<Router> {
        if matches!(self.state.auth_mode(), DematoAuth::Open) && !self.allow_open {
            bail!(
                "auth mode `open` grants admin to everyone who reaches this application; \
                 configure auth.mode, or set DEMATO_ALLOW_INSECURE_OPEN=1 for development"
            );
        }
        let segments = prefix.strip_prefix('/').map(|rest| rest.split('/'));
        let valid = segments.is_some_and(|mut segments| {
            segments.all(|segment| {
                !segment.is_empty()
                    && segment
                        .chars()
                        .all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_')
            })
        });
        if prefix.is_empty() {
            return Ok(router(self.state.clone()));
        }
        if !valid {
            bail!("the prefix `{prefix}` must look like `/fsm`");
        }
        let nested = router(self.state.clone().below(prefix));
        Ok(Router::new().nest(prefix, nested))
    }

    /// Access from Rust on behalf of `actor`, whose roles the application
    /// decides.
    pub fn client(&self, actor: Actor) -> Client {
        Client {
            store: Arc::clone(&self.store),
            registry: Arc::clone(&self.registry),
            actor,
            _running: Arc::clone(&self.running),
        }
    }

    /// The loaded definitions.
    pub fn registry(&self) -> &Registry {
        &self.registry
    }

    /// Stops the background work and waits for what is in progress. Call it
    /// after the application stopped accepting requests.
    pub async fn shutdown(self) -> Result<()> {
        let _ = self.running.stop.send(true);
        self.worker.await?;
        Ok(())
    }

    /// The router of the own server, which has checked its address already.
    pub(crate) fn own_router(&self) -> Router {
        router(self.state.clone())
    }
}
