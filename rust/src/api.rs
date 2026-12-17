use crate::db::ConfigStore;
use hmac::{Hmac, Mac};
use serde_json::Value;
use sha2::Sha256;
use std::sync::atomic::AtomicU64;
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::sync::{mpsc, Mutex, Semaphore};

pub const API_BASE: &str = "https://api.uwait.co";
pub const WEB_BASE: &str = "https://www.uwait.co";
pub const EXT_VERSION: &str = "0.1.11";
const UWAIT_ATTEST_KEY: &str =
    "2ffa7f2c19bc23bd1ac144d3d3ba8bbbede45ade0c8802ea2b14ab81fd9dbe22";

// Exact 16 topics from uwait extension topics.js (AD_TOPICS)
pub const TOPICS: [&str; 16] = [
    "productivity", "development", "design", "marketing", "sales", "finance", "data", "ai",
    "security", "hr", "legal", "education", "ecommerce", "travel", "hardware", "media",
];

pub const SURFACES: [&str; 8] = [
    "chatgpt", "claude", "perplexity", "gemini", "mistral", "copilot", "deepseek", "grok",
];

pub const CFG_TTL_MS: u64 = 60 * 60 * 1000; // Refresh /ads/extension-config once per hour
pub const WALLET_POLL_MS: u64 = 5 * 60 * 1000; // Poll /wallet & /ads/limits every 5 mins
pub const PING_INTERVAL_MS: u64 = 2 * 60 * 1000; // Match extension's 2-min uwait_hb alarm

/// Events emitted by user tasks, consumed by the server's aggregator.
#[derive(Debug)]
pub enum UserEvent {
    Log { user: Option<String>, message: String },
    /// `client_update` message (full JSON object including "type").
    ClientUpdate(Value),
    /// `earnings` message (full JSON object including "type").
    Earnings(Value),
    /// User lifecycle status change: "running" | "stopped" | "degraded".
    Status { user: String, status: String },
}

pub fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// `x-uwait-attest` header: `<unix_ms>.<hmac-sha256 hex of unix_ms>`.
fn uwait_attest_header() -> String {
    let ts = now_ms().to_string();
    let mut mac = <Hmac<Sha256> as Mac>::new_from_slice(UWAIT_ATTEST_KEY.as_bytes())
        .expect("hmac key");
    mac.update(ts.as_bytes());
    let sig = hex::encode(mac.finalize().into_bytes());
    format!("{ts}.{sig}")
}

pub struct TokenManager {
    pub name: String,
    store: Arc<ConfigStore>,
    access_token: Mutex<Option<String>>,
    refresh_lock: Mutex<()>,
    client: reqwest::Client,
    events: mpsc::UnboundedSender<UserEvent>,
    /// Consecutive auth failures; used by the circuit breaker.
    auth_failures: Mutex<u32>,
    /// Caps concurrent in-flight API requests per user.
    sem: Arc<Semaphore>,
    /// Epoch ms when the scheduler expects to fire the next ad.
    pub next_ad_at: AtomicU64,
}

/// After this many consecutive refresh failures the user is marked
/// auth-dead and refresh attempts are skipped until tokens are updated.
pub const AUTH_FAILURE_LIMIT: u32 = 5;

impl TokenManager {
    pub fn new(
        name: String,
        store: Arc<ConfigStore>,
        client: reqwest::Client,
        events: mpsc::UnboundedSender<UserEvent>,
    ) -> Self {
        Self {
            name,
            store,
            access_token: Mutex::new(None),
            refresh_lock: Mutex::new(()),
            client,
            events,
            auth_failures: Mutex::new(0),
            sem: Arc::new(Semaphore::new(2)),
            next_ad_at: AtomicU64::new(0),
        }
    }

    /// Seed the in-memory access token from the stored profile (if any).
    pub async fn prime_from_store(&self) {
        if let Some(profile) = self.store.get_by_name(&self.name).await {
            if let Some(token) = profile.access_token {
                *self.access_token.lock().await = Some(token);
            }
        }
    }

    fn log(&self, message: String) {
        let _ = self.events.send(UserEvent::Log {
            user: Some(self.name.clone()),
            message,
        });
    }

    /// Log a message attributed to this user (used by worker tasks).
    pub fn events_log(&self, message: String) {
        self.log(message);
    }

    /// Direct access to the event channel (for non-log events like earnings).
    pub fn events(&self) -> &mpsc::UnboundedSender<UserEvent> {
        &self.events
    }

    /// The stored profile for this user (cooldown overrides etc.).
    pub async fn profile(&self) -> Option<crate::db::Profile> {
        self.store.get_by_name(&self.name).await
    }

    /// True when the auth circuit breaker is open (too many failed refreshes).
    pub async fn auth_dead(&self) -> bool {
        *self.auth_failures.lock().await >= AUTH_FAILURE_LIMIT
    }

    /// Re-prime tokens from the store and reset the circuit breaker.
    /// Called on config sync so externally updated tokens auto-resume a user.
    pub async fn reload_from_store(&self) {
        self.prime_from_store().await;
        *self.auth_failures.lock().await = 0;
    }

    pub async fn get_access_token(&self) -> Option<String> {
        if let Some(t) = self.access_token.lock().await.clone() {
            return Some(t);
        }
        self.refresh().await
    }

    /// Deduplicated refresh: concurrent callers wait on refresh_lock and
    /// re-check the token, mirroring the JS refreshInFlight promise.
    pub async fn refresh(&self) -> Option<String> {
        let _guard = self.refresh_lock.lock().await;
        if let Some(t) = self.access_token.lock().await.clone() {
            return Some(t);
        }

        // Circuit breaker: don't hammer /auth/refresh with dead tokens.
        if *self.auth_failures.lock().await >= AUTH_FAILURE_LIMIT {
            return None;
        }

        self.log("Refreshing access token...".to_string());
        let Some(profile) = self.store.get_by_name(&self.name).await else {
            self.log(format!("Profile '{}' missing from config", self.name));
            return None;
        };
        let Some(refresh_token) = profile.refresh_token.clone() else {
            self.log("No refresh token".to_string());
            return None;
        };

        let res = self
            .client
            .post(format!("{API_BASE}/auth/refresh"))
            .json(&serde_json::json!({ "refreshToken": refresh_token }))
            .send()
            .await;

        match res {
            Ok(res) if res.status().is_success() => {
                *self.auth_failures.lock().await = 0;
                match res.json::<Value>().await {
                    Ok(data) => {
                        let Some(new_access) = data
                            .get("accessToken")
                            .and_then(|v| v.as_str())
                            .map(str::to_string)
                        else {
                            self.log("Refresh response missing accessToken".to_string());
                            return None;
                        };

                        let mut updated = profile.clone();
                        updated.access_token = Some(new_access.clone());
                        if let Some(rt) = data.get("refreshToken").and_then(|v| v.as_str()) {
                            updated.refresh_token = Some(rt.to_string());
                        }
                        *self.access_token.lock().await = Some(new_access.clone());
                        if let Err(err) = self.store.update_by_name(&self.name, updated).await {
                            self.log(format!("Failed to persist tokens: {err}"));
                        }
                        self.log("Token refreshed & persisted.".to_string());
                        Some(new_access)
                    }
                    Err(err) => {
                        self.log(format!("Refresh JSON error: {err}"));
                        None
                    }
                }
            }
            Ok(res) => {
                let mut failures = self.auth_failures.lock().await;
                *failures += 1;
                if *failures == AUTH_FAILURE_LIMIT {
                    let _ = self.events.send(UserEvent::Status {
                        user: self.name.clone(),
                        status: "auth_dead".to_string(),
                    });
                }
                self.log(format!("Refresh failed ({})", res.status()));
                None
            }
            Err(err) => {
                self.log(format!("Refresh error: {err}"));
                None
            }
        }
    }

    /// Authenticated API call with `x-uwait-attest` header and one 401 retry.
    /// Returns Ok(None) when no access token is available.
    pub async fn api_fetch(
        &self,
        endpoint: &str,
        method: reqwest::Method,
        body: Option<Value>,
    ) -> Result<Option<reqwest::Response>, reqwest::Error> {
        let Some(token) = self.get_access_token().await else {
            return Ok(None);
        };

        let url = format!("{API_BASE}{endpoint}");

        let res = self.send_once(method.clone(), &url, body.clone(), &token).await?;
        if res.status() == reqwest::StatusCode::UNAUTHORIZED {
            *self.access_token.lock().await = None;
            let Some(new_token) = self.refresh().await else {
                return Ok(Some(res));
            };
            return Ok(Some(self.send_once(method, &url, body, &new_token).await?));
        }
        Ok(Some(res))
    }

    /// Single request attempt, bounded by the per-user concurrency semaphore.
    async fn send_once(
        &self,
        method: reqwest::Method,
        url: &str,
        body: Option<Value>,
        token: &str,
    ) -> Result<reqwest::Response, reqwest::Error> {
        let _permit = self.sem.acquire().await.expect("semaphore closed");
        let mut req = self
            .client
            .request(method, url)
            .header("Content-Type", "application/json")
            .header("Authorization", format!("Bearer {token}"))
            .header("x-uwait-attest", uwait_attest_header());
        if let Some(b) = &body {
            req = req.json(b);
        }
        req.send().await
    }
}

/// Recursively scan a JSON value for a uwait username-ish field.
pub fn find_username(v: &Value) -> Option<String> {
    match v {
        Value::Object(map) => {
            for key in [
                "username",
                "userName",
                "displayName",
                "display_name",
                "pseudo",
                "email",
                "name",
            ] {
                if let Some(s) = map.get(key).and_then(|v| v.as_str()) {
                    let s = s.trim();
                    if s.is_empty() {
                        continue;
                    }
                    if key == "email" {
                        if let Some(local) = s.split('@').next() {
                            if !local.is_empty() {
                                return Some(local.to_string());
                            }
                        }
                        continue;
                    }
                    return Some(s.to_string());
                }
            }
            map.values().find_map(find_username)
        }
        Value::Array(arr) => arr.iter().find_map(find_username),
        _ => None,
    }
}

/// Probe uwait endpoints for the account's real username.
pub async fn fetch_username(client: &reqwest::Client, access_token: &str) -> Option<String> {
    for ep in [
        "/wallet",
        "/auth/me",
        "/me",
        "/user",
        "/users/me",
        "/profile",
    ] {
        let Ok(res) = client
            .get(format!("{API_BASE}{ep}"))
            .header("Authorization", format!("Bearer {access_token}"))
            .send()
            .await
        else {
            continue;
        };
        if !res.status().is_success() {
            continue;
        }
        if let Ok(v) = res.json::<Value>().await {
            if let Some(name) = find_username(&v) {
                return Some(name);
            }
        }
    }
    None
}

/// Exchange a refresh token for a fresh access token.
/// Returns (access_token, Option<new_refresh_token>).
pub async fn refresh_tokens(
    client: &reqwest::Client,
    refresh_token: &str,
) -> Option<(String, Option<String>)> {
    let res = client
        .post(format!("{API_BASE}/auth/refresh"))
        .json(&serde_json::json!({ "refreshToken": refresh_token }))
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let data: Value = res.json().await.ok()?;
    let access = data.get("accessToken")?.as_str()?.to_string();
    let refresh = data
        .get("refreshToken")
        .and_then(|v| v.as_str())
        .map(str::to_string);
    Some((access, refresh))
}

/// Make a raw string safe to use as a profile/account name.
pub fn sanitize_name(raw: &str) -> String {
    let cleaned: String = raw
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '_' || c == '-' || c == '.' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let cleaned = cleaned.trim_matches('_').to_string();
    if cleaned.is_empty() {
        "uwait_user".to_string()
    } else {
        cleaned
    }
}

/// Resolve any uwait credential (refresh token, web bearer token, or
/// one-time extension claim code) into (access_token, refresh_token).
pub async fn resolve_tokens(
    client: &reqwest::Client,
    raw: &str,
) -> Option<(String, String)> {
    let raw = raw.trim();
    if raw.is_empty() {
        return None;
    }

    // 1) Refresh token
    if let Some((at, rt)) = refresh_tokens(client, raw).await {
        tracing::info!("resolve_tokens: refresh token accepted");
        return Some((at, rt.unwrap_or_else(|| raw.to_string())));
    }
    tracing::debug!("resolve_tokens: not a refresh token, trying claim code");

    // 2) One-time extension claim code
    if let Some(pair) = claim_tokens(client, raw).await {
        tracing::info!("resolve_tokens: claim code accepted");
        return Some(pair);
    }
    tracing::debug!("resolve_tokens: not a claim code, trying magic link");

    // 3) Magic-link sign-in token -> web access token -> connect -> claim
    if let Some(web_at) = magic_link_verify(client, raw).await {
        tracing::info!("resolve_tokens: magic link verified, exchanging for extension tokens");
        if let Some(pair) = web_token_to_pair(client, &web_at).await {
            return Some(pair);
        }
        tracing::warn!("resolve_tokens: magic link ok but connect/claim failed");
    } else {
        tracing::debug!("resolve_tokens: not a magic link, trying web bearer");
    }

    // 4) Web bearer token -> extension connect -> claim code -> tokens
    match web_token_to_pair(client, raw).await {
        Some(pair) => {
            tracing::info!("resolve_tokens: web bearer accepted");
            Some(pair)
        }
        None => {
            tracing::warn!("resolve_tokens: all credential types rejected");
            None
        }
    }
}

/// Exchange a magic-link token for a web access token.
async fn magic_link_verify(client: &reqwest::Client, token: &str) -> Option<String> {
    let res = client
        .post(format!("{API_BASE}/auth/magic-link/verify"))
        .json(&serde_json::json!({ "token": token }))
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let data: Value = res.json().await.ok()?;
    data.get("accessToken")
        .and_then(|v| v.as_str())
        .map(str::to_string)
}

/// Full magic-link exchange: verify token -> web access token -> extension
/// connect -> claim -> (access, refresh) pair. Used by the auto-add flow.
pub async fn magic_link_to_pair(
    client: &reqwest::Client,
    token: &str,
) -> Option<(String, String)> {
    let web_at = magic_link_verify(client, token).await?;
    web_token_to_pair(client, &web_at).await
}

/// Origin header required by /auth/extension/claim (uwait Chrome extension ID).
const EXT_ORIGIN: &str = "chrome-extension://dppjboffbjkaegafhibbpnjbcbkbkgkb";

/// Web access token -> /auth/extension/connect -> claim code -> token pair.
async fn web_token_to_pair(client: &reqwest::Client, web_at: &str) -> Option<(String, String)> {
    let res = client
        .post(format!("{API_BASE}/auth/extension/connect"))
        .header("Authorization", format!("Bearer {web_at}"))
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let data: Value = res.json().await.ok()?;
    let code = data.get("code")?.as_str()?;
    claim_tokens(client, code).await
}

async fn claim_tokens(client: &reqwest::Client, code: &str) -> Option<(String, String)> {
    let res = client
        .post(format!("{API_BASE}/auth/extension/claim"))
        .header("Origin", EXT_ORIGIN)
        .json(&serde_json::json!({ "code": code }))
        .send()
        .await
        .ok()?;
    if !res.status().is_success() {
        return None;
    }
    let data: Value = res.json().await.ok()?;
    let at = data.get("accessToken")?.as_str()?.to_string();
    let rt = data
        .get("refreshToken")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();
    Some((at, rt))
}
