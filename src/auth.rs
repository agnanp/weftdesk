use std::collections::VecDeque;
use std::fs::{self, OpenOptions};
use std::io::Write;
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};
use std::sync::{Mutex, PoisonError};

use anyhow::{Context, Result, bail};
use argon2::{
    Argon2,
    password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString},
};
use axum::http::{HeaderMap, header};
use serde::{Deserialize, Serialize};
use subtle::ConstantTimeEq;
use zeroize::Zeroizing;

const COOKIE_NAME: &str = "weftdesk_session";
const MAX_SESSIONS: usize = 8;
pub const MIN_PASSWORD_LEN: usize = 4;

#[derive(Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Credentials {
    username: String,
    password_hash: String,
    #[serde(default)]
    is_default: bool,
}

/// Optional username/password gate layered on top of Tailscale identity.
/// Passwords are stored as Argon2id PHC hashes; secrets are never logged (`Debug` omitted).
pub struct PasswordAuth {
    creds: Mutex<Credentials>,
    config_path: Option<PathBuf>,
    sessions: Mutex<VecDeque<Zeroizing<String>>>,
}

impl PasswordAuth {
    /// Loads credentials from `~/.config/weftdesk/auth.json` if present,
    /// otherwise hashes `WEFTDESK_PASSWORD` from the environment.
    pub fn load(default_user: &str) -> Result<Option<Self>> {
        let config_path = config_path("auth.json");
        if let Some(path) = &config_path
            && path.exists()
        {
            return Self::load_from_path(path.clone()).map(Some);
        }

        let Some(password) = std::env::var("WEFTDESK_PASSWORD")
            .ok()
            .filter(|p| !p.is_empty())
            .map(Zeroizing::new)
        else {
            return Ok(None);
        };
        let username = std::env::var("WEFTDESK_USERNAME")
            .ok()
            .filter(|u| !u.is_empty())
            .unwrap_or_else(|| default_user.to_string());
        let is_default = matches!(password.as_str(), "change-me" | "weftdesk" | "admin");
        let password_hash = hash_password(&password)?;
        Ok(Some(Self {
            creds: Mutex::new(Credentials {
                username,
                password_hash,
                is_default,
            }),
            config_path,
            sessions: Mutex::new(VecDeque::new()),
        }))
    }

    fn load_from_path(path: PathBuf) -> Result<Self> {
        let raw = fs::read_to_string(&path)
            .with_context(|| format!("failed to read {}", path.display()))?;
        let creds: Credentials = serde_json::from_str(&raw)
            .with_context(|| format!("invalid JSON in {}", path.display()))?;
        PasswordHash::new(&creds.password_hash)
            .map_err(|e| anyhow::anyhow!("invalid password hash in {}: {e}", path.display()))?;
        Ok(Self {
            creds: Mutex::new(creds),
            config_path: Some(path),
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
        let creds = self
            .creds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        let user_ok = ct_str_eq(username, &creds.username);
        let pass_ok = verify_hash(password, &creds.password_hash);
        user_ok & pass_ok
    }

    pub fn verify_password(&self, password: &str) -> bool {
        let hash = self
            .creds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .password_hash
            .clone();
        verify_hash(password, &hash)
    }

    /// Updates username (if non-empty) and password (hashed with Argon2id),
    /// persists to `auth.json` (`0600`), revokes all existing sessions, and
    /// returns a fresh session token for the caller.
    pub fn update_credentials(
        &self,
        new_username: Option<&str>,
        new_password: &str,
    ) -> Result<Zeroizing<String>> {
        if new_password.len() < MIN_PASSWORD_LEN {
            bail!("password must be at least {MIN_PASSWORD_LEN} characters");
        }
        let password_hash = hash_password(new_password)?;
        let mut updated = self
            .creds
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        if let Some(u) = new_username.map(str::trim).filter(|u| !u.is_empty()) {
            updated.username = u.to_string();
        }
        updated.password_hash = password_hash;
        updated.is_default = false;
        if let Some(path) = &self.config_path {
            save_credentials(path, &updated)?;
        }
        let token = Zeroizing::new(generate_token()?);
        *self.creds.lock().unwrap_or_else(PoisonError::into_inner) = updated;
        let mut sessions = self.sessions.lock().unwrap_or_else(PoisonError::into_inner);
        sessions.clear();
        sessions.push_back(token.clone());
        Ok(token)
    }

    pub fn issue_session(&self) -> Result<Zeroizing<String>> {
        let token = Zeroizing::new(generate_token()?);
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

fn hash_password(password: &str) -> Result<String> {
    let mut salt_bytes = [0u8; 16];
    if let Err(e) = getrandom::fill(&mut salt_bytes) {
        bail!("failed to generate password salt: {e}");
    }
    let salt = SaltString::encode_b64(&salt_bytes)
        .map_err(|e| anyhow::anyhow!("failed to encode salt: {e}"))?;
    let hash = Argon2::default()
        .hash_password(password.as_bytes(), &salt)
        .map_err(|e| anyhow::anyhow!("failed to hash password: {e}"))?;
    Ok(hash.to_string())
}

fn verify_hash(password: &str, phc: &str) -> bool {
    let Ok(parsed) = PasswordHash::new(phc) else {
        return false;
    };
    Argon2::default()
        .verify_password(password.as_bytes(), &parsed)
        .is_ok()
}

pub fn config_path(filename: &str) -> Option<PathBuf> {
    let base = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".config")))?;
    Some(base.join("weftdesk").join(filename))
}

fn save_credentials(path: &Path, creds: &Credentials) -> Result<()> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent).context("failed to create weftdesk config directory")?;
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
        let Some((name, value)) = part.trim().split_once('=') else {
            continue;
        };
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
                password_hash: hash_password("change-me").unwrap(),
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
    fn updating_password_hashes_clears_default_and_revokes_old_sessions() {
        let a = auth();
        let old_tok = a.issue_session().unwrap();
        assert!(a.update_credentials(None, "123").is_err());
        let new_tok = a.update_credentials(Some("newuser"), "newpass123").unwrap();
        assert!(!a.is_default_password());
        assert!(a.verify_credentials("newuser", "newpass123"));
        assert!(!a.verify_credentials("alice", "change-me"));
        assert!(!a.is_authenticated(&with_cookie(&format!("{COOKIE_NAME}={}", old_tok.as_str()))));
        assert!(a.is_authenticated(&with_cookie(&format!("{COOKIE_NAME}={}", new_tok.as_str()))));
        let stored = a.creds.lock().unwrap().password_hash.clone();
        assert!(stored.starts_with("$argon2id$"), "must store Argon2id hash");
    }

    #[test]
    fn issues_validates_and_revokes_session_cookies() {
        let a = auth();
        let tok = a.issue_session().unwrap();
        assert_eq!(tok.len(), 64);
        let headers = with_cookie(&format!("other=1; {COOKIE_NAME}={}", tok.as_str()));
        assert!(a.is_authenticated(&headers));
        assert!(!a.is_authenticated(&with_cookie("weftdesk_session=bad")));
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
        assert!(!a.is_authenticated(&with_cookie(&format!("{COOKIE_NAME}={}", first.as_str()))));
    }

    #[test]
    fn skips_malformed_cookie_segments() {
        let a = auth();
        let tok = a.issue_session().unwrap();
        let headers = with_cookie(&format!("broken; ; {COOKIE_NAME}={}", tok.as_str()));
        assert!(a.is_authenticated(&headers));
    }

    #[test]
    fn saves_reloads_and_rejects_corrupt_auth_file() {
        let dir = std::env::temp_dir().join(format!("weftdesk-auth-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = dir.join("auth.json");

        let mut a = auth();
        a.config_path = Some(path.clone());
        a.update_credentials(Some("bob"), "secret123").unwrap();

        let reloaded = PasswordAuth::load_from_path(path.clone()).unwrap();
        assert!(reloaded.verify_credentials("bob", "secret123"));
        assert!(!reloaded.is_default_password());

        fs::write(&path, "{broken json").unwrap();
        assert!(PasswordAuth::load_from_path(path).is_err());

        let _ = fs::remove_dir_all(&dir);
    }
}
