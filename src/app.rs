//! The server as a library: register functions with [`Fsm`], then `run`.
use std::future::Future;
use std::io::BufRead;
use std::path::{Path, PathBuf};

use crate::auth::{AuthenticatedUser, LoginRequest};
use crate::config::{database_url, Config, FileConfig};
use crate::console;
use crate::definition::Registry;
use crate::dispatch::OutboxMessage;
use crate::effects::HttpEffect;
use crate::extension::{Call, EffectCall, EffectResult, Extensions};
use crate::guide;
use crate::service::Service;
use crate::store::Store;
use anyhow::{bail, Context, Result};
use serde_json::{Map, Value};
use tracing_subscriber::EnvFilter;

/// The server with the functions a project adds to it.
#[derive(Debug, Default)]
pub struct Fsm {
    extensions: Extensions,
    problem: Option<anyhow::Error>,
}

impl Fsm {
    /// A server without own functions.
    pub fn new() -> Self {
        Self::default()
    }

    fn add(mut self, register: impl FnOnce(&mut Extensions) -> Result<()>) -> Self {
        if let Err(error) = register(&mut self.extensions) {
            self.problem.get_or_insert(error);
        }
        self
    }

    /// A condition for `when: [{ call: name }]`. Runs inside the transaction
    /// and to decide which events to offer: keep it fast and free of side
    /// effects. An error refuses the event with that message.
    pub fn guard<F>(self, name: &str, guard: F) -> Self
    where
        F: Fn(&Call) -> Result<bool, String> + Send + Sync + 'static,
    {
        self.add(|extensions| extensions.add_guard(name, guard))
    }

    /// A computation for `run: [name]`. Returns the context fields to change;
    /// `null` removes one. The same restrictions as for guards apply.
    pub fn action<F>(self, name: &str, action: F) -> Self
    where
        F: Fn(&Call) -> Result<Map<String, Value>, String> + Send + Sync + 'static,
    {
        self.add(|extensions| extensions.add_action(name, action))
    }

    /// A validation for `fields: { x: { type: string, check: name } }`.
    pub fn field_check<F>(self, name: &str, check: F) -> Self
    where
        F: Fn(&Value) -> Result<(), String> + Send + Sync + 'static,
    {
        self.add(|extensions| extensions.add_field_check(name, check))
    }

    /// Work outside the server for `effect: { call: name }`. It runs after the
    /// transition was stored, for at most two minutes, and possibly more than
    /// once with the same `id`.
    pub fn effect<F, Fut>(self, name: &str, effect: F) -> Self
    where
        F: Fn(EffectCall) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = EffectResult> + Send + 'static,
    {
        self.add(|extensions| extensions.add_effect(name, effect))
    }

    /// A receiver of change events for `notify: [name]`. Registering `default`
    /// replaces the webhook. Must return within seconds; errors are retried.
    pub fn target<F, Fut>(self, name: &str, target: F) -> Self
    where
        F: Fn(OutboxMessage) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<()>> + Send + 'static,
    {
        self.add(|extensions| extensions.add_target(name, target))
    }

    /// A way to log in for `auth.mode: name`, e.g. against a company directory.
    /// Return `None` for a wrong name or password; errors are logged and refuse
    /// the login. Clients with Basic auth cause a call per request. The limit
    /// is 20 seconds.
    pub fn login<F, Fut>(self, name: &str, login: F) -> Self
    where
        F: Fn(LoginRequest) -> Fut + Send + Sync + 'static,
        Fut: Future<Output = Result<Option<AuthenticatedUser>>> + Send + 'static,
    {
        self.add(|extensions| extensions.add_login(name, login))
    }

    /// Loads and checks definitions with the registered functions, for tests.
    pub fn registry(self, dir: &Path) -> Result<Registry> {
        match self.problem {
            Some(problem) => Err(problem),
            None => Registry::load_dir_with(dir, self.extensions),
        }
    }

    fn configured_registry(self, file: &FileConfig, dir: &Path) -> Result<Registry> {
        let configured = self.add(|extensions| add_http_effects(file, extensions));
        let targets = file.target_names(&configured.extensions);
        let registry = configured.registry(dir)?;
        registry.check_targets(&targets)?;
        Ok(registry)
    }

    /// Starts everything except the HTTP server, to embed the state machines in
    /// another application. Reads `fsm.yaml` and the environment like the
    /// server, but ignores the command line and leaves logging to the
    /// application. See [`Service`] for what to do with the result.
    pub async fn start(self) -> Result<Service> {
        let file = FileConfig::load()?;
        let registry = self.configured_registry(&file, &file.machines_dir())?;
        let config = Config::from_file(file, registry.extensions())?;
        Service::start(registry, config).await
    }

    /// Handles the command line; without arguments it starts the server.
    pub async fn run(self) -> Result<()> {
        let args: Vec<String> = std::env::args().skip(1).collect();
        let args: Vec<&str> = args.iter().map(String::as_str).collect();
        // These need neither configuration nor definitions.
        match args[..] {
            ["help" | "--help" | "-h" | "list"] => {
                print!("{}", console::HELP);
                return Ok(());
            }
            ["hash-password"] => return hash_password(),
            ["healthcheck"] => return healthcheck().await,
            ["guide"] => {
                print!("{}", guide::GUIDE);
                return Ok(());
            }
            ["schema"] => {
                print!("{}", Registry::json_schema());
                return Ok(());
            }
            ["migrate"] => return console::migrate(&database().await?).await,
            ["migrate:status"] => return console::migrate_status(&database().await?).await,
            ["queue:failed"] => return console::queue_failed(&database().await?).await,
            ["queue:retry"] => return console::queue_retry(&database().await?).await,
            []
            | ["serve" | "validate" | "machine:list"]
            | ["validate" | "graph" | "guide" | "make:machine", _]
            | ["copy", _, _] => {}
            _ => bail!("unknown command or wrong arguments\n\n{}", console::HELP),
        }

        let file = FileConfig::load()?;
        let dir = match args[..] {
            ["validate", dir] => PathBuf::from(dir),
            _ => file.machines_dir(),
        };
        // The first definition of a new project; there is nothing to load yet.
        if let (["make:machine", name], true) = (&args[..], is_empty(&dir)) {
            std::fs::create_dir_all(&dir)
                .with_context(|| format!("cannot create {}", dir.display()))?;
            let created = console::make_machine(&Registry::new([])?, &dir, name)?;
            println!("created {}", created.display());
            return Ok(());
        }
        let registry = self.configured_registry(&file, &dir)?;
        let created = match args[..] {
            ["validate", ..] => return console::validate(&registry),
            ["guide", name] => {
                let text = guide::describe(&registry, name)
                    .with_context(|| format!("unknown machine `{name}`"))?;
                print!("{text}");
                return Ok(());
            }
            ["graph", name] => return console::graph(&registry, name),
            ["machine:list"] => {
                console::list(&registry);
                return Ok(());
            }
            ["make:machine", name] => console::make_machine(&registry, &dir, name)?,
            ["copy", from, to] => console::copy(&registry, &dir, from, to)?,
            _ => return serve(file, registry).await,
        };
        println!("created {}", created.display());
        Ok(())
    }
}

/// Whether the directory is missing or has no files.
fn is_empty(dir: &Path) -> bool {
    match std::fs::read_dir(dir) {
        Ok(mut entries) => entries.next().is_none(),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

async fn database() -> Result<Store> {
    let url = database_url().context("DATABASE_URL is not set")?;
    Store::connect(&url).await
}

fn add_http_effects(file: &FileConfig, extensions: &mut Extensions) -> Result<()> {
    for (name, settings) in file.http_effects()? {
        let effect = HttpEffect::new(
            &settings.url,
            settings.timeout,
            settings.token,
            settings.secret.as_deref(),
        )
        .with_context(|| format!("effect `{name}`"))?;
        extensions.add_effect(&name, move |call| effect.clone().call(call))?;
    }
    Ok(())
}

/// Reads a password from stdin so it never appears in the process list.
fn hash_password() -> Result<()> {
    eprintln!("Enter password and press return (input is visible):");
    let mut line = String::new();
    std::io::stdin().lock().read_line(&mut line)?;
    let password = line.trim_end_matches(['\r', '\n']);
    if password.len() < 12 {
        bail!("password must have at least 12 characters");
    }
    println!("{}", crate::auth::hash_password(password)?);
    Ok(())
}

/// Used by the container health check.
async fn healthcheck() -> Result<()> {
    let port = FileConfig::load()?.listen()?.port();
    reqwest::get(format!("http://127.0.0.1:{port}/api/ready"))
        .await?
        .error_for_status()?;
    Ok(())
}

async fn serve(file: FileConfig, registry: Registry) -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();
    let config = Config::from_file(file, registry.extensions())?;
    let addr = config.addr;
    let mode = if config.database_url.is_some() {
        "postgres"
    } else {
        "demo"
    };
    let auth = config.auth.mode_name().to_string();
    let effect_cache = config.redis_url.is_some();
    let service = Service::start(registry, config).await?;
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("cannot listen on {addr}"))?;
    tracing::info!(
        addr = %listener.local_addr()?,
        mode,
        auth,
        effect_cache,
        machines = service.registry().iter().count(),
        "FineStateMachine is ready"
    );
    axum::serve(listener, service.own_router())
        .with_graceful_shutdown(shutdown_signal())
        .await?;
    service.shutdown().await
}

async fn shutdown_signal() {
    let interrupt = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        match signal(SignalKind::terminate()) {
            Ok(mut terminate) => {
                tokio::select! {
                    _ = interrupt => {}
                    _ = terminate.recv() => {}
                }
            }
            Err(error) => {
                tracing::error!(%error, "cannot listen for SIGTERM");
                let _ = interrupt.await;
            }
        }
    }
    #[cfg(not(unix))]
    let _ = interrupt.await;
}
