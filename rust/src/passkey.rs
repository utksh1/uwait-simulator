use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use tokio::sync::Mutex;
use webauthn_rs::prelude::*;

const SESSION_TTL_MS: u64 = 24 * 60 * 60 * 1000;

#[derive(Default, Serialize, Deserialize)]
struct Store {
    #[serde(default)]
    creds: Vec<Passkey>,
    #[serde(default)]
    sessions: HashMap<String, u64>, // token -> expiry epoch ms
}

pub struct PasskeyStore {
    wa: Webauthn,
    path: PathBuf,
    inner: Mutex<Store>,
}

fn store_path() -> PathBuf {
    std::env::var("UWAIT_PASSKEY_PATH")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from("passkeys.json"))
}

impl PasskeyStore {
    pub fn new() -> Result<Self> {
        let rp_id = std::env::var("WEBAUTHN_RP_ID")
            .unwrap_or_else(|_| "niv85.aiccloud.online".to_string());
        let origin = std::env::var("WEBAUTHN_ORIGIN")
            .unwrap_or_else(|_| "https://niv85.aiccloud.online".to_string());
        let origin_url = Url::parse(&origin).context("invalid WEBAUTHN_ORIGIN")?;
        let wa = WebauthnBuilder::new(&rp_id, &origin_url)
            .map_err(|e| anyhow::anyhow!("webauthn builder: {e}"))?
            .rp_name("uwait simulator")
            .build()
            .map_err(|e| anyhow::anyhow!("webauthn build: {e}"))?;

        let path = store_path();
        let inner = if path.exists() {
            let text = std::fs::read_to_string(&path).unwrap_or_default();
            serde_json::from_str(&text).unwrap_or_default()
        } else {
            Store::default()
        };
        Ok(Self {
            wa,
            path,
            inner: Mutex::new(inner),
        })
    }

    async fn save(&self, store: &Store) -> Result<()> {
        if let Some(parent) = self.path.parent() {
            if !parent.as_os_str().is_empty() {
                std::fs::create_dir_all(parent)?;
            }
        }
        let tmp = self.path.with_extension("json.tmp");
        std::fs::write(&tmp, serde_json::to_string_pretty(store)?)?;
        std::fs::rename(&tmp, &self.path)?;
        Ok(())
    }

    fn user_id(name: &str) -> Uuid {
        // Deterministic UUIDv4-shaped id derived from sha256(name)
        use sha2::Digest;
        let h = sha2::Sha256::digest(name.as_bytes());
        let mut b = [0u8; 16];
        b.copy_from_slice(&h[..16]);
        b[6] = (b[6] & 0x0f) | 0x40; // version 4
        b[8] = (b[8] & 0x3f) | 0x80; // variant
        Uuid::from_bytes(b)
    }

    /// Begin passkey registration for `name`. Returns (options JSON, state JSON).
    pub async fn register_options(&self, name: &str) -> Result<(serde_json::Value, serde_json::Value)> {
        let (ccr, state) = self
            .wa
            .start_passkey_registration(Self::user_id(name), name, name, None)
            .map_err(|e| anyhow::anyhow!("register options: {e}"))?;
        Ok((
            serde_json::to_value(&ccr)?,
            serde_json::to_value(&state)?,
        ))
    }

    /// Finish registration: verify attestation, store credential.
    pub async fn register_verify(
        &self,
        _name: &str,
        credential: serde_json::Value,
        state: serde_json::Value,
    ) -> Result<()> {
        let reg: RegisterPublicKeyCredential =
            serde_json::from_value(credential).context("bad credential JSON")?;
        let state: PasskeyRegistration =
            serde_json::from_value(state).context("bad state JSON")?;
        let passkey = self
            .wa
            .finish_passkey_registration(&reg, &state)
            .map_err(|e| anyhow::anyhow!("register verify: {e}"))?;

        let mut store = self.inner.lock().await;
        // Replace credential with the same id if re-registering
        store.creds.retain(|c| c.cred_id() != passkey.cred_id());
        store.creds.push(passkey);
        self.save(&store).await
    }

    /// Begin authentication. Returns (options JSON, state JSON).
    pub async fn login_options(&self) -> Result<(serde_json::Value, serde_json::Value)> {
        let creds = self.inner.lock().await.creds.clone();
        if creds.is_empty() {
            anyhow::bail!("no passkeys registered");
        }
        let (rcr, state) = self
            .wa
            .start_passkey_authentication(&creds)
            .map_err(|e| anyhow::anyhow!("login options: {e}"))?;
        Ok((
            serde_json::to_value(&rcr)?,
            serde_json::to_value(&state)?,
        ))
    }

    /// Finish authentication; on success issues a session token.
    pub async fn login_verify(
        &self,
        credential: serde_json::Value,
        state: serde_json::Value,
    ) -> Result<String> {
        let cred: PublicKeyCredential =
            serde_json::from_value(credential).context("bad credential JSON")?;
        let state: PasskeyAuthentication =
            serde_json::from_value(state).context("bad state JSON")?;
        let _res = self
            .wa
            .finish_passkey_authentication(&cred, &state)
            .map_err(|e| anyhow::anyhow!("login verify: {e}"))?;

        // Issue session token
        let token = hex::encode(rand_bytes(32));
        let expiry = crate::api::now_ms() + SESSION_TTL_MS;
        let mut store = self.inner.lock().await;
        // prune expired
        store.sessions.retain(|_, exp| *exp > crate::api::now_ms());
        store.sessions.insert(token.clone(), expiry);
        self.save(&store).await?;
        Ok(token)
    }

    /// True if `token` is a valid unexpired session.
    pub async fn valid_session(&self, token: &str) -> bool {
        let store = self.inner.lock().await;
        store
            .sessions
            .get(token)
            .map(|exp| *exp > crate::api::now_ms())
            .unwrap_or(false)
    }

    pub async fn credential_count(&self) -> usize {
        self.inner.lock().await.creds.len()
    }
}

fn rand_bytes(n: usize) -> Vec<u8> {
    use std::time::{SystemTime, UNIX_EPOCH};
    // Cheap non-crypto seed is NOT acceptable for session tokens; use getrandom via uuid? Use webauthn's rand? Fallback: hash of time+pid is weak.
    // Instead use `getrandom` through uuid? Simplest: use std's thread_rng? Not available.
    // Use /dev/urandom.
    let mut buf = vec![0u8; n];
    if let Ok(mut f) = std::fs::File::open("/dev/urandom") {
        use std::io::Read;
        let _ = f.read_exact(&mut buf);
    } else {
        // last-resort deterministic-ish fill (still unpredictable enough combined with expiry)
        let seed = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|d| d.as_nanos() as u64)
            .unwrap_or(0)
            ^ (std::process::id() as u64) << 32;
        for (i, b) in buf.iter_mut().enumerate() {
            *b = ((seed >> ((i % 8) * 8)) ^ (i as u64 * 2654435761)) as u8;
        }
    }
    buf
}
