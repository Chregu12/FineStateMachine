//! Runtime configuration: an optional YAML file, overridden by environment
//! variables. Secrets are only read from the environment.
use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};
use serde::Deserialize;

use crate::auth::DematoAuth;
use crate::definition::{identifier, parse_duration};
use crate::effects::MAX_EFFECT_TIME;
use crate::engine::DEFAULT_TARGET;
use crate::extension::Extensions;

const DEFAULT_FILE: &str = "fsm.yaml";

/// Content of `fsm.yaml`. Every value is optional and can be overridden by the
/// environment variable named in the comments of that file.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FileConfig {
    /// Address and port; default `127.0.0.1:3000`.
    pub listen: Option<String>,
    /// Directory with the definitions; default `machines`.
    pub machines_dir: Option<PathBuf>,
    /// Where change events go.
    pub outbox: OutboxFile,
    /// When technical data is deleted.
    pub retention: RetentionFile,
    /// Results of effects in Redis.
    pub cache: CacheFile,
    /// Effects provided by other programs.
    pub effects: BTreeMap<String, EffectFile>,
    /// Who may log in.
    pub auth: AuthFile,
    /// Browser sessions.
    pub session: SessionFile,
}

/// Delivery of change events.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct OutboxFile {
    /// Receives every change that names no other target.
    pub webhook_url: Option<String>,
    /// `log` only logs events, `off` disables the worker.
    pub mode: Option<String>,
    /// Additional targets that machines can name in `notify`.
    pub targets: BTreeMap<String, TargetFile>,
}

/// Other kinds of targets are registered with `Fsm::target`.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum TargetFile {
    /// HTTP POST, like the default target.
    Webhook {
        /// Address of the receiver.
        url: String,
    },
    /// Only writes to the log.
    Log {},
}

/// The Redis address may contain a password and comes from `REDIS_URL`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct CacheFile {
    /// How long results of effects are remembered; default `24h`.
    pub ttl: Option<String>,
}

/// An effect provided by another program.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case", deny_unknown_fields)]
pub enum EffectFile {
    /// Calls a program by HTTP POST; see `HttpEffect` for the answers.
    Http {
        /// Address of the program.
        url: String,
        /// Default 30s, at most 2m.
        timeout: Option<String>,
    },
}

/// An HTTP effect with its secrets from the environment.
#[derive(Debug)]
pub struct HttpEffectSettings {
    /// Address of the program.
    pub url: String,
    /// Limit for one call.
    pub timeout: std::time::Duration,
    /// Sent as bearer token.
    pub token: Option<String>,
    /// `whsec_…`, signs the calls.
    pub secret: Option<String>,
}

/// How long to keep technical data: a duration such as `30d`, or `off`.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct RetentionFile {
    /// Delivered events; default `30d`.
    pub outbox: Option<String>,
    /// Request ids; default `30d`.
    pub requests: Option<String>,
}

/// `None` keeps the data forever.
#[derive(Debug, Clone, Copy)]
pub struct Retention {
    /// Delivered events.
    pub outbox: Option<chrono::Duration>,
    /// Request ids; a repeated request is recognized for this long.
    pub requests: Option<chrono::Duration>,
}

impl RetentionFile {
    fn parse(&self) -> Result<Retention> {
        let parse = |value: &Option<String>| match value.as_deref().unwrap_or("30d") {
            "off" => Ok(None),
            text => parse_duration(text)
                .map(Some)
                .with_context(|| format!("retention: invalid duration `{text}`")),
        };
        Ok(Retention {
            outbox: parse(&self.outbox)?,
            requests: parse(&self.requests)?,
        })
    }
}

/// How users log in.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct AuthFile {
    /// `open`, `local`, `trusted_headers` or the name of a registered login.
    pub mode: Option<String>,
    /// File with accounts, see `auth.example.yaml`.
    pub file: Option<PathBuf>,
}

/// Browser sessions.
#[derive(Debug, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct SessionFile {
    /// Lifetime; default 480.
    pub ttl_minutes: Option<i64>,
    /// Send the cookie over HTTPS only; set it behind TLS.
    pub secure_cookie: Option<bool>,
}

impl FileConfig {
    /// Reads `FSM_CONFIG`, or `fsm.yaml` if it exists.
    pub fn load() -> Result<Self> {
        let path = match non_empty("FSM_CONFIG") {
            Some(path) => PathBuf::from(path),
            None if Path::new(DEFAULT_FILE).exists() => PathBuf::from(DEFAULT_FILE),
            None => return Ok(Self::default()),
        };
        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        serde_saphyr::from_str(&text).with_context(|| format!("invalid {}", path.display()))
    }

    /// Address to listen on.
    pub fn listen(&self) -> Result<SocketAddr> {
        non_empty("FSM_LISTEN")
            .or_else(|| self.listen.clone())
            .unwrap_or_else(|| "127.0.0.1:3000".to_string())
            .parse()
            .context("the listen address must be an ip:port pair")
    }

    /// Names that machine definitions may use in `notify`.
    pub fn target_names(&self, extensions: &Extensions) -> BTreeSet<String> {
        self.outbox
            .targets
            .keys()
            .chain(extensions.targets().keys())
            .cloned()
            .chain([DEFAULT_TARGET.to_string()])
            .collect()
    }

    /// Effects by HTTP including their secrets.
    pub fn http_effects(&self) -> Result<Vec<(String, HttpEffectSettings)>> {
        let read = |(name, effect): (&String, &EffectFile)| {
            let EffectFile::Http { url, timeout } = effect;
            configurable(name)?;
            let timeout = parse_duration(timeout.as_deref().unwrap_or("30s"))
                .and_then(|timeout| timeout.to_std().ok())
                .filter(|timeout| *timeout <= MAX_EFFECT_TIME)
                .context("`timeout` must be a duration of at most 2m")?;
            let settings = HttpEffectSettings {
                url: url.clone(),
                timeout,
                token: secret("EFFECT", name, "TOKEN"),
                secret: secret("EFFECT", name, "SECRET"),
            };
            anyhow::Ok((name.clone(), settings))
        };
        self.effects
            .iter()
            .map(|entry| read(entry).with_context(|| format!("effects: `{}`", entry.0)))
            .collect()
    }

    /// Directory with the definitions.
    pub fn machines_dir(&self) -> PathBuf {
        non_empty("FSM_MACHINES_DIR")
            .map(PathBuf::from)
            .or_else(|| self.machines_dir.clone())
            .unwrap_or_else(|| PathBuf::from("machines"))
    }
}

/// Destination of change events.
#[derive(Debug, Clone)]
pub enum OutboxTarget {
    /// Deliver events as HTTP POST requests.
    Webhook {
        /// Address of the receiver.
        url: String,
        /// Sent as bearer token.
        token: Option<String>,
        /// `whsec_…`; signs requests as described by Standard Webhooks.
        secret: Option<String>,
    },
    /// Only log events. Must be chosen explicitly.
    Log,
}

/// All settings after applying environment variables.
#[derive(Debug)]
pub struct Config {
    /// Address to listen on.
    pub addr: SocketAddr,
    /// `None` means in-memory demo mode.
    pub database_url: Option<String>,
    /// Apply pending migrations at start.
    pub auto_migrate: bool,
    /// `None` runs effects without remembering results.
    pub redis_url: Option<String>,
    /// How long results of effects are remembered.
    pub cache_ttl: std::time::Duration,
    /// Targets by name; `None` disables delivery in this process.
    pub outbox: Option<BTreeMap<String, OutboxTarget>>,
    /// When technical data is deleted.
    pub retention: Retention,
    /// Who may log in.
    pub auth: DematoAuth,
    /// Accept the auth mode `open` although others may reach the server.
    pub allow_open: bool,
    /// Lifetime of browser sessions.
    pub session_ttl_minutes: i64,
    /// Send the session cookie over HTTPS only.
    pub secure_cookie: bool,
}

impl Config {
    /// Combines file, environment and registered targets.
    pub fn from_file(file: FileConfig, extensions: &Extensions) -> Result<Self> {
        let addr = file.listen()?;

        let database_url = database_url();
        if database_url.is_none() && !flag("FSM_DEMO").unwrap_or(false) {
            bail!("DATABASE_URL is not set (use FSM_DEMO=1 for the in-memory demo)");
        }

        let mode = non_empty("FSM_OUTBOX_MODE").or_else(|| file.outbox.mode.clone());
        let url = non_empty("FSM_OUTBOX_WEBHOOK_URL").or_else(|| file.outbox.webhook_url.clone());
        let own_default = extensions.targets().contains_key(DEFAULT_TARGET);
        let just = |target| Some(BTreeMap::from([(DEFAULT_TARGET.to_string(), target)]));
        let mut outbox = match (mode.as_deref(), url) {
            _ if database_url.is_none() => None,
            (Some("off"), _) => None,
            // The project delivers events itself.
            _ if own_default && mode.as_deref() != Some("log") => Some(BTreeMap::new()),
            (Some("log"), _) => just(OutboxTarget::Log),
            (None | Some("webhook"), Some(url)) => just(OutboxTarget::Webhook {
                url,
                token: non_empty("FSM_OUTBOX_WEBHOOK_TOKEN"),
                secret: non_empty("FSM_OUTBOX_WEBHOOK_SECRET"),
            }),
            _ => bail!("configure outbox.webhook_url, or outbox.mode `log` or `off`"),
        };
        for (name, target) in &file.outbox.targets {
            configurable(name).context("outbox.targets")?;
            if name == DEFAULT_TARGET || extensions.targets().contains_key(name) {
                bail!("outbox.targets: `{name}` is already in use");
            }
            let Some(outbox) = &mut outbox else { continue };
            let target = match target {
                // `log` mode never sends anything.
                TargetFile::Webhook { url } if mode.as_deref() != Some("log") => {
                    OutboxTarget::Webhook {
                        url: url.clone(),
                        token: secret("TARGET", name, "TOKEN"),
                        secret: secret("TARGET", name, "SECRET"),
                    }
                }
                _ => OutboxTarget::Log,
            };
            outbox.insert(name.clone(), target);
        }

        if mode.as_deref() == Some("log") {
            if let Some(outbox) = &mut outbox {
                let names = extensions.targets().keys().cloned();
                outbox.extend(names.map(|name| (name, OutboxTarget::Log)));
            }
        }

        let auth_mode = non_empty("DEMATO_AUTH_MODE")
            .or_else(|| file.auth.mode.clone())
            .unwrap_or_else(|| "open".to_string());
        let auth_file = non_empty("DEMATO_AUTH_FILE")
            .map(PathBuf::from)
            .or_else(|| file.auth.file.clone());
        let allow_open = flag("DEMATO_ALLOW_INSECURE_OPEN").unwrap_or(false);
        let auth = DematoAuth::from_settings(&auth_mode, auth_file.as_deref(), extensions)?;
        if matches!(auth, DematoAuth::Open) && !addr.ip().is_loopback() && !allow_open {
            bail!(
                "auth mode `open` grants admin to everyone and is only allowed on loopback; \
                 configure auth.mode"
            );
        }

        let session_ttl_minutes = match non_empty("DEMATO_SESSION_TTL_MINUTES") {
            Some(value) => value
                .parse()
                .context("DEMATO_SESSION_TTL_MINUTES must be a number")?,
            None => file.session.ttl_minutes.unwrap_or(480),
        };
        if !(1..=10_080).contains(&session_ttl_minutes) {
            bail!("the session lifetime must be between 1 and 10080 minutes");
        }

        let cache_ttl = parse_duration(file.cache.ttl.as_deref().unwrap_or("24h"))
            .and_then(|ttl| ttl.to_std().ok())
            .context("cache.ttl must be a duration such as 24h")?;

        Ok(Self {
            addr,
            auto_migrate: flag("FSM_AUTO_MIGRATE").unwrap_or(true),
            redis_url: non_empty("REDIS_URL"),
            cache_ttl,
            database_url,
            outbox,
            retention: file.retention.parse()?,
            auth,
            allow_open,
            session_ttl_minutes,
            secure_cookie: flag("DEMATO_SESSION_SECURE")
                .or(file.session.secure_cookie)
                .unwrap_or(false),
        })
    }
}

/// Names in `fsm.yaml` are part of the names of environment variables.
fn configurable(name: &str) -> Result<()> {
    identifier(name)?;
    if name.contains('-') {
        bail!("`{name}` must not contain `-`");
    }
    Ok(())
}

fn secret(group: &str, name: &str, kind: &str) -> Option<String> {
    non_empty(&format!("FSM_{group}_{}_{kind}", name.to_uppercase()))
}

/// `DATABASE_URL`, if set.
pub fn database_url() -> Option<String> {
    non_empty("DATABASE_URL")
}

fn non_empty(name: &str) -> Option<String> {
    env::var(name).ok().filter(|value| !value.trim().is_empty())
}

fn flag(name: &str) -> Option<bool> {
    non_empty(name).map(|value| value == "1" || value.eq_ignore_ascii_case("true"))
}
