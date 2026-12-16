use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result, bail};
use axum::http::{HeaderMap, header};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;

const COOKIE_NAME: &str = "taildesk_session";
const MAX_SESSIONS: usize = 8;
const MIN_PASSWORD_LEN: usize = 4;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    username: String,
    password: String,
    #[serde(default)]
    is_default: bool,
}

/// Optional username/password gate layered on top of Tailscale identity.
/// Secrets are never logged (`Debug` is intentionally not derived).
pub struct PasswordAuth {
    creds: Mutex<Credentials>,
    config_path: Option<PathBuf>,
    sessions: Mutex<VecDeque<String>>,
}

impl PasswordAuth {
    /// Loads credentials from `~/.config/taildesk/auth.json` if present,
    /// otherwise falls back to `TAILDESK_USERNAME` / `TAILDESK_PASSWORD`.
    pub fn load(default_user: &str) -> Option<Self> {
        let config_path = default_config_path();
        if let Some(path) = &config_path
            && let Ok(raw) = fs::read_to_string(path)
            && let Ok(creds) = serde_json::from_str::<Credentials>(&raw)
            && !creds.password.is_empty()
        {
            return Some(Self {
                creds: Mutex::new(creds),
                config_path,
                sessions: Mutex::new(VecDeque::new()),
            });
        }

        let password = std::env::var("TAILDESK_PASSWORD")
            .ok()
            .filter(|p| !p.is_empty())?;
        let username = std::env::var("TAILDESK_USERNAME")
            .ok()
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| default_user.to_string());
        let is_default = matches!(password.as_str(), "change-me" | "taildesk" | "admin");
        Some(Self {
            creds: Mutex::new(Credentials {
                username,
                password,
                is_default,
            }),
            config_path,
            sessions: Mutex::new(VecDeque::new()),
        })
    }

    pub fn is_default_password(&self) -> bool {
        self.creds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .is_default
    }

    pub fn verify_credentials(&self, username: &str, password: &str) -> bool {
        let creds = self.creds.lock().unwrap_or_else(PoisonError::into_inner);
        let user_ok = ct_str_eq(username, &creds.username);
        let pass_ok = ct_str_eq(password, &creds.password);
        user_ok & pass_ok
    }

    pub fn verify_password(&self, password: &str) -> bool {
        let creds = self.creds.lock().unwrap_or_else(PoisonError::into_inner);
        ct_str_eq(password, &creds.password)
    }

    /// Updates username (if non-empty) and password, persists with `0600` permissions.
    pub fn update_credentials(&self, new_username: Option<&str>, new_password: &str) -> Result<()> {
        if new_password.len() < MIN_PASSWORD_LEN {
            bail!("password must be at least {MIN_PASSWORD_LEN} characters");
        }
        let updated = {
            let mut creds = self.creds.lock().unwrap_or_else(PoisonError::into_inner);
            if let Some(u) = new_username.map(str::trim).filter(|u| !u.is_empty()) {
                creds.username = u.to_string();
            }
            creds.password = new_password.to_string();
            creds.is_default = false;
            creds.clone()
        };
        if let Some(path) = &self.config_path {
            save_credentials(path, &updated)?;
        }
        Ok(())
    }

    pub fn issue_session(&self) -> Result<String> {
        let token = generate_token()?;
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        if sessions.len() >= MAX_SESSIONS {
            sessions.pop_front();
        }
        sessions.push_back(token.clone());
        Ok(token)
    }

    pub fn is_authenticated(&self, headers: &HeaderMap) -> bool {
        let Some(token) = extract_cookie(headers) else {
            return false;
        };
        let sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        sessions.iter().any(|valid| ct_str_eq(token, valid))
    }

    pub fn revoke(&self, headers: &HeaderMap) {
        let Some(token) = extract_cookie(headers) else {
            return;
        };
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        sessions.retain(|valid| !ct_str_eq(token, valid));
    }
}

pub fn session_cookie_header(token: &str) -> String {
    format!("{COOKIE_NAME}={token}; HttpOnly; SameSite=Strict; Secure; Path=/")
}

pub fn clear_cookie_header() -> String {
    format!("{COOKIE_NAME}=; HttpOnly; SameSite=Strict; Secure; Path=/; Max-Age=0")
}

fn default_config_path() -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("taildesk").join("auth.json"))
}

fn save_credentials(path: &Path, creds: &Credentials) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).context("failed to create taildesk config directory")?;
    }
    let tmp = path.with_extension("json.tmp");
    let json = serde_json::to_string_pretty(creds)?;
    let mut file = OpenOptions::new()
        .create(true)
        .write(true)
        .truncate(true)
        .mode(0o600)
        .open(&tmp)
        .context("failed to write temporary auth config")?;
    file.write_all(json.as_bytes())?;
    file.sync_all()?;
    fs::rename(&tmp, path).context("failed to replace auth config")?;
    Ok(())
}

fn ct_str_eq(a: &str, b: &str) -> bool {
    bool::from(a.as_bytes().ct_eq(b.as_bytes()))
}

fn generate_token() -> Result<String> {
    let mut bytes = [0u8; 32];
    if let Err(e) = getrandom::fill(&mut bytes) {
        bail!("failed to generate session token: {e}");
    }
    let mut hex = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write;
        let _ = write!(&mut hex, "{b:02x}");
    }
    Ok(hex)
}

fn extract_cookie(headers: &HeaderMap) -> Option<&str> {
    let cookie_header = headers.get(header::COOKIE)?.to_str().ok()?;
    for part in cookie_header.split(';') {
        let (name, value) = part.trim().split_once('=')?;
        if name == COOKIE_NAME && !value.is_empty() {
            return Some(value);
        }
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn auth() -> PasswordAuth {
        PasswordAuth {
            creds: Mutex::new(Credentials {
                username: "alice".into(),
                password: "change-me".into(),
                is_default: true,
            }),
            config_path: None,
            sessions: Mutex::new(VecDeque::new()),
        }
    }

    fn with_cookie(val: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, val.parse().unwrap());
        h
    }

    #[test]
    fn verifies_credentials_and_rejects_wrong_values() {
        let a = auth();
        assert!(a.is_default_password());
        assert!(a.verify_credentials("alice", "change-me"));
        assert!(!a.verify_credentials("alice", "wrong"));
        assert!(!a.verify_credentials("bob", "change-me"));
    }

    #[test]
    fn updating_password_clears_default_flag() {
        let a = auth();
        assert!(a.update_credentials(None, "123").is_err());
        a.update_credentials(Some("newuser"), "newpass123").unwrap();
        assert!(!a.is_default_password());
        assert!(a.verify_credentials("newuser", "newpass123"));
        assert!(!a.verify_credentials("alice", "change-me"));
    }

    #[test]
    fn issues_validates_and_revokes_session_cookies() {
        let a = auth();
        let tok = a.issue_session().unwrap();
        assert_eq!(tok.len(), 64);
        let headers = with_cookie(&format!("other=1; {COOKIE_NAME}={tok}"));
        assert!(a.is_authenticated(&headers));
        assert!(!a.is_authenticated(&with_cookie("taildesk_session=bad")));
        a.revoke(&headers);
        assert!(!a.is_authenticated(&headers));
    }

    #[test]
    fn evicts_oldest_session_past_cap() {
        let a = auth();
        let first = a.issue_session().unwrap();
        for _ in 0..MAX_SESSIONS {
            a.issue_session().unwrap();
        }
        assert!(!a.is_authenticated(&with_cookie(&format!("{COOKIE_NAME}={first}"))));
    }
}
