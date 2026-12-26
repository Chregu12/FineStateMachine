//! In-memory browser sessions and throttling of failed logins.
use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, MutexGuard, PoisonError};
use std::time::{Duration as StdDuration, Instant};

use axum::http::HeaderMap;
use chrono::{DateTime, Duration, Utc};
use uuid::Uuid;

use crate::auth::{parse_cookie, AuthenticatedUser};

const COOKIE: &str = "demato_session";
const MAX_FAILURES: u32 = 5;
const LOCKOUT: StdDuration = StdDuration::from_secs(300);

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // The guarded maps stay consistent even if a holder panicked.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

pub struct SessionStore {
    ttl_minutes: i64,
    secure: bool,
    sessions: Mutex<BTreeMap<String, (AuthenticatedUser, DateTime<Utc>)>>,
}

impl SessionStore {
    pub fn new(ttl_minutes: i64, secure: bool) -> Self {
        Self {
            ttl_minutes,
            secure,
            sessions: Mutex::default(),
        }
    }

    /// Creates a session and returns the `Set-Cookie` value.
    pub fn create(&self, user: AuthenticatedUser, path: &str) -> String {
        let token = Uuid::new_v4().to_string();
        let now = Utc::now();
        let mut sessions = lock(&self.sessions);
        sessions.retain(|_, (_, expires)| *expires > now);
        sessions.insert(
            token.clone(),
            (user, now + Duration::minutes(self.ttl_minutes)),
        );
        self.cookie(&token, path, self.ttl_minutes * 60)
    }

    pub fn resolve(&self, headers: &HeaderMap) -> Option<AuthenticatedUser> {
        let token = parse_cookie(&super::header_map(headers), COOKIE)?;
        let now = Utc::now();
        let mut sessions = lock(&self.sessions);
        let (user, expires) = sessions.get_mut(&token)?;
        if *expires <= now {
            sessions.remove(&token);
            return None;
        }
        *expires = now + Duration::minutes(self.ttl_minutes);
        Some(user.clone())
    }

    /// Ends the session and returns the `Set-Cookie` value that clears it.
    pub fn remove(&self, headers: &HeaderMap, path: &str) -> String {
        if let Some(token) = parse_cookie(&super::header_map(headers), COOKIE) {
            lock(&self.sessions).remove(&token);
        }
        self.cookie("", path, 0)
    }

    fn cookie(&self, token: &str, path: &str, max_age: i64) -> String {
        let secure = if self.secure { "; Secure" } else { "" };
        format!(
            "{COOKIE}={token}; Path={path}; HttpOnly; SameSite=Strict{secure}; Max-Age={max_age}"
        )
    }
}

/// Locks a username for a while after repeated failures.
#[derive(Default)]
pub struct LoginThrottle {
    failures: Mutex<HashMap<String, (u32, Instant)>>,
}

impl LoginThrottle {
    pub fn is_blocked(&self, username: &str) -> bool {
        lock(&self.failures)
            .get(username)
            .is_some_and(|(count, last)| *count >= MAX_FAILURES && last.elapsed() < LOCKOUT)
    }

    pub fn record(&self, username: &str, success: bool) {
        let mut failures = lock(&self.failures);
        failures.retain(|_, (_, last)| last.elapsed() < LOCKOUT);
        if success {
            failures.remove(username);
        } else if failures.len() < 10_000 || failures.contains_key(username) {
            let entry = failures
                .entry(username.to_string())
                .or_insert((0, Instant::now()));
            *entry = (entry.0 + 1, Instant::now());
        }
    }
}

/// Username of a Basic `Authorization` header, used as throttling key.
pub fn basic_username(headers: &BTreeMap<String, String>) -> Option<String> {
    let value = headers.get("authorization")?;
    crate::auth::basic_username(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn throttle_blocks_after_repeated_failures_and_resets_on_success() {
        let throttle = LoginThrottle::default();
        for _ in 0..MAX_FAILURES {
            assert!(!throttle.is_blocked("alice"));
            throttle.record("alice", false);
        }
        assert!(throttle.is_blocked("alice"));
        assert!(!throttle.is_blocked("bob"));
        throttle.record("alice", true);
        assert!(!throttle.is_blocked("alice"));
    }
}
