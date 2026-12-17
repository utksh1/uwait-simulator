use crate::api::{
    now_ms, TokenManager, UserEvent, CFG_TTL_MS, EXT_VERSION, PING_INTERVAL_MS, SURFACES,
    TOPICS, WALLET_POLL_MS,
};
use crate::db::{ConfigStore, Profile};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::future::Future;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, RwLock};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

#[derive(Debug, Clone, serde::Serialize)]
pub struct UserSnapshot {
    pub name: String,
    pub status: String,
    pub scale: u32,
    /// Epoch ms when the scheduler expects the next ad (0 = unknown).
    #[serde(rename = "nextAdAt")]
    pub next_ad_at: u64,
}

struct UserActor {
    name: String,
    auth: Arc<TokenManager>,
    cancel: CancellationToken,
    tasks: Vec<JoinHandle<()>>,
    status: String,
}

pub struct UserManager {
    store: Arc<ConfigStore>,
    client: reqwest::Client,
    events: mpsc::UnboundedSender<UserEvent>,
    users: RwLock<HashMap<String, UserActor>>,
}

impl UserManager {
    pub fn new(
        store: Arc<ConfigStore>,
        client: reqwest::Client,
        events: mpsc::UnboundedSender<UserEvent>,
    ) -> Self {
        Self {
            store,
            client,
            events,
            users: RwLock::new(HashMap::new()),
        }
    }

    fn log(&self, user: Option<String>, message: String) {
        let _ = self.events.send(UserEvent::Log { user, message });
    }

    fn status(&self, user: &str, status: &str) {
        let _ = self.events.send(UserEvent::Status {
            user: user.to_string(),
            status: status.to_string(),
        });
    }

    /// Diff config.toml against running actors: start new users, stop removed ones.
    pub async fn sync(&self) {
        let configured: Vec<String> = self
            .store
            .all()
            .await
            .iter()
            .map(|p| p.name.clone())
            .collect();

        // Stop actors whose account was removed from config
        let to_stop: Vec<String> = {
            let users = self.users.read().await;
            users
                .keys()
                .filter(|n| !configured.contains(n))
                .cloned()
                .collect()
        };
        for name in to_stop {
            self.stop_user(&name).await;
            self.log(Some(name.clone()), "Removed from config; user stopped.".into());
        }

        for name in configured {
            if !self.users.read().await.contains_key(&name) {
                self.start_user(&name).await;
            }
        }

        // Pick up externally edited tokens: reload + reset circuit breakers
        // so auth_dead users auto-resume.
        let actors: Vec<Arc<TokenManager>> = self
            .users
            .read()
            .await
            .values()
            .map(|a| a.auth.clone())
            .collect();
        for auth in actors {
            auth.reload_from_store().await;
        }
    }

    /// Spawn heartbeat + wallet + scheduler tasks for one user (account).
    pub async fn start_user(&self, name: &str) -> bool {
        let Some(_profile) = self.store.get_by_name(name).await else {
            self.log(Some(name.to_string()), "User not found in config.".into());
            return false;
        };

        if self.users.read().await.contains_key(name) {
            return false;
        }

        let auth = Arc::new(TokenManager::new(
            name.to_string(),
            self.store.clone(),
            self.client.clone(),
            self.events.clone(),
        ));
        auth.prime_from_store().await;

        let cancel = CancellationToken::new();
        let mut tasks = Vec::with_capacity(3);

        {
            let auth = auth.clone();
            let cancel = cancel.clone();
            let events = self.events.clone();
            tasks.push(spawn_supervised(
                cancel.clone(),
                events,
                name.to_string(),
                "heartbeat",
                move || heartbeat(auth.clone(), cancel.clone()),
            ));
        }
        {
            let auth = auth.clone();
            let cancel = cancel.clone();
            let events = self.events.clone();
            tasks.push(spawn_supervised(
                cancel.clone(),
                events,
                name.to_string(),
                "wallet",
                move || poll_wallet(auth.clone(), cancel.clone()),
            ));
        }
        {
            let auth = auth.clone();
            let cancel = cancel.clone();
            let events = self.events.clone();
            let worker_name = format!("{name}_v1");
            tasks.push(spawn_supervised(
                cancel.clone(),
                events,
                name.to_string(),
                "scheduler",
                move || run_cooldown_scheduler(worker_name.clone(), auth.clone(), cancel.clone()),
            ));
        }

        self.users.write().await.insert(
            name.to_string(),
            UserActor {
                name: name.to_string(),
                auth,
                cancel,
                tasks,
                status: "running".to_string(),
            },
        );
        self.status(name, "running");
        self.log(Some(name.to_string()), "User started.".into());
        true
    }

    pub async fn stop_user(&self, name: &str) -> bool {
        let actor = self.users.write().await.remove(name);
        let Some(actor) = actor else { return false };
        actor.cancel.cancel();
        for t in actor.tasks {
            t.abort();
        }
        self.status(name, "stopped");
        self.log(Some(name.to_string()), "User stopped.".into());
        true
    }

    pub async fn restart_user(&self, name: &str) -> bool {
        self.stop_user(name).await;
        self.start_user(name).await
    }

    pub async fn start_all(&self) {
        let names: Vec<String> = self
            .store
            .all()
            .await
            .iter()
            .map(|p| p.name.clone())
            .collect();
        for name in names {
            self.start_user(&name).await;
        }
    }

    pub async fn stop_all(&self) {
        let names: Vec<String> = self.users.read().await.keys().cloned().collect();
        for name in names {
            self.stop_user(&name).await;
        }
    }

    /// Append a new account to config.toml and start it.
    pub async fn add_account(&self, profile: Profile) -> Result<String, String> {
        let mut accounts = self.store.all().await;
        if accounts.iter().any(|a| a.name == profile.name) {
            return Err(format!("Account '{}' already exists", profile.name));
        }
        accounts.push(profile);
        let name = accounts.last().map(|p| p.name.clone()).unwrap_or_default();
        crate::db::save_config(&accounts)
            .await
            .map_err(|e| e.to_string())?;
        // Refresh the in-memory store, then start the new user
        self.store.set_all(accounts).await;
        self.start_user(&name).await;
        Ok(name)
    }

    /// Remove an account from config.toml and stop its tasks.
    pub async fn remove_account(&self, name: &str) -> bool {
        let accounts = self.store.all().await;
        if !accounts.iter().any(|a| a.name == name) {
            return false;
        }
        let kept: Vec<Profile> = accounts.into_iter().filter(|a| a.name != name).collect();
        if crate::db::save_config(&kept).await.is_err() {
            return false;
        }
        self.store.set_all(kept).await;
        self.stop_user(name).await;
        true
    }

    /// Replace the entire config (bulk update), then sync running users.
    pub async fn replace_config(&self, profiles: Vec<Profile>) {
        let _ = crate::db::save_config(&profiles).await;
        self.store.set_all(profiles).await;
        self.sync().await;
    }

    pub async fn users(&self) -> Vec<UserSnapshot> {
        self.users
            .read()
            .await
            .values()
            .map(|a| UserSnapshot {
                name: a.name.clone(),
                status: a.status.clone(),
                scale: 1,
                next_ad_at: a.auth.next_ad_at.load(Ordering::Relaxed),
            })
            .collect()
    }

    pub async fn store_all(&self) -> Vec<Profile> {
        self.store.all().await
    }

    pub async fn is_running(&self) -> bool {
        !self.users.read().await.is_empty()
    }
}

/// Wrap a worker future in a supervisor: if it returns or panics, restart it
/// with exponential backoff (1s -> 30s cap) until cancelled.
fn spawn_supervised<F, Fut>(
    cancel: CancellationToken,
    events: mpsc::UnboundedSender<UserEvent>,
    user: String,
    label: &'static str,
    mut f: F,
) -> JoinHandle<()>
where
    F: FnMut() -> Fut + Send + 'static,
    Fut: Future<Output = ()> + Send + 'static,
{
    tokio::spawn(async move {
        let mut backoff_ms = 1_000u64;
        loop {
            if cancel.is_cancelled() {
                break;
            }
            let fut = f();
            tokio::pin!(fut);
            tokio::select! {
                _ = cancel.cancelled() => break,
                _ = &mut fut => {
                    let _ = events.send(UserEvent::Log {
                        user: Some(user.clone()),
                        message: format!("[{label}] exited unexpectedly; restarting in {backoff_ms}ms"),
                    });
                    if sleep_cancellable(backoff_ms, &cancel).await {
                        break;
                    }
                    backoff_ms = (backoff_ms * 2).min(30_000);
                }
            }
        }
    })
}

async fn sleep_cancellable(ms: u64, cancel: &CancellationToken) -> bool {
    tokio::select! {
        _ = cancel.cancelled() => true,
        _ = tokio::time::sleep(Duration::from_millis(ms)) => false,
    }
}

// ---------- workers (ported from simulator.js) ----------

#[derive(Debug, Clone, Copy)]
struct RuntimeCfg {
    cooldown_ms: u64,
    min_visible_ms: u64,
}

const DEFAULTS: RuntimeCfg = RuntimeCfg {
    cooldown_ms: 25_000,
    min_visible_ms: 2_200,
};

async fn fetch_runtime_config(auth: &TokenManager) -> RuntimeCfg {
    let mut cfg = DEFAULTS;
    if let Ok(Some(res)) = auth
        .api_fetch("/ads/extension-config", reqwest::Method::GET, None)
        .await
    {
        if res.status().is_success() {
            if let Ok(data) = res.json::<Value>().await {
                cfg = RuntimeCfg {
                    cooldown_ms: num_or(&data, "cooldownMs", DEFAULTS.cooldown_ms),
                    min_visible_ms: num_or(&data, "minVisibleMs", DEFAULTS.min_visible_ms),
                };
            }
        }
    }
    // Per-user overrides from config.toml win over the server-provided values.
    if let Some(p) = auth.profile().await {
        if let Some(c) = p.cooldown_ms {
            cfg.cooldown_ms = c;
        }
        if let Some(m) = p.min_visible_ms {
            cfg.min_visible_ms = m;
        }
    }
    cfg
}

fn num_or(data: &Value, key: &str, default: u64) -> u64 {
    data.get(key)
        .and_then(|v| v.as_f64())
        .filter(|n| *n != 0.0)
        .map(|n| n as u64)
        .unwrap_or(default)
}

fn client_update(
    events: &mpsc::UnboundedSender<UserEvent>,
    name: &str,
    ad_title: &str,
    ticks: u64,
    billing_count: u64,
    revenue_micros: u64,
    last_status: &str,
) {
    let _ = events.send(UserEvent::ClientUpdate(json!({
        "type": "client_update",
        "name": name,
        "adTitle": ad_title,
        "ticks": ticks,
        "billing_count": billing_count,
        "revenue_usd": format!("{:.6}", revenue_micros as f64 / 100000.0),
        "revenueMicros": revenue_micros,
        "lastStatus": last_status,
    })));
}

struct SchedulerState {
    runtime_cfg: RuntimeCfg,
    last_cfg_sync: u64,
    last_impression_at: u64,
    ticks: u64,
    billing_count: u64,
    revenue_micros: u64,
    surface_cursor: usize,
}

async fn tick(
    name: &str,
    auth: &TokenManager,
    events: &mpsc::UnboundedSender<UserEvent>,
    state: &mut SchedulerState,
    cancel: &CancellationToken,
) -> Result<(), String> {
    if now_ms() - state.last_cfg_sync >= CFG_TTL_MS {
        state.runtime_cfg = fetch_runtime_config(auth).await;
        state.last_cfg_sync = now_ms();
    }

    // Random 240–300s gap between impressions (always >= server cooldown)
    let target_cycle_ms = state
        .runtime_cfg
        .cooldown_ms
        .max(fastrand::u64(240_000..=300_000));
    let fire_at = if state.last_impression_at > 0 {
        state.last_impression_at + target_cycle_ms
    } else {
        now_ms()
    };
    auth.next_ad_at
        .store(fire_at.max(now_ms()), Ordering::Relaxed);
    let elapsed = now_ms() - state.last_impression_at;
    if state.last_impression_at > 0 && elapsed < target_cycle_ms {
        if sleep_cancellable(target_cycle_ms - elapsed, cancel).await {
            return Ok(());
        }
    }

    let surface = SURFACES[state.surface_cursor % SURFACES.len()];
    let topic = TOPICS[fastrand::usize(0..TOPICS.len())];

    let serve_res = auth
        .api_fetch(
            "/ads/serve",
            reqwest::Method::POST,
            Some(json!({
                "surface": surface,
                "extVersion": EXT_VERSION,
                "topic": topic,
            })),
        )
        .await
        .map_err(|e| e.to_string())?;

    let Some(serve_res) = serve_res else {
        auth.next_ad_at.store(
            now_ms() + state.runtime_cfg.cooldown_ms,
            Ordering::Relaxed,
        );
        if sleep_cancellable(state.runtime_cfg.cooldown_ms, cancel).await {
            return Ok(());
        }
        return Ok(());
    };

    let status = serve_res.status();
    if status.as_u16() == 204 || status.as_u16() == 429 {
        state.surface_cursor += 1;
        client_update(
            events,
            name,
            if status.as_u16() == 204 {
                "No Fill (204)"
            } else {
                "Rate Limit (429)"
            },
            state.ticks,
            state.billing_count,
            state.revenue_micros,
            "Cooldown / No Fill",
        );
        auth.next_ad_at.store(
            now_ms() + state.runtime_cfg.cooldown_ms + 2000,
            Ordering::Relaxed,
        );
        if sleep_cancellable(state.runtime_cfg.cooldown_ms + 2000, cancel).await {
            return Ok(());
        }
        return Ok(());
    }

    if !status.is_success() {
        let _ = events.send(UserEvent::Log {
            user: Some(name.to_string()),
            message: format!("/ads/serve [{surface}/{topic}] HTTP {status}"),
        });
        state.surface_cursor += 1;
        auth.next_ad_at.store(
            now_ms() + state.runtime_cfg.cooldown_ms,
            Ordering::Relaxed,
        );
        if sleep_cancellable(state.runtime_cfg.cooldown_ms, cancel).await {
            return Ok(());
        }
        return Ok(());
    }

    let ad: Value = serve_res.json().await.map_err(|e| e.to_string())?;
    let advertiser = ad
        .pointer("/creative/advertiserName")
        .and_then(|v| v.as_str())
        .map(str::to_string)
        .or_else(|| {
            ad.get("opportunityId")
                .and_then(|v| v.as_str())
                .map(str::to_string)
        })
        .unwrap_or_default();
    let headline = ad
        .pointer("/creative/headline")
        .and_then(|v| v.as_str())
        .map(|h| format!(" — {h}"))
        .unwrap_or_default();
    let ad_title = format!("{advertiser}{headline}");
    let reward_micros = ad
        .get("rewardMicros")
        .and_then(|v| v.as_f64())
        .unwrap_or(0.0) as u64;

    // Randomized dwell time around minVisibleMs
    let visible_ms = state.runtime_cfg.min_visible_ms + fastrand::u64(400..3_000);
    if sleep_cancellable(visible_ms, cancel).await {
        return Ok(());
    }

    let ev_res = auth
        .api_fetch(
            "/ads/event",
            reqwest::Method::POST,
            Some(json!({
                "opportunityId": ad.get("opportunityId"),
                "eventToken": ad.get("eventToken"),
                "type": "impression",
                "visibleMs": visible_ms,
            })),
        )
        .await
        .map_err(|e| e.to_string())?;

    state.last_impression_at = now_ms();
    state.ticks += 1;

    let mut status_label = "Sent".to_string();
    if let Some(ev_res) = ev_res {
        if ev_res.status().is_success() {
            let ev_data: Value = ev_res.json().await.unwrap_or(json!({}));
            if ev_data.get("status").and_then(|v| v.as_str()) == Some("valid") {
                state.billing_count += 1;
                state.revenue_micros += reward_micros;
                status_label = "Valid".to_string();
                let _ = events.send(UserEvent::Log {
                    user: Some(name.to_string()),
                    message: format!(
                        "Valid impression [{surface}/{topic}]: {advertiser} (+{reward_micros}µ)"
                    ),
                });
            } else {
                status_label = ev_data
                    .get("reason")
                    .or_else(|| ev_data.get("status"))
                    .and_then(|v| v.as_str())
                    .unwrap_or("Suspect")
                    .to_string();
                let _ = events.send(UserEvent::Log {
                    user: Some(name.to_string()),
                    message: format!("Impression flagged ({status_label}). Backing off extra 5s."),
                });
                state.last_impression_at = now_ms() + 5000;
            }
        }
    }

    client_update(
        events,
        name,
        &ad_title,
        state.ticks,
        state.billing_count,
        state.revenue_micros,
        &status_label,
    );

    state.surface_cursor += 1;

    // Occasional long "human" break (~5% of cycles) to break timing patterns
    if fastrand::f64() < 0.05 {
        let break_ms = fastrand::u64(30_000..180_000);
        let _ = events.send(UserEvent::Log {
            user: Some(name.to_string()),
            message: format!("Taking a break for {}s", break_ms / 1000),
        });
        if sleep_cancellable(break_ms, cancel).await {
            return Ok(());
        }
    }
    Ok(())
}

async fn run_cooldown_scheduler(
    name: String,
    auth: Arc<TokenManager>,
    cancel: CancellationToken,
) {
    let mut state = SchedulerState {
        runtime_cfg: fetch_runtime_config(&auth).await,
        last_cfg_sync: now_ms(),
        last_impression_at: 0,
        ticks: 0,
        billing_count: 0,
        revenue_micros: 0,
        surface_cursor: 0,
    };
    let _ = auth.events_log(format!(
        "Synced config: cooldownMs={}ms, minVisibleMs={}ms",
        state.runtime_cfg.cooldown_ms, state.runtime_cfg.min_visible_ms
    ));

    loop {
        if cancel.is_cancelled() {
            break;
        }
        // Pause while the auth circuit breaker is open; sync() resets it
        // when fresh tokens appear in config.
        if auth.auth_dead().await {
            if sleep_cancellable(30_000, &cancel).await {
                break;
            }
            continue;
        }
        if let Err(err) = tick(&name, &auth, &auth.events(), &mut state, &cancel).await {
            let _ = auth.events_log(format!("Error: {err}"));
            auth.next_ad_at.store(
                now_ms() + state.runtime_cfg.cooldown_ms,
                Ordering::Relaxed,
            );
            if sleep_cancellable(state.runtime_cfg.cooldown_ms, &cancel).await {
                break;
            }
        }
    }
}

async fn heartbeat(auth: Arc<TokenManager>, cancel: CancellationToken) {
    loop {
        if auth.auth_dead().await {
            if sleep_cancellable(30_000, &cancel).await {
                break;
            }
            continue;
        }
        match auth
            .api_fetch(
                "/auth/extension/ping",
                reqwest::Method::POST,
                Some(json!({ "version": EXT_VERSION })),
            )
            .await
        {
            Ok(Some(res)) if res.status().is_success() => {
                let _ = auth.events_log(format!("Heartbeat active (v{EXT_VERSION})"));
            }
            _ => {}
        }
        if sleep_cancellable(PING_INTERVAL_MS, &cancel).await {
            break;
        }
    }
}

async fn poll_wallet(auth: Arc<TokenManager>, cancel: CancellationToken) {
    loop {
        if auth.auth_dead().await {
            if sleep_cancellable(30_000, &cancel).await {
                break;
            }
            continue;
        }
        let (wallet_res, limits_res) = tokio::join!(
            auth.api_fetch("/wallet", reqwest::Method::GET, None),
            auth.api_fetch("/ads/limits", reqwest::Method::GET, None)
        );

        let mut pending_cents = 0u64;
        let mut cleared_cents = 0u64;
        let mut earned_day_micros = 0u64;

        if let Ok(Some(res)) = wallet_res {
            if res.status().is_success() {
                if let Ok(w) = res.json::<Value>().await {
                    pending_cents = num_or(&w, "pendingCents", 0);
                    cleared_cents = num_or(&w, "clearedCents", 0);
                }
            }
        }
        if let Ok(Some(res)) = limits_res {
            if res.status().is_success() {
                if let Ok(l) = res.json::<Value>().await {
                    earned_day_micros = num_or(&l, "earnedDayMicros", 0);
                }
            }
        }

        let total_usd = (pending_cents + cleared_cents) as f64 / 100.0;
        let today_usd = earned_day_micros as f64 / 100000.0;
        let _ = auth.events_log(format!(
            "Wallet: pending={pending_cents}¢ · cleared={cleared_cents}¢ · dayMicros={earned_day_micros}"
        ));
        let _ = auth.events().send(UserEvent::Earnings(json!({
            "type": "earnings",
            "profileName": auth.name,
            "todayUsd": today_usd,
            "lifetimeUsd": total_usd,
            "pendingCents": pending_cents,
            "clearedCents": cleared_cents,
            "earnedDayMicros": earned_day_micros,
        })));

        if sleep_cancellable(WALLET_POLL_MS, &cancel).await {
            break;
        }
    }
}
