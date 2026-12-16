use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use tokio::sync::Mutex;

/// An uwait account profile, persisted in config.toml as [[account]] entries.
/// Serialized with camelCase keys to match the original config.json format.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Profile {
    pub name: String,
    #[serde(default)]
    pub access_token: Option<String>,
    #[serde(default)]
    pub refresh_token: Option<String>,
    #[serde(default = "default_scale")]
    pub scale: u32,
    /// Optional per-user overrides for the ad scheduler (ms).
    #[serde(default)]
    pub cooldown_ms: Option<u64>,
    #[serde(default)]
    pub min_visible_ms: Option<u64>,
}

fn default_scale() -> u32 {
    3
}

#[derive(Debug, Serialize, Deserialize, Default)]
struct ConfigFile {
    #[serde(default)]
    account: Vec<Profile>,
}

/// Resolve the config file path: UWAIT_CONFIG_PATH env var, else ./config.toml
pub fn config_path() -> PathBuf {
    if let Ok(p) = std::env::var("UWAIT_CONFIG_PATH") {
        return PathBuf::from(p);
    }
    PathBuf::from("config.toml")
}

/// Load profiles from config.toml.
///
/// Mirrors db.js loadConfig(): falls back to the UWAIT_CONFIG_JSON env var
/// (JSON array, used for initial bootstrapping), then to an empty vec.
pub async fn load_config() -> Vec<Profile> {
    if let Ok(json) = std::env::var("UWAIT_CONFIG_JSON") {
        if let Ok(profiles) = serde_json::from_str::<Vec<Profile>>(&json) {
            if !profiles.is_empty() {
                // Env-provided config is ephemeral (bootstrapping only);
                // do NOT persist it over config.toml.
                return profiles;
            }
        }
    }

    let path = config_path();
    match std::fs::read_to_string(&path) {
        Ok(contents) => match toml::from_str::<ConfigFile>(&contents) {
            Ok(cfg) => {
                let mut valid = Vec::with_capacity(cfg.account.len());
                for p in cfg.account {
                    if p.name.trim().is_empty() {
                        eprintln!("CONFIG: skipping account with empty name");
                        continue;
                    }
                    if p.refresh_token.is_none() {
                        eprintln!(
                            "CONFIG: account '{}' has no refreshToken; it will fail auth",
                            p.name
                        );
                    }
                    valid.push(p);
                }
                valid
            }
            Err(err) => {
                eprintln!("CONFIG: failed to parse {}: {err}", path.display());
                Vec::new()
            }
        },
        Err(_) => Vec::new(),
    }
}

/// Persist profiles to config.toml atomically (write temp file, then rename).
pub async fn save_config(profiles: &[Profile]) -> Result<()> {
    let path = config_path();
    if let Some(parent) = path.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent)
                .with_context(|| format!("creating config dir {}", parent.display()))?;
        }
    }

    let cfg = ConfigFile {
        account: profiles.to_vec(),
    };
    let toml_text = toml::to_string_pretty(&cfg).context("serializing config.toml")?;

    let tmp = tmp_path(&path);
    std::fs::write(&tmp, toml_text).with_context(|| format!("writing {}", tmp.display()))?;
    std::fs::rename(&tmp, &path)
        .with_context(|| format!("renaming {} -> {}", tmp.display(), path.display()))?;
    Ok(())
}

fn tmp_path(path: &Path) -> PathBuf {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".tmp");
    path.with_file_name(name)
}

/// Shared in-memory copy of the account list. Token refreshes update the
/// profile at its index and persist the whole list back to config.toml,
/// matching the JS behaviour of loadConfig -> mutate -> saveConfig.
pub struct ConfigStore {
    profiles: Mutex<Vec<Profile>>,
}

impl ConfigStore {
    pub async fn load() -> Self {
        Self {
            profiles: Mutex::new(load_config().await),
        }
    }

    pub async fn all(&self) -> Vec<Profile> {
        self.profiles.lock().await.clone()
    }

    pub async fn get_by_name(&self, name: &str) -> Option<Profile> {
        self.profiles
            .lock()
            .await
            .iter()
            .find(|p| p.name == name)
            .cloned()
    }

    /// Replace the in-memory list (caller is responsible for persisting).
    pub async fn set_all(&self, profiles: Vec<Profile>) {
        *self.profiles.lock().await = profiles;
    }

    /// Replace the profile matching `name` and persist the whole list.
    pub async fn update_by_name(&self, name: &str, profile: Profile) -> Result<()> {
        let mut guard = self.profiles.lock().await;
        if let Some(slot) = guard.iter_mut().find(|p| p.name == name) {
            *slot = profile;
        }
        save_config(&guard).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn save_and_load_roundtrip() {
        let dir = std::env::temp_dir().join(format!("uwait-db-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("config.toml");
        // SAFETY: test-only env mutation before any threads read it.
        unsafe { std::env::set_var("UWAIT_CONFIG_PATH", &path) };

        let profiles = vec![
            Profile {
                name: "acct_a".into(),
                access_token: Some("at".into()),
                refresh_token: Some("rt".into()),
                scale: 2,
                cooldown_ms: None,
                min_visible_ms: None,
            },
            Profile {
                name: "acct_b".into(),
                access_token: None,
                refresh_token: None,
                scale: 3,
                cooldown_ms: None,
                min_visible_ms: None,
            },
        ];

        let rt = tokio::runtime::Runtime::new().unwrap();
        rt.block_on(save_config(&profiles)).unwrap();
        let loaded = rt.block_on(load_config());

        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded[0].name, "acct_a");
        assert_eq!(loaded[0].access_token.as_deref(), Some("at"));
        assert_eq!(loaded[0].refresh_token.as_deref(), Some("rt"));
        assert_eq!(loaded[0].scale, 2);
        assert_eq!(loaded[1].name, "acct_b");
        assert_eq!(loaded[1].scale, 3); // default applied

        // SAFETY: test-only env mutation.
        unsafe { std::env::remove_var("UWAIT_CONFIG_PATH") };
        let _ = std::fs::remove_dir_all(&dir);
    }
}
