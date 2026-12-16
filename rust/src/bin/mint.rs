use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use uwait_simulator::api::API_BASE;
use uwait_simulator::db::{save_config, Profile};

fn ask(prompt: &str) -> io::Result<String> {
    print!("{prompt}");
    io::stdout().flush()?;
    let mut line = String::new();
    io::stdin().lock().read_line(&mut line)?;
    Ok(line.trim().to_string())
}

fn find_username(v: &Value) -> Option<String> {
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

async fn fetch_username(client: &reqwest::Client, access_token: &str) -> Option<String> {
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

fn sanitize_name(raw: &str) -> String {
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

async fn save_account(access_token: &str, refresh_token: &str, username: Option<String>) {
    let mut accounts = uwait_simulator::db::load_config().await;

    // Prefer the real uwait username; fall back to a generated label
    let base = username
        .as_deref()
        .map(sanitize_name)
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| {
            let suffix = uwait_simulator::api::now_ms().to_string();
            format!("uwait_account_{}", &suffix[suffix.len() - 4..])
        });
    let mut name = base.clone();
    let mut n = 2;
    while accounts.iter().any(|a| a.name == name) {
        name = format!("{base}_{n}");
        n += 1;
    }

    accounts.push(Profile {
        name: name.clone(),
        access_token: Some(access_token.to_string()),
        refresh_token: Some(refresh_token.to_string()),
        scale: 3,
        cooldown_ms: None,
        min_visible_ms: None,
    });

    match save_config(&accounts).await {
        Ok(()) => {
            println!("\nAccount '{name}' saved to config.toml ({total} account(s) total).",
                total = accounts.len());
            println!("Restarting or ready for ./start.sh.");
        }
        Err(err) => {
            eprintln!("Failed to save config.toml: {err}");
            std::process::exit(1);
        }
    }
}

async fn post_json(client: &reqwest::Client, url: &str, body: Value) -> reqwest::Response {
    client
        .post(url)
        .header("Content-Type", "application/json")
        .json(&body)
        .send()
        .await
        .expect("request failed")
}

async fn claim(client: &reqwest::Client, code: &str) -> (Option<String>, Option<String>) {
    let res = post_json(
        client,
        &format!("{API_BASE}/auth/extension/claim"),
        json!({ "code": code }),
    )
    .await;
    if !res.status().is_success() {
        eprintln!(
            "auth/extension/claim failed ({}): {}",
            res.status(),
            res.text().await.unwrap_or_default()
        );
        std::process::exit(1);
    }
    let data: Value = res.json().await.unwrap_or(json!({}));
    (
        data.get("accessToken")
            .and_then(|v| v.as_str())
            .map(str::to_string),
        data.get("refreshToken")
            .and_then(|v| v.as_str())
            .map(str::to_string),
    )
}

async fn extension_connect(client: &reqwest::Client, token: &str) -> String {
    let res = client
        .post(format!("{API_BASE}/auth/extension/connect"))
        .header("Content-Type", "application/json")
        .header("Authorization", format!("Bearer {token}"))
        .send()
        .await
        .expect("request failed");
    if !res.status().is_success() {
        eprintln!(
            "auth/extension/connect failed ({}): {}",
            res.status(),
            res.text().await.unwrap_or_default()
        );
        std::process::exit(1);
    }
    let data: Value = res.json().await.unwrap_or(json!({}));
    data.get("code")
        .and_then(|v| v.as_str())
        .unwrap_or_default()
        .to_string()
}

#[tokio::main]
async fn main() {
    let _ = dotenvy::dotenv();

    println!("\n=================================================");
    println!("uwait Account Pairing");
    println!("=================================================");
    println!("Choose a method:");
    println!("  1) Email & Password (uwait.co account)");
    println!("  2) Paste Refresh Token or Web Bearer Token");
    println!("  3) Paste one-time Extension Claim Code");

    let choice = ask("\nSelect [1/2/3]: ").unwrap_or_default();
    let client = reqwest::Client::new();

    match choice.as_str() {
        "1" => {
            let email = ask("Email: ").unwrap_or_default();
            let password = ask("Password: ").unwrap_or_default();
            let res = post_json(
                &client,
                &format!("{API_BASE}/auth/login"),
                json!({ "email": email, "password": password }),
            )
            .await;
            if !res.status().is_success() {
                eprintln!(
                    "Login failed ({}): {}",
                    res.status(),
                    res.text().await.unwrap_or_default()
                );
                std::process::exit(1);
            }
            let login_data: Value = res.json().await.unwrap_or(json!({}));
            let web_token = login_data
                .get("accessToken")
                .or_else(|| login_data.get("token"))
                .and_then(|v| v.as_str())
                .map(str::to_string);
            let Some(web_token) = web_token else {
                eprintln!("Login response missing accessToken.");
                std::process::exit(1);
            };
            let code = extension_connect(&client, &web_token).await;
            let (at, rt) = claim(&client, &code).await;
            let at = at.unwrap_or_default();
            let username = fetch_username(&client, &at).await;
            save_account(&at, &rt.unwrap_or_default(), username).await;
        }
        "2" => {
            let raw = ask("Paste Refresh Token or Web Bearer Token: ").unwrap_or_default();
            // Strip a leading "Bearer " (case-insensitive) like the JS regex did.
            let tok = if raw.len() >= 7 && raw[..7].eq_ignore_ascii_case("bearer ") {
                raw[7..].trim().to_string()
            } else {
                raw
            };

            // Try refresh first
            let res = post_json(
                &client,
                &format!("{API_BASE}/auth/refresh"),
                json!({ "refreshToken": tok }),
            )
            .await;
            if res.status().is_success() {
                let d: Value = res.json().await.unwrap_or(json!({}));
                let at = d.get("accessToken").and_then(|v| v.as_str()).unwrap_or_default();
                let rt = d
                    .get("refreshToken")
                    .and_then(|v| v.as_str())
                    .unwrap_or(&tok);
                let username = fetch_username(&client, at).await;
                save_account(at, rt, username).await;
            } else {
                // Try as web Bearer token -> connect -> claim
                let refresh_status = res.status();
                let code = extension_connect(&client, &tok).await;
                let _ = refresh_status;
                let (at, rt) = claim(&client, &code).await;
                let at = at.unwrap_or_default();
                let username = fetch_username(&client, &at).await;
                save_account(&at, &rt.unwrap_or_default(), username).await;
            }
        }
        "3" => {
            let code = ask("Paste Claim Code: ").unwrap_or_default();
            let (at, rt) = claim(&client, &code).await;
            let at = at.unwrap_or_default();
            let username = fetch_username(&client, &at).await;
            save_account(&at, &rt.unwrap_or_default(), username).await;
        }
        _ => {
            eprintln!("Invalid option.");
            std::process::exit(1);
        }
    }
}
