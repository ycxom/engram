use std::{
    collections::HashMap,
    sync::Mutex,
    time::{Duration, Instant},
};

use anyhow::{Result, ensure};
use axum::http::{HeaderMap, HeaderValue, header};
use serde::Deserialize;
use subtle::ConstantTimeEq;
use uuid::Uuid;

const COOKIE: &str = "engram_admin";
const SESSION_SECONDS: u64 = 8 * 60 * 60;
const MAX_SESSIONS: usize = 128;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AdminLogin {
    username: String,
    password: String,
    #[serde(default)]
    pub secure_cookie: bool,
}

impl AdminLogin {
    pub fn validate(&self) -> Result<()> {
        ensure!(
            !self.username.is_empty()
                && self.username.len() <= 128
                && self.username.trim() == self.username
                && !self.username.chars().any(char::is_control),
            "http.admin_login.username must contain 1–128 bytes without control characters or surrounding whitespace"
        );
        ensure!(
            self.password.chars().count() >= 8 && self.password.len() <= 1024,
            "http.admin_login.password must contain at least 8 characters and at most 1024 bytes"
        );
        Ok(())
    }
}

#[derive(Deserialize)]
pub struct Credentials {
    username: String,
    password: String,
}

pub struct Sessions {
    login: AdminLogin,
    active: Mutex<HashMap<Uuid, Instant>>,
}

impl Sessions {
    pub fn new(login: AdminLogin) -> Self {
        Self {
            login,
            active: Mutex::default(),
        }
    }

    pub fn scheme(&self) -> &'static str {
        if self.login.secure_cookie {
            "https"
        } else {
            "http"
        }
    }

    pub fn login(&self, credentials: Credentials, headers: &HeaderMap) -> Option<HeaderValue> {
        let username_matches = credentials
            .username
            .as_bytes()
            .ct_eq(self.login.username.as_bytes());
        let password_matches = credentials
            .password
            .as_bytes()
            .ct_eq(self.login.password.as_bytes());
        if !bool::from(username_matches & password_matches) {
            return None;
        }
        let now = Instant::now();
        let mut active = self.active.lock().expect("admin sessions mutex poisoned");
        active.retain(|_, expiry| *expiry > now);
        if let Some(id) = session_id(headers) {
            active.remove(&id);
        }
        if active.len() >= MAX_SESSIONS
            && let Some(oldest) = active
                .iter()
                .min_by_key(|(_, expiry)| *expiry)
                .map(|(id, _)| *id)
        {
            active.remove(&oldest);
        }
        let id = Uuid::new_v4();
        active.insert(id, now + Duration::from_secs(SESSION_SECONDS));
        Some(self.cookie(&id.to_string(), SESSION_SECONDS))
    }

    pub fn authorized(&self, headers: &HeaderMap) -> bool {
        let Some(id) = session_id(headers) else {
            return false;
        };
        let mut active = self.active.lock().expect("admin sessions mutex poisoned");
        active.retain(|_, expiry| *expiry > Instant::now());
        active.contains_key(&id)
    }

    pub fn logout(&self, headers: &HeaderMap) -> HeaderValue {
        if let Some(id) = session_id(headers) {
            self.active
                .lock()
                .expect("admin sessions mutex poisoned")
                .remove(&id);
        }
        self.cookie("", 0)
    }

    fn cookie(&self, value: &str, max_age: u64) -> HeaderValue {
        let secure = if self.login.secure_cookie {
            "; Secure"
        } else {
            ""
        };
        HeaderValue::from_str(&format!(
            "{COOKIE}={value}; Path=/; HttpOnly; SameSite=Strict; Max-Age={max_age}{secure}"
        ))
        .expect("session cookie contains only ASCII")
    }
}

fn session_id(headers: &HeaderMap) -> Option<Uuid> {
    let mut ids = headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|value| value.to_str().ok())
        .flat_map(|value| value.split(';'))
        .filter_map(|pair| pair.trim().strip_prefix("engram_admin="));
    let id = Uuid::parse_str(ids.next()?).ok()?;
    ids.next().is_none().then_some(id)
}
