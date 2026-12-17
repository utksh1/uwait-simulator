use axum::{
    extract::{Path, State},
    http::{HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{delete, get, post},
    Json, Router,
};
use notify::{RecursiveMode, Watcher};
use serde_json::{json, Value};
use std::collections::{HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;
use tokio::sync::{mpsc, Mutex};
use tower_http::cors::{Any, CorsLayer};
use uwait_simulator::api::UserEvent;
use uwait_simulator::db::{self, ConfigStore, Profile};
use uwait_simulator::passkey::PasskeyStore;
use uwait_simulator::users::UserManager;

#[derive(Clone)]
struct AppState {
    inner: Arc<Mutex<AppInner>>,
    manager: Arc<UserManager>,
    client: reqwest::Client,
    passkeys: Arc<PasskeyStore>,
    dashboard_password: Arc<String>,
    instance_name: String,
    /// Background magic-auto jobs: id -> (last update, status JSON).
    jobs: Arc<Mutex<HashMap<String, (std::time::Instant, Value)>>>,
}

struct AppInner {
    logs: VecDeque<Value>,
    clients: HashMap<String, Value>,
    profiles: HashMap<String, Value>,
    user_status: HashMap<String, String>,
}

impl AppInner {
    fn new() -> Self {
        Self {
            logs: VecDeque::new(),
            clients: HashMap::new(),
            profiles: HashMap::new(),
            user_status: HashMap::new(),
        }
    }

    fn append_log(&mut self, msg: &str) {
        for line in msg.lines().filter(|l| !l.trim().is_empty()) {
            self.logs.push_back(json!({
                "time": chrono::Local::now().format("%H:%M:%S").to_string(),
                "message": line,
            }));
            if self.logs.len() > 200 {
                self.logs.pop_front();
            }
        }
    }
}

async fn handle_event(state: &AppState, event: UserEvent) {
    match event {
        UserEvent::Log { user, message } => {
            let line = match user {
                Some(u) => format!("[{u}] {message}"),
                None => message,
            };
            tracing::info!("{line}");
            state.inner.lock().await.append_log(&line);
        }
        UserEvent::ClientUpdate(msg) => {
            let name = msg
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            let mut entry = msg;
            entry["lastTickTime"] = json!(chrono::Local::now().format("%H:%M:%S").to_string());
            entry["updatedAt"] = json!(chrono::Utc::now().to_rfc3339());
            state.inner.lock().await.clients.insert(name, entry);
        }
        UserEvent::Earnings(msg) => {
            // Persist earnings events (append-only JSONL) so stats survive restarts.
            if let Ok(line) = serde_json::to_string(&msg) {
                append_stats_line(&line);
            }
            let name = msg
                .get("profileName")
                .and_then(|v| v.as_str())
                .unwrap_or("")
                .to_string();
            state.inner.lock().await.profiles.insert(
                name.clone(),
                json!({
                    "name": name,
                    "currentTodayUsd": msg.get("todayUsd").cloned().unwrap_or(json!(0)),
                    "currentLifetimeUsd": msg.get("lifetimeUsd").cloned().unwrap_or(json!(0)),
                    "pendingCents": msg.get("pendingCents").cloned().unwrap_or(json!(0)),
                    "clearedCents": msg.get("clearedCents").cloned().unwrap_or(json!(0)),
                    "earnedDayMicros": msg.get("earnedDayMicros").cloned().unwrap_or(json!(0)),
                }),
            );
        }
        UserEvent::Status { user, status } => {
            let mut inner = state.inner.lock().await;
            inner.user_status.insert(user.clone(), status.clone());
            if status == "degraded" || status == "auth_dead" {
                inner.append_log(&format!("SYSTEM: user '{user}' is {status}"));
            }
        }
    }
}

fn stats_path() -> std::path::PathBuf {
    std::env::var("UWAIT_STATS_PATH")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from("stats.jsonl"))
}

/// Append one stats line, rotating the file when it exceeds ~2MB
/// (keeps the newest ~5000 lines).
fn append_stats_line(line: &str) {
    use std::io::Write;
    let path = stats_path();
    if let Ok(meta) = std::fs::metadata(&path) {
        if meta.len() > 2 * 1024 * 1024 {
            if let Ok(contents) = std::fs::read_to_string(&path) {
                let tail: Vec<&str> = contents.lines().rev().take(5000).collect();
                let mut tail = tail;
                tail.reverse();
                let _ = std::fs::write(&path, tail.join("\n") + "\n");
            }
        }
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
    {
        let _ = writeln!(f, "{line}");
    }
}

/// Drop all persisted stats lines for a removed account.
fn remove_stats_for(name: &str) {
    let path = stats_path();
    let Ok(contents) = std::fs::read_to_string(&path) else {
        return;
    };
    let kept: Vec<&str> = contents
        .lines()
        .filter(|line| {
            serde_json::from_str::<Value>(line)
                .ok()
                .and_then(|v| {
                    v.get("profileName")
                        .and_then(|p| p.as_str())
                        .map(|p| p != name)
                })
                .unwrap_or(true)
        })
        .collect();
    if kept.len() != contents.lines().count() {
        let _ = std::fs::write(&path, kept.join("\n") + "\n");
    }
}

/// Remove a user's dashboard state (earnings profile, client, status).
fn prune_user_state(inner: &mut AppInner, name: &str) {
    inner.profiles.remove(name);
    inner.clients.remove(name);
    inner.user_status.remove(name);
}

/// Replay persisted earnings events on boot (latest snapshot per user wins).
/// Only restores accounts still present in config — deleted users stay deleted.
async fn load_persisted_stats(state: &AppState) {
    let Ok(contents) = std::fs::read_to_string(stats_path()) else {
        return;
    };
    let configured: std::collections::HashSet<String> = state
        .manager
        .store_all()
        .await
        .into_iter()
        .map(|p| p.name)
        .collect();
    let mut latest: HashMap<String, Value> = HashMap::new();
    for line in contents.lines() {
        if let Ok(msg) = serde_json::from_str::<Value>(line) {
            if msg.get("type").and_then(|v| v.as_str()) == Some("earnings") {
                if let Some(name) = msg.get("profileName").and_then(|v| v.as_str()) {
                    if configured.contains(name) {
                        latest.insert(name.to_string(), msg);
                    }
                }
            }
        }
    }
    let mut inner = state.inner.lock().await;
    for (name, msg) in latest {
        inner.profiles.insert(
            name.clone(),
            json!({
                "name": name,
                "currentTodayUsd": msg.get("todayUsd").cloned().unwrap_or(json!(0)),
                "currentLifetimeUsd": msg.get("lifetimeUsd").cloned().unwrap_or(json!(0)),
                "pendingCents": msg.get("pendingCents").cloned().unwrap_or(json!(0)),
                "clearedCents": msg.get("clearedCents").cloned().unwrap_or(json!(0)),
                "earnedDayMicros": msg.get("earnedDayMicros").cloned().unwrap_or(json!(0)),
            }),
        );
    }
}

fn authorized(headers: &HeaderMap, password: &str) -> bool {
    if password.is_empty() {
        return true;
    }
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.strip_prefix("Bearer ") == Some(password))
        .unwrap_or(false)
}

async fn is_authorized(state: &AppState, headers: &HeaderMap) -> bool {
    if authorized(headers, &state.dashboard_password) {
        return true;
    }
    // Passkey session token?
    if let Some(token) = headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
    {
        return state.passkeys.valid_session(token).await;
    }
    false
}

async fn check_auth(state: &AppState, headers: &HeaderMap) -> Result<(), StatusCode> {
    if is_authorized(state, headers).await {
        Ok(())
    } else {
        Err(StatusCode::UNAUTHORIZED)
    }
}

async fn root(State(state): State<AppState>) -> Json<Value> {
    let running = state.manager.is_running().await;
    Json(json!({
        "status": "ok",
        "service": "uwait-simulator",
        "running": running,
    }))
}

async fn health() -> &'static str {
    "ok"
}

#[derive(serde::Deserialize)]
struct LoginBody {
    password: Option<String>,
}

async fn login(State(state): State<AppState>, Json(body): Json<LoginBody>) -> impl IntoResponse {
    if body.password.as_deref() == Some(state.dashboard_password.as_str()) {
        return (StatusCode::OK, Json(json!({ "success": true })));
    }
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({ "error": "Invalid password" })),
    )
}

async fn api_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    check_auth(&state, &headers).await?;
    let inner = state.inner.lock().await;
    let users = state.manager.users().await;
    let config_profiles = state.manager.store_all().await;
    Ok(Json(json!({
        "running": state.manager.is_running().await,
        "instanceName": state.instance_name,
        "configProfiles": config_profiles,
        "users": users,
        "profiles": inner.profiles.values().collect::<Vec<_>>(),
        "clients": inner.clients.values().collect::<Vec<_>>(),
        "logs": inner.logs.iter().collect::<Vec<_>>(),
    })))
}

async fn api_start(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    check_auth(&state, &headers).await?;
    state.manager.start_all().await;
    Ok(Json(json!({ "success": true })))
}

async fn api_stop(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    check_auth(&state, &headers).await?;
    state.manager.stop_all().await;
    Ok(Json(json!({ "success": true })))
}

async fn api_clear_logs(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    check_auth(&state, &headers).await?;
    state.inner.lock().await.logs.clear();
    Ok(Json(json!({ "success": true })))
}

/// Prometheus-style metrics endpoint.
async fn api_metrics(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<([(axum::http::HeaderName, &'static str); 1], String), StatusCode> {
    check_auth(&state, &headers).await?;
    let inner = state.inner.lock().await;
    let mut out = String::with_capacity(4096);
    out.push_str("# HELP uwait_user_running Whether the user actor is running.\n# TYPE uwait_user_running gauge\n");
    for (name, status) in &inner.user_status {
        out.push_str(&format!(
            "uwait_user_running{{user=\"{name}\",status=\"{status}\"}} 1\n"
        ));
    }
    out.push_str("# HELP uwait_ticks_total Scheduler ticks per user.\n# TYPE uwait_ticks_total counter\n");
    out.push_str("# HELP uwait_impressions_total Valid impressions per user.\n# TYPE uwait_impressions_total counter\n");
    out.push_str("# HELP uwait_revenue_micros_total Revenue in micros per user.\n# TYPE uwait_revenue_micros_total counter\n");
    for (name, c) in &inner.clients {
        let ticks = c.get("ticks").and_then(|v| v.as_u64()).unwrap_or(0);
        let billing = c.get("billing_count").and_then(|v| v.as_u64()).unwrap_or(0);
        let rev = c.get("revenueMicros").and_then(|v| v.as_u64()).unwrap_or(0);
        out.push_str(&format!("uwait_ticks_total{{user=\"{name}\"}} {ticks}\n"));
        out.push_str(&format!("uwait_impressions_total{{user=\"{name}\"}} {billing}\n"));
        out.push_str(&format!("uwait_revenue_micros_total{{user=\"{name}\"}} {rev}\n"));
    }
    Ok((
        [(axum::http::header::CONTENT_TYPE, "text/plain; version=0.0.4")],
        out,
    ))
}

async fn api_config(
    State(state): State<AppState>,
    headers: HeaderMap,
    body: axum::body::Bytes,
) -> Result<Json<Value>, StatusCode> {
    check_auth(&state, &headers).await?;
    let profiles: Vec<Profile> =
        serde_json::from_slice(&body).map_err(|_| StatusCode::BAD_REQUEST)?;
    let old_names: std::collections::HashSet<String> = state
        .manager
        .store_all()
        .await
        .into_iter()
        .map(|p| p.name)
        .collect();
    let new_names: std::collections::HashSet<String> =
        profiles.iter().map(|p| p.name.clone()).collect();
    state.manager.replace_config(profiles).await;
    {
        let mut inner = state.inner.lock().await;
        for name in old_names.difference(&new_names) {
            prune_user_state(&mut inner, name);
        }
    }
    for name in old_names.difference(&new_names) {
        remove_stats_for(name);
    }
    Ok(Json(json!({ "success": true })))
}

// ---------- per-user endpoints ----------

async fn api_users(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    check_auth(&state, &headers).await?;
    Ok(Json(json!({ "users": state.manager.users().await })))
}

async fn user_action(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
    action: &str,
) -> Result<Json<Value>, StatusCode> {
    check_auth(&state, &headers).await?;
    let ok = match action {
        "start" => state.manager.start_user(&name).await,
        "stop" => state.manager.stop_user(&name).await,
        "restart" => state.manager.restart_user(&name).await,
        _ => return Err(StatusCode::BAD_REQUEST),
    };
    Ok(Json(json!({ "success": ok })))
}

async fn api_user_start(
    state: State<AppState>,
    headers: HeaderMap,
    path: Path<String>,
) -> Result<Json<Value>, StatusCode> {
    user_action(state, headers, path, "start").await
}

async fn api_user_stop(
    state: State<AppState>,
    headers: HeaderMap,
    path: Path<String>,
) -> Result<Json<Value>, StatusCode> {
    user_action(state, headers, path, "stop").await
}

async fn api_user_restart(
    state: State<AppState>,
    headers: HeaderMap,
    path: Path<String>,
) -> Result<Json<Value>, StatusCode> {
    user_action(state, headers, path, "restart").await
}

#[derive(serde::Deserialize)]
struct AddUserBody {
    name: Option<String>,
    #[serde(rename = "accessToken")]
    access_token: Option<String>,
    #[serde(rename = "refreshToken")]
    refresh_token: Option<String>,
    scale: Option<u32>,
}

async fn api_user_add(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<AddUserBody>,
) -> Result<Json<Value>, StatusCode> {
    check_auth(&state, &headers).await?;

    // Verify credentials against uwait BEFORE adding — reject bad tokens.
    // Accepts refresh tokens, web bearer tokens, and one-time claim codes.
    let mut access_token = body.access_token;
    let mut refresh_token = body.refresh_token;
    if refresh_token.is_none() && access_token.is_none() {
        return Ok(Json(json!({ "success": false, "error": "accessToken or refreshToken is required" })));
    }
    if let Some(raw) = refresh_token.clone().or_else(|| access_token.clone()) {
        match uwait_simulator::api::resolve_tokens(&state.client, &raw).await {
            Some((at, rt)) => {
                access_token = Some(at);
                refresh_token = if rt.is_empty() { refresh_token } else { Some(rt) };
            }
            None => {
                // Access-token-only fallback: a plain JWT won't work with
                // extension/connect, so verify it against /wallet instead.
                if refresh_token.is_none() {
                    if let Some(at) = access_token.as_deref() {
                        let ok = state
                            .client
                            .get(format!("{}/wallet", uwait_simulator::api::API_BASE))
                            .header("Authorization", format!("Bearer {at}"))
                            .send()
                            .await
                            .map(|r| r.status().is_success())
                            .unwrap_or(false);
                        if !ok {
                            return Ok(Json(json!({
                                "success": false,
                                "error": "access token rejected by uwait"
                            })));
                        }
                    }
                } else {
                    return Ok(Json(json!({
                        "success": false,
                        "error": "token rejected by uwait — not a valid refresh token, web token, magic link, or claim code (check server logs for which step failed)"
                    })));
                }
            }
        }
    }

    Ok(add_verified_user(&state, body.name, access_token, refresh_token, body.scale).await)
}

/// Shared tail of account creation: fetch uwait username, dedupe the name,
/// persist the profile and start the worker.
async fn add_verified_user(
    state: &AppState,
    name_hint: Option<String>,
    access_token: Option<String>,
    refresh_token: Option<String>,
    scale: Option<u32>,
) -> Json<Value> {
    // Prefer the real uwait username over a generated label.
    let fetched = match access_token.as_deref() {
        Some(at) => uwait_simulator::api::fetch_username(&state.client, at).await,
        None => None,
    };
    let base = name_hint
        .clone()
        .or_else(|| fetched.as_deref().map(uwait_simulator::api::sanitize_name))
        .unwrap_or_else(|| {
            let suffix = uwait_simulator::api::now_ms().to_string();
            format!("uwait_account_{}", &suffix[suffix.len() - 4..])
        });

    // Deduplicate against existing accounts.
    let existing: std::collections::HashSet<String> = state
        .manager
        .store_all()
        .await
        .into_iter()
        .map(|p| p.name)
        .collect();
    let mut name = base.clone();
    let mut n = 2;
    while existing.contains(&name) {
        name = format!("{base}_{n}");
        n += 1;
    }

    let profile = Profile {
        name,
        access_token,
        refresh_token,
        scale: scale.unwrap_or(3),
        cooldown_ms: None,
        min_visible_ms: None,
    };
    match state.manager.add_account(profile).await {
        Ok(name) => Json(json!({ "success": true, "name": name })),
        Err(err) => Json(json!({ "success": false, "error": err })),
    }
}

#[derive(serde::Deserialize)]
struct MagicLinkBody {
    email: String,
    #[serde(rename = "referralCode")]
    referral_code: Option<String>,
}

/// Send a uwait magic-link email. Returns uwait's JSON body on success.
async fn send_magic_link_req(
    client: &reqwest::Client,
    email: &str,
    referral_code: Option<&str>,
) -> Result<Value, String> {
    let mut payload = json!({
        "email": email,
        "intendedRole": "user",
        "locale": "en",
    });
    if let Some(rc) = referral_code.map(str::trim).filter(|s| !s.is_empty()) {
        payload["referralCode"] = json!(rc);
    }
    let res = client
        .post(format!("{}/auth/magic-link", uwait_simulator::api::API_BASE))
        .json(&payload)
        .send()
        .await
        .map_err(|e| e.to_string())?;
    let status = res.status();
    let body: Value = res.json().await.unwrap_or(json!({}));
    if status.is_success() {
        Ok(body)
    } else {
        let err = body
            .get("error")
            .or_else(|| body.get("message"))
            .or_else(|| body.get("code"))
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .unwrap_or_else(|| format!("HTTP {status}"));
        Err(format!("{err}{}", body.get("code").and_then(|c| c.as_str()).map(|c| format!(" [{c}]")).unwrap_or_default()))
    }
}

/// Proxy uwait's magic-link request so new accounts can be paired from the UI.
async fn api_magic_link(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<MagicLinkBody>,
) -> Result<Json<Value>, StatusCode> {
    check_auth(&state, &headers).await?;
    let email = body.email.trim();
    if !email.contains('@') {
        return Ok(Json(json!({ "success": false, "error": "valid email required" })));
    }
    match send_magic_link_req(&state.client, email, body.referral_code.as_deref()).await {
        Ok(body) => {
            let msg = body
                .get("message")
                .and_then(|v| v.as_str())
                .map(str::to_string)
                .unwrap_or_else(|| "magic link sent".to_string());
            Ok(Json(json!({ "success": true, "message": msg, "raw": body })))
        }
        Err(err) => Ok(Json(json!({ "success": false, "error": err }))),
    }
}

#[derive(serde::Deserialize)]
struct MagicAutoBody {
    email: String,
    name: Option<String>,
    #[serde(rename = "referralCode")]
    referral_code: Option<String>,
}

fn job_set(state: &AppState, id: &str, status: Value) {
    let state = state.clone();
    let id = id.to_string();
    tokio::spawn(async move {
        let mut jobs = state.jobs.lock().await;
        jobs.insert(id, (std::time::Instant::now(), status));
        // Prune finished jobs older than 15 minutes.
        let cutoff = std::time::Instant::now() - std::time::Duration::from_secs(900);
        jobs.retain(|_, (t, _)| *t > cutoff);
    });
}

fn job_err(state: &AppState, id: &str, step: &str, error: String) {
    job_set(
        state,
        id,
        json!({ "step": step, "done": true, "failed": true, "error": error }),
    );
}

/// Fully automated account add (background job): magic link -> IMAP poll ->
/// token exchange -> account creation. Progress is reported via
/// GET /api/magic-auto/{id}.
async fn api_magic_auto(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<MagicAutoBody>,
) -> Result<Json<Value>, StatusCode> {
    check_auth(&state, &headers).await?;
    let email = body.email.trim().to_lowercase();
    if !email.contains('@') {
        return Ok(Json(json!({ "success": false, "error": "valid email required" })));
    }
    let Some(imap_cfg) = uwait_simulator::mail::load_imap_config() else {
        return Ok(Json(json!({
            "success": false,
            "error": "imap.toml not configured on the server"
        })));
    };

    let job_id = format!("{:x}{:x}", uwait_simulator::api::now_ms(), fastrand::u64(..));
    job_set(&state, &job_id, json!({ "step": "queued", "done": false }));

    let st = state.clone();
    let jid = job_id.clone();
    tokio::spawn(async move {
        run_magic_auto(st, jid, email, body.name, body.referral_code, imap_cfg).await;
    });
    Ok(Json(json!({ "success": true, "job": job_id })))
}

async fn run_magic_auto(
    state: AppState,
    job_id: String,
    email: String,
    name_hint: Option<String>,
    referral_code: Option<String>,
    imap_cfg: uwait_simulator::mail::ImapConfig,
) {
    // Step 1: ask uwait to email the magic link.
    job_set(&state, &job_id, json!({ "step": "send", "done": false }));
    if let Err(err) =
        send_magic_link_req(&state.client, &email, referral_code.as_deref()).await
    {
        job_err(&state, &job_id, "send", format!("magic link request failed: {err}"));
        return;
    }

    // Step 2: poll Gmail for the email addressed to this account.
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(150);
    let mut tried = std::collections::HashSet::new();
    let mut attempt = 0u32;
    loop {
        attempt += 1;
        job_set(
            &state,
            &job_id,
            json!({ "step": "wait_email", "done": false, "attempt": attempt }),
        );
        let cfg = imap_cfg.clone();
        let target = email.clone();
        let scan = tokio::task::spawn_blocking(move || {
            uwait_simulator::mail::scan_for_magic_tokens(&cfg, &target)
        })
        .await;
        match scan {
            Ok(Ok(tokens)) => {
                for tok in tokens {
                    if !tried.insert(tok.clone()) {
                        continue;
                    }
                    // Step 3: exchange the code for extension tokens.
                    job_set(&state, &job_id, json!({ "step": "exchange", "done": false }));
                    if let Some((at, rt)) =
                        uwait_simulator::api::magic_link_to_pair(&state.client, &tok).await
                    {
                        // Step 4: create the account.
                        job_set(&state, &job_id, json!({ "step": "add_account", "done": false }));
                        let result = add_verified_user(
                            &state,
                            name_hint.clone(),
                            Some(at),
                            if rt.is_empty() { None } else { Some(rt) },
                            None,
                        )
                        .await;
                        let v = result.0;
                        if v.get("success").and_then(|s| s.as_bool()).unwrap_or(false) {
                            job_set(
                                &state,
                                &job_id,
                                json!({
                                    "step": "done", "done": true,
                                    "name": v.get("name").cloned().unwrap_or(json!(null)),
                                }),
                            );
                        } else {
                            job_err(
                                &state,
                                &job_id,
                                "add_account",
                                v.get("error")
                                    .and_then(|e| e.as_str())
                                    .unwrap_or("failed to add account")
                                    .to_string(),
                            );
                        }
                        return;
                    }
                }
            }
            Ok(Err(err)) => {
                tracing::debug!("magic-auto: imap scan failed: {err}");
            }
            Err(err) => {
                tracing::warn!("magic-auto: imap scan task failed: {err}");
            }
        }
        if std::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_secs(5)).await;
    }

    job_err(
        &state,
        &job_id,
        "wait_email",
        "magic link email not received within 2.5 minutes — check the inbox and try again"
            .to_string(),
    );
}

async fn api_magic_auto_status(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(id): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    check_auth(&state, &headers).await?;
    let jobs = state.jobs.lock().await;
    match jobs.get(&id) {
        Some((_, status)) => Ok(Json(status.clone())),
        None => Ok(Json(json!({ "step": "error", "done": true, "failed": true, "error": "unknown or expired job" }))),
    }
}

async fn api_user_remove(
    State(state): State<AppState>,
    headers: HeaderMap,
    Path(name): Path<String>,
) -> Result<Json<Value>, StatusCode> {
    check_auth(&state, &headers).await?;
    let ok = state.manager.remove_account(&name).await;
    if ok {
        remove_stats_for(&name);
        let mut inner = state.inner.lock().await;
        prune_user_state(&mut inner, &name);
    }
    Ok(Json(json!({ "success": ok })))
}

/// Watch config.toml (and its parent dir, since saves are atomic renames)
/// and live-sync users when the file changes externally — e.g. hand edits
/// or `mint` appending an account.
fn spawn_config_watcher(
    manager: Arc<UserManager>,
    store: Arc<ConfigStore>,
    events: mpsc::UnboundedSender<UserEvent>,
) {
    let path = db::config_path();
    let watch_dir = path
        .parent()
        .map(|p| p.to_path_buf())
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    let file_name = path.file_name().map(|n| n.to_os_string());
    let Some(file_name) = file_name else { return };

    let (debounce_tx, mut debounce_rx) = mpsc::unbounded_channel::<()>();
    let mut watcher = match notify::recommended_watcher(
        move |res: Result<notify::Event, notify::Error>| {
            if let Ok(ev) = res {
                if ev.paths
                    .iter()
                    .any(|p| p.file_name() == Some(file_name.as_os_str()))
                {
                    let _ = debounce_tx.send(());
                }
            }
        },
    ) {
        Ok(w) => w,
        Err(err) => {
            tracing::warn!("CONFIG WATCHER: failed to create watcher: {err}");
            return;
        }
    };
    if let Err(err) = watcher.watch(&watch_dir, RecursiveMode::NonRecursive) {
        tracing::warn!("CONFIG WATCHER: failed to watch {}: {err}", watch_dir.display());
        return;
    }

    tokio::spawn(async move {
        let _watcher = watcher; // keep alive for the task's lifetime
        while debounce_rx.recv().await.is_some() {
            // Debounce: saves produce multiple fs events (tmp write + rename)
            tokio::time::sleep(Duration::from_millis(400)).await;
            while debounce_rx.try_recv().is_ok() {}

            let profiles = db::load_config().await;
            let count = profiles.len();
            store.set_all(profiles).await;
            manager.sync().await;
            let _ = events.send(UserEvent::Log {
                user: None,
                message: format!("config.toml changed; synced {count} account(s)"),
            });
        }
    });
}

// ---------- passkey (WebAuthn) endpoints ----------

#[derive(serde::Deserialize)]
struct PasskeyName {
    name: Option<String>,
}

#[derive(serde::Deserialize)]
struct PasskeyVerify {
    name: Option<String>,
    credential: Option<Value>,
    state: Option<Value>,
}

async fn pk_register_options(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PasskeyName>,
) -> Result<Json<Value>, StatusCode> {
    check_auth(&state, &headers).await?;
    let name = body.name.unwrap_or_else(|| "admin".to_string());
    match state.passkeys.register_options(&name).await {
        Ok((options, st)) => Ok(Json(json!({ "options": options, "state": st }))),
        Err(e) => {
            tracing::warn!("passkey register_options failed: {e}");
            Err(StatusCode::INTERNAL_SERVER_ERROR)
        }
    }
}

async fn pk_register_verify(
    State(state): State<AppState>,
    headers: HeaderMap,
    Json(body): Json<PasskeyVerify>,
) -> Result<Json<Value>, StatusCode> {
    check_auth(&state, &headers).await?;
    let (Some(credential), Some(st)) = (body.credential, body.state) else {
        return Err(StatusCode::BAD_REQUEST);
    };
    let name = body.name.unwrap_or_else(|| "admin".to_string());
    match state.passkeys.register_verify(&name, credential, st).await {
        Ok(()) => Ok(Json(json!({ "success": true }))),
        Err(e) => {
            tracing::warn!("passkey register_verify failed: {e}");
            Err(StatusCode::BAD_REQUEST)
        }
    }
}

async fn pk_login_options(State(state): State<AppState>) -> Result<Json<Value>, StatusCode> {
    match state.passkeys.login_options().await {
        Ok((options, st)) => Ok(Json(json!({ "options": options, "state": st }))),
        Err(_) => Err(StatusCode::NOT_FOUND), // no passkeys registered
    }
}

async fn pk_login_verify(
    State(state): State<AppState>,
    Json(body): Json<PasskeyVerify>,
) -> Result<Json<Value>, StatusCode> {
    let (Some(credential), Some(st)) = (body.credential, body.state) else {
        return Err(StatusCode::BAD_REQUEST);
    };
    match state.passkeys.login_verify(credential, st).await {
        Ok(token) => Ok(Json(json!({ "success": true, "token": token }))),
        Err(e) => {
            tracing::warn!("passkey login_verify failed: {e}");
            Err(StatusCode::UNAUTHORIZED)
        }
    }
}

async fn pk_status(
    State(state): State<AppState>,
    headers: HeaderMap,
) -> Result<Json<Value>, StatusCode> {
    check_auth(&state, &headers).await?;
    Ok(Json(json!({ "credentials": state.passkeys.credential_count().await })))
}

#[tokio::main]
async fn main() {
    tracing_subscriber::fmt::init();
    let _ = dotenvy::dotenv();

    let port: u16 = std::env::var("PORT")
        .ok()
        .and_then(|p| p.parse().ok())
        .unwrap_or(3002);
    let dashboard_password = std::env::var("DASHBOARD_PASSWORD")
        .unwrap_or_else(|_| "Ankitsin".to_string());
    let instance_name = std::env::var("INSTANCE_NAME")
        .unwrap_or_else(|_| "uwait_render".to_string());

    let store = Arc::new(ConfigStore::load().await);
    let (tx, mut rx) = mpsc::unbounded_channel();
    let events_tx = tx.clone();

    // Shared HTTP client: connection pooling + HTTP/2 across all users.
    let client = reqwest::Client::builder()
        .timeout(Duration::from_secs(30))
        .pool_max_idle_per_host(32)
        .build()
        .expect("failed to build HTTP client");

    let manager = Arc::new(UserManager::new(store.clone(), client.clone(), tx));

    let passkeys = Arc::new(
        PasskeyStore::new().expect("failed to init passkey store"),
    );

    let state = AppState {
        inner: Arc::new(Mutex::new(AppInner::new())),
        manager: manager.clone(),
        client,
        passkeys,
        dashboard_password: Arc::new(dashboard_password),
        instance_name,
        jobs: Arc::new(Mutex::new(HashMap::new())),
    };

    // Event aggregator: user task events -> dashboard state
    {
        let state = state.clone();
        tokio::spawn(async move {
            while let Some(event) = rx.recv().await {
                handle_event(&state, event).await;
            }
        });
    }

    // Live-reload config.toml on external edits
    spawn_config_watcher(manager.clone(), store.clone(), events_tx);

    let cors = CorsLayer::new()
        .allow_origin(Any)
        .allow_methods([
            axum::http::Method::GET,
            axum::http::Method::POST,
            axum::http::Method::DELETE,
            axum::http::Method::OPTIONS,
        ])
        .allow_headers([
            axum::http::header::AUTHORIZATION,
            axum::http::header::CONTENT_TYPE,
        ]);

    let app = Router::new()
        .route("/", get(root))
        .route("/health", get(health))
        .route("/api/login", post(login))
        .route("/api/status", get(api_status))
        .route("/api/start", post(api_start))
        .route("/api/stop", post(api_stop))
        .route("/api/clear-logs", post(api_clear_logs))
        .route("/api/config", post(api_config))
        .route("/api/metrics", get(api_metrics))
        .route("/api/users", get(api_users).post(api_user_add))
        .route("/api/magic-link", post(api_magic_link))
        .route("/api/magic-auto", post(api_magic_auto))
        .route("/api/magic-auto/{id}", get(api_magic_auto_status))
        .route("/api/users/{name}/start", post(api_user_start))
        .route("/api/users/{name}/stop", post(api_user_stop))
        .route("/api/users/{name}/restart", post(api_user_restart))
        .route("/api/users/{name}", delete(api_user_remove))
        .route("/api/passkey/register/options", post(pk_register_options))
        .route("/api/passkey/register/verify", post(pk_register_verify))
        .route("/api/passkey/login/options", post(pk_login_options))
        .route("/api/passkey/login/verify", post(pk_login_verify))
        .route("/api/passkey/status", get(pk_status))
        .layer(cors)
        .with_state(state.clone());

    // Replay persisted earnings stats from previous runs
    load_persisted_stats(&state).await;

    let listener = tokio::net::TcpListener::bind(("0.0.0.0", port))
        .await
        .expect("failed to bind port");
    println!("\nuwait Simulator Backend live at http://localhost:{port}\n");

    // Boot: sync users from config.toml (starts all configured accounts)
    let cfg = store.all().await;
    if cfg.is_empty() {
        println!("SYSTEM: No accounts in config. Set UWAIT_CONFIG_JSON or add via /api/users.");
    } else {
        manager.sync().await;
        println!("SYSTEM: Started {} user(s) from config.", cfg.len());
    }

    // Keep-alive self-ping on Render if RENDER_EXTERNAL_URL is set
    if let Ok(base) = std::env::var("RENDER_EXTERNAL_URL") {
        tokio::spawn(async move {
            let client = reqwest::Client::new();
            loop {
                tokio::time::sleep(Duration::from_secs(600)).await;
                let _ = client.get(format!("{base}/health")).send().await;
            }
        });
    }

    axum::serve(listener, app).await.expect("server error");
}
