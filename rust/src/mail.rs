//! IMAP polling for magic-link emails (e.g. Gmail app-password access to a
//! catch-all/forwarded inbox). Runs blocking inside `tokio::task::spawn_blocking`.

use anyhow::{Context, Result};
use serde::Deserialize;
use std::path::PathBuf;

#[derive(Debug, Clone, Deserialize)]
pub struct ImapConfig {
    pub host: String,
    #[serde(default = "default_port")]
    pub port: u16,
    pub user: String,
    pub pass: String,
    #[serde(default = "default_mailbox")]
    pub mailbox: String,
}

fn default_port() -> u16 {
    993
}
fn default_mailbox() -> String {
    "INBOX".to_string()
}

/// Load `imap.toml` sitting next to config.toml. Returns None when absent or
/// incomplete — the auto-add feature then reports "imap not configured".
pub fn load_imap_config() -> Option<ImapConfig> {
    let mut path = crate::db::config_path();
    path.set_file_name("imap.toml");
    let text = std::fs::read_to_string(&path).ok()?;
    let cfg: ImapConfig = toml::from_str(&text).ok()?;
    if cfg.host.is_empty() || cfg.user.is_empty() || cfg.pass.is_empty() {
        return None;
    }
    Some(cfg)
}

pub fn imap_config_path() -> PathBuf {
    let mut path = crate::db::config_path();
    path.set_file_name("imap.toml");
    path
}

/// Decode all text bodies (plain + html) of a raw RFC822 message.
fn collect_bodies(part: &mailparse::ParsedMail, out: &mut Vec<String>) {
    if part.ctype.mimetype.starts_with("text/") {
        if let Ok(body) = part.get_body() {
            out.push(body);
        }
    }
    for sub in &part.subparts {
        collect_bodies(sub, out);
    }
}

/// Extract candidate magic-link tokens from message text. Magic codes are
/// urlsafe-base64-ish (~40 chars, no dots); JWTs contain dots and won't match.
fn extract_tokens(text: &str, out: &mut Vec<String>) {
    let re = regex::Regex::new(r"[A-Za-z0-9_-]{30,}").unwrap();
    // Prefer values of `token=` query params first.
    let re_param = regex::Regex::new(r"[?&]token=([A-Za-z0-9_-]{20,})").unwrap();
    for cap in re_param.captures_iter(text) {
        if let Some(m) = cap.get(1) {
            let t = m.as_str().to_string();
            if !out.contains(&t) {
                out.push(t);
            }
        }
    }
    for m in re.find_iter(text) {
        let t = m.as_str().to_string();
        if !out.contains(&t) {
            out.push(t);
        }
    }
}

/// One-shot IMAP scan: returns candidate magic tokens from the newest
/// uwait emails addressed to `target_email` (To header substring match).
/// Newest messages first. Blocking — call inside spawn_blocking.
pub fn scan_for_magic_tokens(cfg: &ImapConfig, target_email: &str) -> Result<Vec<String>> {
    let tls = native_tls::TlsConnector::builder()
        .build()
        .context("building TLS connector")?;
    let client = imap::connect((cfg.host.as_str(), cfg.port), &cfg.host, &tls)
        .context("imap connect")?;
    let mut session = client
        .login(&cfg.user, &cfg.pass)
        .map_err(|e| anyhow::anyhow!("imap login failed: {}", e.0))?;

    let result = (|| -> Result<Vec<String>> {
        session
            .select(&cfg.mailbox)
            .context("imap select mailbox")?;
        let ids = session
            .search("FROM uwait")
            .context("imap search")?;
        let mut ids: Vec<u32> = ids.into_iter().collect();
        ids.sort_unstable_by(|a, b| b.cmp(a)); // newest first
        ids.truncate(12);

        let mut tokens: Vec<String> = Vec::new();
        for id in ids {
            let fetches = session
                .fetch(&id.to_string(), "RFC822")
                .context("imap fetch")?;
            for msg in &fetches {
                let Some(raw) = msg.body() else { continue };
                let Ok(mail) = mailparse::parse_mail(raw) else { continue };

                // Only trust mail actually addressed to the target inbox
                // address (Cloudflare forwarding preserves the original To).
                let to_ok = mail
                    .headers
                    .iter()
                    .filter(|h| h.get_key().eq_ignore_ascii_case("to"))
                    .any(|h| {
                        h.get_value()
                            .to_lowercase()
                            .contains(&target_email.to_lowercase())
                    });
                if !to_ok {
                    continue;
                }

                let mut bodies = Vec::new();
                collect_bodies(&mail, &mut bodies);
                for b in &bodies {
                    extract_tokens(b, &mut tokens);
                }
            }
            if !tokens.is_empty() {
                break; // newest matching email wins
            }
        }
        Ok(tokens)
    })();

    let _ = session.logout();
    result
}
