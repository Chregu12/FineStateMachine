//! Authentication and authorization for DEMATO.
//!
//! Supported modes:
//! - open access
//! - local accounts from the auth file
//! - trusted headers from an upstream reverse proxy or SSO layer
//! - a login registered with [`Fsm::login`](crate::Fsm::login), for any other
//!   user directory
//!
//! Roles are free-form names referenced by the machine definitions. `admin` may
//! do everything; every authenticated user may read.
use std::collections::BTreeMap;
use std::env;
use std::fmt;
use std::fs;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use argon2::password_hash::phc::PasswordHash;
use argon2::{Argon2, PasswordHasher, PasswordVerifier};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use crate::engine::ADMIN;
use crate::extension::{Extensions, Login};

/// Modes that are not registered logins.
pub(crate) const BUILT_IN: [&str; 3] = ["open", "local", "trusted_headers"];

/// Limit for one call of a registered login.
const LOGIN_TIMEOUT: Duration = Duration::from_secs(20);

/// Authenticated identity returned by DEMATO auth providers.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AuthenticatedUser {
    /// Login name; becomes the actor in the history.
    pub username: String,
    /// Name shown in the UI.
    pub display_name: Option<String>,
    /// Roles compared with the machine definitions.
    pub roles: Vec<String>,
    /// Which provider confirmed the user.
    pub provider: String,
}

impl AuthenticatedUser {
    /// For a registered login; the server fills in the provider.
    pub fn new<R: Into<String>>(
        username: impl Into<String>,
        roles: impl IntoIterator<Item = R>,
    ) -> Self {
        Self {
            username: username.into(),
            display_name: None,
            roles: roles.into_iter().map(Into::into).collect(),
            provider: String::new(),
        }
    }
}

/// Username and password from the login form, `POST /api/login` or Basic auth.
#[derive(Clone, Deserialize)]
pub struct LoginRequest {
    /// Login name.
    pub username: String,
    /// Password in plain text; use TLS.
    pub password: String,
}

/// Root YAML (or JSON) configuration for DEMATO auth providers.
#[derive(Debug, Clone, Deserialize)]
pub struct DematoAuthConfig {
    /// For mode `local`.
    #[serde(default)]
    pub local_accounts: Vec<LocalAccount>,
    /// For mode `trusted_headers`.
    #[serde(default)]
    pub trusted_headers: TrustedHeaderAuthConfig,
}

/// An account in the auth file.
#[derive(Debug, Clone, Deserialize)]
pub struct LocalAccount {
    /// Login name.
    pub username: String,
    /// Argon2id hash in PHC format, created with `finestatemachine hash-password`.
    pub password_hash: String,
    /// Name shown in the UI.
    #[serde(default)]
    pub display_name: Option<String>,
    /// Free-form names used in machine definitions; `admin` may do everything.
    pub roles: Vec<String>,
}

/// Trusted-header mode for deployments where the login happens upstream.
#[derive(Debug, Clone, Deserialize)]
pub struct TrustedHeaderAuthConfig {
    /// Header with the login name.
    #[serde(default = "default_user_header")]
    pub user_header: String,
    /// Header with the roles.
    #[serde(default = "default_roles_header")]
    pub roles_header: String,
    /// Header with the name to show.
    #[serde(default = "default_display_name_header")]
    pub display_name_header: String,
    /// Name reported by `whoami`.
    #[serde(default = "default_trusted_provider")]
    pub provider: String,
    /// Header with the shared secret.
    #[serde(default = "default_secret_header")]
    pub secret_header: String,
    /// Shared secret the reverse proxy must send; read from
    /// `DEMATO_TRUSTED_PROXY_SECRET`, never from the JSON file.
    #[serde(skip)]
    pub shared_secret: String,
}

impl Default for TrustedHeaderAuthConfig {
    fn default() -> Self {
        Self {
            user_header: default_user_header(),
            roles_header: default_roles_header(),
            display_name_header: default_display_name_header(),
            provider: default_trusted_provider(),
            secret_header: default_secret_header(),
            shared_secret: String::new(),
        }
    }
}

/// Active authentication strategy used by the DEMATO HTTP server.
#[derive(Debug, Clone)]
pub enum DematoAuth {
    /// Everybody is admin; only for local use.
    Open,
    /// Accounts from the auth file.
    Local {
        /// All accounts.
        accounts: Vec<LocalAccount>,
    },
    /// A reverse proxy has authenticated the user.
    TrustedHeaders(TrustedHeaderAuthConfig),
    /// A login the project registered.
    Registered(RegisteredLogin),
}

/// See [`Fsm::login`](crate::Fsm::login).
#[derive(Clone)]
pub struct RegisteredLogin {
    name: String,
    login: Login,
}

impl fmt::Debug for RegisteredLogin {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_tuple("RegisteredLogin").field(&self.name).finish()
    }
}

impl DematoAuth {
    /// `mode` is built in or the name of a registered login. `file` holds the
    /// accounts; the secret for trusted headers comes from the environment.
    pub fn from_settings(mode: &str, file: Option<&Path>, extensions: &Extensions) -> Result<Self> {
        match mode.to_ascii_lowercase().as_str() {
            "open" => Ok(Self::Open),
            "local" => {
                let config = load_auth_config(file)?;
                if config.local_accounts.is_empty() {
                    bail!("DEMATO auth mode `local` requires at least one local account");
                }
                for account in &config.local_accounts {
                    PasswordHash::new(&account.password_hash).map_err(|error| {
                        anyhow!(
                            "account `{}` has no valid password_hash: {error}",
                            account.username
                        )
                    })?;
                }
                Ok(Self::Local {
                    accounts: config.local_accounts,
                })
            }
            "trusted_headers" => {
                let config = load_auth_config(file)?;
                let mut trusted = config.trusted_headers;
                trusted.shared_secret = env::var("DEMATO_TRUSTED_PROXY_SECRET")
                    .ok()
                    .filter(|secret| secret.len() >= 32)
                    .context(
                        "trusted_headers needs DEMATO_TRUSTED_PROXY_SECRET (at least 32 characters)",
                    )?;
                Ok(Self::TrustedHeaders(trusted))
            }
            _ => match extensions.login(mode) {
                Some(login) => Ok(Self::Registered(RegisteredLogin {
                    name: mode.to_string(),
                    login,
                })),
                None => bail!(
                    "unsupported auth mode `{mode}`: use {} or a name registered with `Fsm::login`",
                    BUILT_IN.map(|name| format!("`{name}`")).join(", ")
                ),
            },
        }
    }

    /// Name as in `auth.mode`.
    pub fn mode_name(&self) -> &str {
        match self {
            Self::Open => "open",
            Self::Local { .. } => "local",
            Self::TrustedHeaders(_) => "trusted_headers",
            Self::Registered(registered) => &registered.name,
        }
    }

    /// Identifies the sender of a request without a session. Blocks: call it on
    /// a blocking thread of the Tokio runtime.
    pub fn authenticate_headers(
        &self,
        headers: &BTreeMap<String, String>,
    ) -> Result<Option<AuthenticatedUser>, AuthError> {
        match self {
            Self::Open => Ok(Some(open_user())),
            Self::Local { accounts } => {
                let Some((username, password)) = parse_basic_credentials(headers)? else {
                    return Err(AuthError::basic());
                };
                authenticate_local_credentials(&username, &password, accounts).map(Some)
            }
            Self::Registered(registered) => {
                let Some((username, password)) = parse_basic_credentials(headers)? else {
                    return Err(AuthError::basic());
                };
                registered.check(&username, &password).map(Some)
            }
            Self::TrustedHeaders(config) => authenticate_trusted_headers(headers, config),
        }
    }

    /// Checks a login form or `POST /api/login`. Blocks like
    /// [`authenticate_headers`](Self::authenticate_headers).
    pub fn authenticate_login(
        &self,
        username: &str,
        password: &str,
    ) -> Result<AuthenticatedUser, AuthError> {
        match self {
            Self::Open => Ok(open_user()),
            Self::Local { accounts } => {
                authenticate_local_credentials(username, password, accounts)
            }
            Self::Registered(registered) => registered.check(username, password),
            Self::TrustedHeaders(_) => Err(AuthError::login_unavailable(
                "trusted header mode expects a reverse proxy to authenticate the user",
            )),
        }
    }
}

/// Why a login was refused (HTTP 401).
#[derive(Debug, Clone, Serialize)]
pub struct AuthError {
    /// Text for the caller; does not reveal what was wrong.
    pub message: String,
    /// Value for `WWW-Authenticate`.
    pub challenge: Option<String>,
}

impl AuthError {
    fn unauthorized(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            challenge: None,
        }
    }

    /// Too many failures for this username.
    pub fn throttled() -> Self {
        Self::unauthorized("too many failed attempts, try again later")
    }

    fn basic() -> Self {
        Self {
            message: "authentication required".to_string(),
            challenge: Some("Basic realm=\"DEMATO\"".to_string()),
        }
    }

    fn forbidden() -> Self {
        Self {
            message: "forbidden".to_string(),
            challenge: None,
        }
    }

    fn trusted_headers() -> Self {
        Self {
            message: "trusted header authentication required".to_string(),
            challenge: None,
        }
    }

    fn login_unavailable(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            challenge: None,
        }
    }
}

/// Value of a cookie of the request.
pub fn parse_cookie(headers: &BTreeMap<String, String>, cookie_name: &str) -> Option<String> {
    let cookies = headers.get("cookie")?;
    cookies.split(';').find_map(|segment| {
        let (name, value) = segment.trim().split_once('=')?;
        (name.trim() == cookie_name).then(|| value.trim().to_string())
    })
}

fn open_user() -> AuthenticatedUser {
    AuthenticatedUser {
        username: "anonymous".to_string(),
        display_name: Some("Open Access".to_string()),
        roles: vec![ADMIN.to_string()],
        provider: "open".to_string(),
    }
}

/// Hashes a password for use as `password_hash` in the auth file.
/// Hash for `password_hash`, as printed by the `hash-password` command.
pub fn hash_password(password: &str) -> Result<String> {
    Argon2::default()
        .hash_password(password.as_bytes())
        .map(|hash| hash.to_string())
        .map_err(|error| anyhow!("failed to hash password: {error}"))
}

fn password_matches(password: &str, encoded: &str) -> bool {
    PasswordHash::new(encoded).is_ok_and(|hash| {
        Argon2::default()
            .verify_password(password.as_bytes(), &hash)
            .is_ok()
    })
}

fn authenticate_local_credentials(
    username: &str,
    password: &str,
    accounts: &[LocalAccount],
) -> Result<AuthenticatedUser, AuthError> {
    let invalid = || AuthError::unauthorized("invalid username or password");
    let account = accounts.iter().find(|account| account.username == username);
    // Verify against some hash even for unknown users, so timing does not
    // reveal which usernames exist.
    let hash = account
        .or_else(|| accounts.first())
        .map(|account| account.password_hash.as_str())
        .ok_or_else(invalid)?;
    let matches = password_matches(password, hash);
    let account = account.filter(|_| matches).ok_or_else(invalid)?;

    Ok(AuthenticatedUser {
        username: account.username.clone(),
        display_name: account.display_name.clone(),
        roles: account.roles.clone(),
        provider: "local".to_string(),
    })
}

fn authenticate_trusted_headers(
    headers: &BTreeMap<String, String>,
    config: &TrustedHeaderAuthConfig,
) -> Result<Option<AuthenticatedUser>, AuthError> {
    let secret = headers
        .get(&config.secret_header.to_ascii_lowercase())
        .ok_or_else(AuthError::trusted_headers)?;
    if config.shared_secret.is_empty()
        || !bool::from(secret.as_bytes().ct_eq(config.shared_secret.as_bytes()))
    {
        return Err(AuthError::trusted_headers());
    }
    let username = headers
        .get(&config.user_header.to_ascii_lowercase())
        .filter(|value| !value.trim().is_empty())
        .cloned()
        .ok_or_else(AuthError::trusted_headers)?;
    let display_name = headers
        .get(&config.display_name_header.to_ascii_lowercase())
        .filter(|value| !value.trim().is_empty())
        .cloned();
    let roles_value = headers
        .get(&config.roles_header.to_ascii_lowercase())
        .cloned()
        .unwrap_or_else(|| "viewer".to_string());
    let roles = parse_roles(&roles_value).map_err(|_| AuthError::forbidden())?;
    if roles.is_empty() {
        return Err(AuthError::forbidden());
    }

    Ok(Some(AuthenticatedUser {
        username,
        display_name,
        roles,
        provider: config.provider.clone(),
    }))
}

impl RegisteredLogin {
    fn check(&self, username: &str, password: &str) -> Result<AuthenticatedUser, AuthError> {
        // Many directories accept an empty password as an anonymous login.
        if username.trim().is_empty() || password.is_empty() {
            return Err(AuthError::unauthorized(
                "username and password are required",
            ));
        }
        let request = LoginRequest {
            username: username.to_string(),
            password: password.to_string(),
        };
        let login = Arc::clone(&self.login);
        // A task of its own, so that a panic in the login ends only the task.
        let runtime = tokio::runtime::Handle::current();
        let answer = runtime.block_on(runtime.spawn(async move {
            tokio::time::timeout(LOGIN_TIMEOUT, async move { login(request).await }).await
        }));
        let result = match answer {
            Ok(Ok(result)) => result,
            Ok(Err(_)) => Err(anyhow!("no answer within {LOGIN_TIMEOUT:?}")),
            Err(error) => Err(anyhow!("the login function failed: {error}")),
        };
        match result {
            Ok(Some(user)) => Ok(AuthenticatedUser {
                provider: self.name.clone(),
                ..user
            }),
            Ok(None) => Err(AuthError::unauthorized("invalid username or password")),
            Err(error) => {
                // Details go to the log, not to the unauthenticated client.
                tracing::warn!(login = self.name, error = %format!("{error:#}"), "login failed");
                Err(AuthError::unauthorized("authentication failed"))
            }
        }
    }
}

fn load_auth_config(path: Option<&Path>) -> Result<DematoAuthConfig> {
    let path = path.context("this auth mode needs an auth file (auth.file or DEMATO_AUTH_FILE)")?;
    let content = fs::read_to_string(path)
        .with_context(|| format!("failed to read auth config from {}", path.display()))?;
    let config: DematoAuthConfig = serde_saphyr::from_str(&content)
        .with_context(|| format!("failed to parse auth config from {}", path.display()))?;
    Ok(config)
}

/// Username of a Basic `Authorization` header value, without verifying it.
pub fn basic_username(authorization: &str) -> Option<String> {
    let headers = BTreeMap::from([("authorization".to_string(), authorization.to_string())]);
    parse_basic_credentials(&headers)
        .ok()
        .flatten()
        .map(|(username, _)| username)
}

fn parse_basic_credentials(
    headers: &BTreeMap<String, String>,
) -> Result<Option<(String, String)>, AuthError> {
    let Some(authorization) = headers.get("authorization") else {
        return Ok(None);
    };
    let encoded = authorization
        .strip_prefix("Basic ")
        .or_else(|| authorization.strip_prefix("basic "))
        .ok_or_else(AuthError::basic)?;
    let decoded = decode_basic(encoded).map_err(|_| AuthError::basic())?;
    let (username, password) = decoded.split_once(':').ok_or_else(AuthError::basic)?;
    Ok(Some((username.to_string(), password.to_string())))
}

fn parse_roles(value: &str) -> Result<Vec<String>> {
    let mut roles = Vec::new();
    for raw in value.split(',') {
        let role = raw.trim().to_ascii_lowercase();
        if role.is_empty() {
            continue;
        }
        if !role
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        {
            return Err(anyhow!("invalid role name `{role}`"));
        }
        if !roles.contains(&role) {
            roles.push(role);
        }
    }
    Ok(roles)
}

fn decode_basic(encoded: &str) -> Result<String> {
    let bytes = decode_base64(encoded)?;
    String::from_utf8(bytes).context("basic auth payload was not valid UTF-8")
}

fn decode_base64(value: &str) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    let mut buffer: u32 = 0;
    let mut bits = 0u8;

    for ch in value.chars().filter(|ch| !ch.is_whitespace()) {
        if ch == '=' {
            break;
        }
        let sextet = base64_value(ch).ok_or_else(|| anyhow!("invalid base64 character `{ch}`"))?;
        buffer = (buffer << 6) | u32::from(sextet);
        bits += 6;
        while bits >= 8 {
            bits -= 8;
            output.push(((buffer >> bits) & 0xff) as u8);
        }
    }

    Ok(output)
}

fn base64_value(ch: char) -> Option<u8> {
    match ch {
        'A'..='Z' => Some((ch as u8) - b'A'),
        'a'..='z' => Some((ch as u8) - b'a' + 26),
        '0'..='9' => Some((ch as u8) - b'0' + 52),
        '+' => Some(62),
        '/' => Some(63),
        _ => None,
    }
}

fn default_user_header() -> String {
    "x-demato-user".to_string()
}

fn default_roles_header() -> String {
    "x-demato-roles".to_string()
}

fn default_display_name_header() -> String {
    "x-demato-display-name".to_string()
}

fn default_trusted_provider() -> String {
    "proxy".to_string()
}

fn default_secret_header() -> String {
    "x-demato-proxy-secret".to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_base64_basic_auth_payload() {
        let decoded = decode_basic("c3VwcG9ydDpzZWNyZXQ=").unwrap();
        assert_eq!(decoded, "support:secret");
    }

    #[test]
    fn parses_cookie_value() {
        let headers = BTreeMap::from([(
            "cookie".to_string(),
            "foo=bar; demato_session=abc123; hello=world".to_string(),
        )]);
        assert_eq!(
            parse_cookie(&headers, "demato_session").as_deref(),
            Some("abc123")
        );
    }

    #[test]
    fn local_login_accepts_valid_credentials() {
        let auth = DematoAuth::Local {
            accounts: vec![LocalAccount {
                username: "support".to_string(),
                password_hash: hash_password("secret").unwrap(),
                display_name: Some("Support".to_string()),
                roles: vec!["operator".to_string()],
            }],
        };
        let user = auth.authenticate_login("support", "secret").unwrap();
        assert_eq!(user.username, "support");
        assert_eq!(user.roles, vec!["operator".to_string()]);
    }

    #[test]
    fn trusted_header_auth_parses_roles() {
        let auth = DematoAuth::TrustedHeaders(TrustedHeaderAuthConfig {
            shared_secret: "proxy-secret".to_string(),
            ..TrustedHeaderAuthConfig::default()
        });
        let headers = BTreeMap::from([
            (
                "x-demato-proxy-secret".to_string(),
                "proxy-secret".to_string(),
            ),
            ("x-demato-user".to_string(), "alice".to_string()),
            ("x-demato-roles".to_string(), "viewer,operator".to_string()),
        ]);

        let user = auth.authenticate_headers(&headers).unwrap().unwrap();
        assert_eq!(user.username, "alice");
        assert_eq!(
            user.roles,
            vec!["viewer".to_string(), "operator".to_string()]
        );
    }

    #[test]
    fn trusted_header_auth_rejects_requests_without_proxy_secret() {
        let auth = DematoAuth::TrustedHeaders(TrustedHeaderAuthConfig {
            shared_secret: "proxy-secret".to_string(),
            ..TrustedHeaderAuthConfig::default()
        });
        let headers = BTreeMap::from([
            ("x-demato-user".to_string(), "mallory".to_string()),
            ("x-demato-roles".to_string(), "admin".to_string()),
        ]);
        assert!(auth.authenticate_headers(&headers).is_err());
    }

    #[test]
    fn local_login_rejects_wrong_password_and_unknown_user() {
        let auth = DematoAuth::Local {
            accounts: vec![LocalAccount {
                username: "support".to_string(),
                password_hash: hash_password("secret").unwrap(),
                display_name: None,
                roles: vec!["operator".to_string()],
            }],
        };
        assert!(auth.authenticate_login("support", "wrong").is_err());
        assert!(auth.authenticate_login("nobody", "secret").is_err());
    }
}
