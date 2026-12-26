//! Authentication and authorization for DEMATO.
//!
//! Supported modes:
//! - open access
//! - local accounts from JSON configuration
//! - direct LDAP bind
//! - trusted headers from an upstream reverse proxy or SSO layer
//!
//! Roles are free-form names referenced by the machine definitions. `admin` may
//! do everything; every authenticated user may read.
use std::collections::BTreeMap;
use std::env;
use std::fs;
use std::path::Path;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use argon2::password_hash::phc::PasswordHash;
use argon2::{Argon2, PasswordHasher, PasswordVerifier};
use ldap3::{LdapConn, LdapConnSettings, Scope, SearchEntry};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

use crate::engine::ADMIN;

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

/// Login payload accepted by the DEMATO session login endpoint.
#[derive(Debug, Clone, Deserialize)]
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
    /// For mode `ldap_bind`.
    #[serde(default)]
    pub ldap_bind: Option<LdapBindAuthConfig>,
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

/// Direct LDAP bind configuration. Users are resolved first and then bound with
/// their own credentials. Groups can optionally be mapped to DEMATO roles.
#[derive(Debug, Clone, Deserialize)]
pub struct LdapBindAuthConfig {
    /// `ldaps://host:636`.
    pub url: String,
    /// DN of a user with `{username}` as placeholder; saves the search.
    #[serde(default)]
    pub bind_dn_template: Option<String>,
    /// Account that searches for users and groups.
    #[serde(default)]
    pub service_bind_dn: Option<String>,
    /// Its password.
    #[serde(default)]
    pub service_bind_password: Option<String>,
    /// Where to search for users.
    #[serde(default)]
    pub user_search_base: Option<String>,
    /// Filter that finds the user.
    #[serde(default = "default_user_filter")]
    pub user_filter: String,
    /// Attribute with the name to show.
    #[serde(default = "default_display_name_attribute")]
    pub display_name_attribute: String,
    /// Attribute of the user that lists groups.
    #[serde(default = "default_group_attribute")]
    pub group_attribute: String,
    /// Where to search for groups, if they are not listed at the user.
    #[serde(default)]
    pub group_search_base: Option<String>,
    /// Filter that finds the groups of the user.
    #[serde(default = "default_group_filter")]
    pub group_filter: String,
    /// Attribute with the name of a group.
    #[serde(default = "default_group_name_attribute")]
    pub group_name_attribute: String,
    /// Limit for connecting.
    #[serde(default = "default_ldap_timeout_seconds")]
    pub timeout_seconds: u64,
    /// Name reported by `whoami`.
    #[serde(default = "default_ldap_provider")]
    pub provider: String,
    /// Roles of every user.
    #[serde(default = "default_ldap_roles")]
    pub default_roles: Vec<String>,
    /// Additional roles by group.
    #[serde(default)]
    pub role_mappings: Vec<LdapRoleMapping>,
}

/// Maps LDAP groups to DEMATO roles.
#[derive(Debug, Clone, Deserialize)]
pub struct LdapRoleMapping {
    /// Full DN of the group.
    #[serde(default)]
    pub group_dn: Option<String>,
    /// Or its name.
    #[serde(default)]
    pub group_name: Option<String>,
    /// Roles for its members.
    pub roles: Vec<String>,
}

/// Trusted-header mode for deployments where LDAP/SSO happens upstream.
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
    /// Users log in with their LDAP password.
    LdapBind(LdapBindAuthConfig),
    /// A reverse proxy has authenticated the user.
    TrustedHeaders(TrustedHeaderAuthConfig),
}

impl DematoAuth {
    /// `file` holds accounts or LDAP settings; secrets for trusted headers
    /// come from the environment.
    pub fn from_settings(mode: &str, file: Option<&Path>) -> Result<Self> {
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
            "ldap_bind" => {
                let config = load_auth_config(file)?;
                let ldap_bind = config.ldap_bind.ok_or_else(|| {
                    anyhow!("DEMATO auth mode `ldap_bind` requires `ldap_bind` config")
                })?;
                Ok(Self::LdapBind(ldap_bind))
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
            other => bail!("unsupported DEMATO_AUTH_MODE `{other}`"),
        }
    }

    /// Name as in `auth.mode`.
    pub fn mode_name(&self) -> &'static str {
        match self {
            Self::Open => "open",
            Self::Local { .. } => "local",
            Self::LdapBind(_) => "ldap_bind",
            Self::TrustedHeaders(_) => "trusted_headers",
        }
    }

    /// Identifies the sender of a request without a session.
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
            Self::LdapBind(config) => {
                let Some((username, password)) = parse_basic_credentials(headers)? else {
                    return Err(AuthError::basic());
                };
                authenticate_ldap_login(config, &username, &password).map(Some)
            }
            Self::TrustedHeaders(config) => authenticate_trusted_headers(headers, config),
        }
    }

    /// Checks a login form or `POST /api/login`.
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
            Self::LdapBind(config) => authenticate_ldap_login(config, username, password),
            Self::TrustedHeaders(_) => Err(AuthError::login_unavailable(
                "trusted header mode expects upstream LDAP/SSO authentication",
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

fn authenticate_ldap_login(
    config: &LdapBindAuthConfig,
    username: &str,
    password: &str,
) -> Result<AuthenticatedUser, AuthError> {
    if username.trim().is_empty() || password.is_empty() {
        return Err(AuthError::unauthorized(
            "username and password are required",
        ));
    }

    let resolved =
        resolve_ldap_user(config, username).map_err(|error| ldap_failure("lookup", &error))?;
    let mut bind_conn = ldap_connect(config).map_err(|error| ldap_failure("connection", &error))?;

    bind_conn
        .simple_bind(&resolved.dn, password)
        .map_err(|_| AuthError::unauthorized("invalid username or password"))?
        .success()
        .map_err(|_| AuthError::unauthorized("invalid username or password"))?;

    let user_entry = if resolved.has_details() {
        resolved
    } else {
        fetch_user_details_from_dn(&mut bind_conn, config, &resolved.dn)
            .map_err(|error| ldap_failure("profile lookup", &error))?
    };

    let roles = map_ldap_roles(config, &user_entry.group_dns, &user_entry.group_names);
    Ok(AuthenticatedUser {
        username: username.to_string(),
        display_name: user_entry.display_name,
        roles,
        provider: config.provider.clone(),
    })
}

/// Directory details go to the log, not to the unauthenticated client.
fn ldap_failure(step: &str, error: &anyhow::Error) -> AuthError {
    tracing::warn!(step, error = %format!("{error:#}"), "ldap authentication failed");
    AuthError::unauthorized("authentication failed")
}

fn resolve_ldap_user(config: &LdapBindAuthConfig, username: &str) -> Result<ResolvedLdapUser> {
    if let Some(template) = &config.bind_dn_template {
        return Ok(ResolvedLdapUser {
            dn: template.replace("{username}", &escape_dn_value(username)),
            display_name: None,
            group_dns: Vec::new(),
            group_names: Vec::new(),
        });
    }

    let base = config
        .user_search_base
        .as_deref()
        .ok_or_else(|| anyhow!("ldap_bind requires either bind_dn_template or user_search_base"))?;
    let mut ldap = ldap_connect(config)?;

    if let Some(service_bind_dn) = &config.service_bind_dn {
        ldap.simple_bind(
            service_bind_dn,
            config.service_bind_password.as_deref().unwrap_or(""),
        )?
        .success()?;
    }

    let filter = config
        .user_filter
        .replace("{username}", &escape_filter_value(username));
    let attrs = vec![
        config.display_name_attribute.as_str(),
        config.group_attribute.as_str(),
    ];
    let (entries, _) = ldap
        .search(base, Scope::Subtree, &filter, attrs)?
        .success()?;
    let entry = entries
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("ldap user `{username}` not found"))?;
    let entry = SearchEntry::construct(entry);
    let dn = entry.dn.clone();
    let display_name = first_attribute(&entry, &config.display_name_attribute);
    let mut group_dns = attribute_values(&entry, &config.group_attribute);
    let mut group_names = group_dns
        .iter()
        .filter_map(|dn| cn_from_dn(dn))
        .collect::<Vec<_>>();

    if group_dns.is_empty() {
        if let Some(group_base) = &config.group_search_base {
            let filter = config
                .group_filter
                .replace("{user_dn}", &escape_filter_value(&dn))
                .replace("{username}", &escape_filter_value(username));
            let attrs = vec![config.group_name_attribute.as_str()];
            let (groups, _) = ldap
                .search(group_base, Scope::Subtree, &filter, attrs)?
                .success()?;
            for group in groups {
                let group = SearchEntry::construct(group);
                group_dns.push(group.dn.clone());
                if let Some(group_name) = first_attribute(&group, &config.group_name_attribute) {
                    group_names.push(group_name);
                }
            }
        }
    }

    Ok(ResolvedLdapUser {
        dn,
        display_name,
        group_dns,
        group_names,
    })
}

fn fetch_user_details_from_dn(
    ldap: &mut LdapConn,
    config: &LdapBindAuthConfig,
    user_dn: &str,
) -> Result<ResolvedLdapUser> {
    let attrs = vec![
        config.display_name_attribute.as_str(),
        config.group_attribute.as_str(),
    ];
    let (entries, _) = ldap
        .search(user_dn, Scope::Base, "(objectClass=*)", attrs)?
        .success()?;
    let entry = entries
        .into_iter()
        .next()
        .ok_or_else(|| anyhow!("ldap user entry `{user_dn}` not readable after bind"))?;
    let entry = SearchEntry::construct(entry);
    Ok(ResolvedLdapUser {
        dn: user_dn.to_string(),
        display_name: first_attribute(&entry, &config.display_name_attribute),
        group_dns: attribute_values(&entry, &config.group_attribute),
        group_names: attribute_values(&entry, &config.group_attribute)
            .into_iter()
            .filter_map(|dn| cn_from_dn(&dn))
            .collect(),
    })
}

fn map_ldap_roles(
    config: &LdapBindAuthConfig,
    group_dns: &[String],
    group_names: &[String],
) -> Vec<String> {
    let mut roles = Vec::new();

    for mapping in &config.role_mappings {
        let dn_match = mapping.group_dn.as_ref().is_some_and(|group_dn| {
            group_dns
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(group_dn))
        });
        let name_match = mapping.group_name.as_ref().is_some_and(|group_name| {
            group_names
                .iter()
                .any(|candidate| candidate.eq_ignore_ascii_case(group_name))
        });
        if dn_match || name_match {
            for role in &mapping.roles {
                if !roles.contains(role) {
                    roles.push(role.clone());
                }
            }
        }
    }

    if roles.is_empty() {
        for role in &config.default_roles {
            if !roles.contains(role) {
                roles.push(role.clone());
            }
        }
    }

    roles
}

fn ldap_connect(config: &LdapBindAuthConfig) -> Result<LdapConn> {
    // More than one rustls backend is linked, so ldaps needs an explicit
    // process default. An error only means one is already installed.
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let settings =
        LdapConnSettings::new().set_conn_timeout(Duration::from_secs(config.timeout_seconds));
    LdapConn::with_settings(settings, &config.url)
        .with_context(|| format!("failed to connect to LDAP at {}", config.url))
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

fn first_attribute(entry: &SearchEntry, key: &str) -> Option<String> {
    entry
        .attrs
        .get(key)
        .and_then(|values| values.first())
        .cloned()
}

fn attribute_values(entry: &SearchEntry, key: &str) -> Vec<String> {
    entry.attrs.get(key).cloned().unwrap_or_default()
}

fn cn_from_dn(dn: &str) -> Option<String> {
    dn.split(',')
        .find_map(|part| {
            part.trim()
                .strip_prefix("CN=")
                .or_else(|| part.trim().strip_prefix("cn="))
        })
        .map(ToOwned::to_owned)
}

fn escape_filter_value(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '*' => escaped.push_str("\\2a"),
            '(' => escaped.push_str("\\28"),
            ')' => escaped.push_str("\\29"),
            '\\' => escaped.push_str("\\5c"),
            '\0' => escaped.push_str("\\00"),
            _ => escaped.push(ch),
        }
    }
    escaped
}

fn escape_dn_value(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            ',' | '+' | '"' | '\\' | '<' | '>' | ';' | '=' | '#' => {
                escaped.push('\\');
                escaped.push(ch);
            }
            _ => escaped.push(ch),
        }
    }
    escaped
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
    "ldap-proxy".to_string()
}

fn default_secret_header() -> String {
    "x-demato-proxy-secret".to_string()
}

fn default_ldap_provider() -> String {
    "ldap-bind".to_string()
}

fn default_user_filter() -> String {
    "(uid={username})".to_string()
}

fn default_group_filter() -> String {
    "(member={user_dn})".to_string()
}

fn default_display_name_attribute() -> String {
    "displayName".to_string()
}

fn default_group_attribute() -> String {
    "memberOf".to_string()
}

fn default_group_name_attribute() -> String {
    "cn".to_string()
}

fn default_ldap_timeout_seconds() -> u64 {
    5
}

fn default_ldap_roles() -> Vec<String> {
    vec!["viewer".to_string()]
}

#[derive(Debug, Clone)]
struct ResolvedLdapUser {
    dn: String,
    display_name: Option<String>,
    group_dns: Vec<String>,
    group_names: Vec<String>,
}

impl ResolvedLdapUser {
    fn has_details(&self) -> bool {
        self.display_name.is_some() || !self.group_dns.is_empty() || !self.group_names.is_empty()
    }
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

    #[test]
    fn group_mapping_upgrades_roles() {
        let config = LdapBindAuthConfig {
            url: "ldap://directory.example.org".to_string(),
            bind_dn_template: Some("uid={username},ou=people,dc=example,dc=org".to_string()),
            service_bind_dn: None,
            service_bind_password: None,
            user_search_base: None,
            user_filter: default_user_filter(),
            display_name_attribute: default_display_name_attribute(),
            group_attribute: default_group_attribute(),
            group_search_base: None,
            group_filter: default_group_filter(),
            group_name_attribute: default_group_name_attribute(),
            timeout_seconds: default_ldap_timeout_seconds(),
            provider: default_ldap_provider(),
            default_roles: default_ldap_roles(),
            role_mappings: vec![LdapRoleMapping {
                group_dn: Some("cn=demato-admins,ou=groups,dc=example,dc=org".to_string()),
                group_name: None,
                roles: vec!["admin".to_string()],
            }],
        };

        let roles = map_ldap_roles(
            &config,
            &["cn=demato-admins,ou=groups,dc=example,dc=org".to_string()],
            &[],
        );
        assert_eq!(roles, vec!["admin".to_string()]);
    }
}
