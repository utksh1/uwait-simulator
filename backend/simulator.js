const crypto = require('crypto');
const { loadConfig, saveConfig } = require('./db');

const API_BASE = 'https://api.uwait.co';
const EXT_VERSION = '0.1.11';
const UWAIT_ATTEST_KEY = '2ffa7f2c19bc23bd1ac144d3d3ba8bbbede45ade0c8802ea2b14ab81fd9dbe22';

// Exact 16 topics from uwait extension topics.js (AD_TOPICS)
const TOPICS = [
  'productivity', 'development', 'design', 'marketing', 'sales', 'finance',
  'data', 'ai', 'security', 'hr', 'legal', 'education', 'ecommerce',
  'travel', 'hardware', 'media'
];
const SURFACES = ['chatgpt', 'claude', 'perplexity', 'gemini', 'mistral', 'copilot', 'deepseek', 'grok'];

const CFG_TTL_MS = 60 * 60 * 1000; // Refresh /ads/extension-config once per hour
const WALLET_POLL_MS = 5 * 60 * 1000; // Poll /wallet & /ads/limits every 5 mins to save bandwidth
const PING_INTERVAL_MS = 2 * 60 * 1000; // Match extension's 2-min uwait_hb alarm

const sleep = (ms) => new Promise((resolve) => setTimeout(resolve, ms));

function uwaitAttestHeader() {
  const ts = String(Date.now());
  const sig = crypto.createHmac('sha256', UWAIT_ATTEST_KEY).update(ts).digest('hex');
  return `${ts}.${sig}`;
}

class TokenManager {
  constructor(profile, index) {
    this.profile = profile;
    this.index = index;
    this.accessToken = profile.accessToken || null;
    this.refreshInFlight = null;
  }

  async getAccessToken() {
    if (this.accessToken) return this.accessToken;
    return this.refresh();
  }

  async refresh() {
    if (this.refreshInFlight) return this.refreshInFlight;
    this.refreshInFlight = (async () => {
      try {
        console.log(`[Auth:${this.profile.name}] Refreshing access token...`);
        const res = await fetch(`${API_BASE}/auth/refresh`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ refreshToken: this.profile.refreshToken })
        });
        if (!res.ok) {
          console.error(`[Auth:${this.profile.name}] Refresh failed (${res.status})`);
          return null;
        }
        const data = await res.json();
        if (!data.accessToken) return null;

        this.accessToken = data.accessToken;
        this.profile.accessToken = data.accessToken;
        if (data.refreshToken) {
          this.profile.refreshToken = data.refreshToken;
        }
        const cfg = await loadConfig();
        if (cfg[this.index]) {
          cfg[this.index] = this.profile;
          await saveConfig(cfg);
        }
        console.log(`[Auth:${this.profile.name}] Token refreshed & persisted.`);
        return this.accessToken;
      } catch (err) {
        console.error(`[Auth:${this.profile.name}] Refresh error:`, err.message);
        return null;
      } finally {
        this.refreshInFlight = null;
      }
    })();
    return this.refreshInFlight;
  }

  async apiFetch(endpoint, options = {}) {
    let token = await this.getAccessToken();
    if (!token) return null;

    const headers = {
      'Content-Type': 'application/json',
      'Authorization': `Bearer ${token}`,
      'x-uwait-attest': uwaitAttestHeader(),
      ...(options.headers || {})
    };

    let res = await fetch(`${API_BASE}${endpoint}`, { ...options, headers });
    if (res.status === 401) {
      this.accessToken = null;
      token = await this.refresh();
      if (!token) return res;
      headers['Authorization'] = `Bearer ${token}`;
      headers['x-uwait-attest'] = uwaitAttestHeader();
      res = await fetch(`${API_BASE}${endpoint}`, { ...options, headers });
    }
    return res;
  }
}

async function fetchRuntimeConfig(authManager) {
  const defaults = { cooldownMs: 25000, minVisibleMs: 2200 };
  try {
    const res = await authManager.apiFetch('/ads/extension-config', { method: 'GET' });
    if (res && res.ok) {
      const data = await res.json();
      return {
        cooldownMs: Number(data.cooldownMs) || defaults.cooldownMs,
        minVisibleMs: Number(data.minVisibleMs) || defaults.minVisibleMs
      };
    }
  } catch (_) {}
  return defaults;
}

async function runCooldownScheduler(name, authManager, onSuccess) {
  console.log(`[${name}] Starting cooldown-aligned scheduler...`);
  let ticks = 0;
  let billingCount = 0;
  let revenueMicros = 0;
  let surfaceCursor = 0;

  let runtimeCfg = await fetchRuntimeConfig(authManager);
  let lastCfgSync = Date.now();
  let lastImpressionAt = 0;

  console.log(`[${name}] Synced config: cooldownMs=${runtimeCfg.cooldownMs}ms, minVisibleMs=${runtimeCfg.minVisibleMs}ms`);

  while (true) {
    try {
      // Refresh runtime config once per hour
      if (Date.now() - lastCfgSync >= CFG_TTL_MS) {
        runtimeCfg = await fetchRuntimeConfig(authManager);
        lastCfgSync = Date.now();
      }

      // Enforce exact server cooldown + 2s safety buffer before calling /ads/serve
      const targetCycleMs = runtimeCfg.cooldownMs + 2000 + Math.floor(Math.random() * 800);
      const elapsedSinceImpression = Date.now() - lastImpressionAt;
      if (lastImpressionAt > 0 && elapsedSinceImpression < targetCycleMs) {
        await sleep(targetCycleMs - elapsedSinceImpression);
      }

      const surface = SURFACES[surfaceCursor % SURFACES.length];
      const topic = TOPICS[Math.floor(Math.random() * TOPICS.length)];

      const serveRes = await authManager.apiFetch('/ads/serve', {
        method: 'POST',
        body: JSON.stringify({ surface, extVersion: EXT_VERSION, topic })
      });

      if (!serveRes) {
        await sleep(runtimeCfg.cooldownMs);
        continue;
      }

      if (serveRes.status === 204 || serveRes.status === 429) {
        surfaceCursor += 1;
        if (process.send) {
          process.send({
            type: 'client_update',
            name,
            adTitle: serveRes.status === 204 ? 'No Fill (204)' : 'Rate Limit (429)',
            ticks,
            billing_count: billingCount,
            revenue_usd: (revenueMicros / 100000).toFixed(6),
            lastStatus: 'Cooldown / No Fill'
          });
        }
        await sleep(runtimeCfg.cooldownMs + 2000);
        continue;
      }

      if (!serveRes.ok) {
        console.warn(`[${name}] /ads/serve [${surface}/${topic}] HTTP ${serveRes.status}`);
        surfaceCursor += 1;
        await sleep(runtimeCfg.cooldownMs);
        continue;
      }

      const ad = await serveRes.json();
      const advertiser = ad.creative?.advertiserName || ad.opportunityId;
      const headline = ad.creative?.headline ? ` — ${ad.creative.headline}` : '';
      const adTitle = `${advertiser}${headline}`;
      const rewardMicros = Number(ad.rewardMicros || 0);

      // Wait just above minVisibleMs (2.2s -> ~2.7s) to minimize dwell waste while ensuring validity
      const visibleMs = runtimeCfg.minVisibleMs + 500 + Math.floor(Math.random() * 400);
      await sleep(visibleMs);

      const evRes = await authManager.apiFetch('/ads/event', {
        method: 'POST',
        body: JSON.stringify({
          opportunityId: ad.opportunityId,
          eventToken: ad.eventToken,
          type: 'impression',
          visibleMs
        })
      });

      lastImpressionAt = Date.now();
      ticks += 1;

      let statusLabel = 'Sent';
      if (evRes && evRes.ok) {
        const evData = await evRes.json().catch(() => ({}));
        if (evData.status === 'valid') {
          billingCount += 1;
          revenueMicros += rewardMicros;
          statusLabel = 'Valid';
          console.log(`[${name}] Valid impression [${surface}/${topic}]: ${advertiser} (+${rewardMicros}µ)`);
          if (onSuccess) onSuccess(rewardMicros);
        } else {
          statusLabel = evData.reason || evData.status || 'Suspect';
          console.warn(`[${name}] Impression flagged (${statusLabel}). Backing off extra 5s.`);
          lastImpressionAt = Date.now() + 5000;
        }
      }

      if (process.send) {
        process.send({
          type: 'client_update',
          name,
          adTitle,
          ticks,
          billing_count: billingCount,
          revenue_usd: (revenueMicros / 100000).toFixed(6),
          lastStatus: statusLabel
        });
      }

      surfaceCursor += 1;
    } catch (err) {
      console.error(`[${name}] Error:`, err.message);
      await sleep(runtimeCfg.cooldownMs);
    }
  }
}

async function start() {
  const config = await loadConfig();
  if (!Array.isArray(config) || config.length === 0) {
    console.error('No accounts configured. Run "node mint.js" or set UWAIT_CONFIG_JSON.');
    process.exit(1);
  }

  console.log(`Starting uwait simulator with ${config.length} account(s)...`);

  config.forEach(async (profile, idx) => {
    const authManager = new TokenManager(profile, idx);

    // Heartbeat every 2 minutes
    const sendPing = async () => {
      try {
        const res = await authManager.apiFetch('/auth/extension/ping', {
          method: 'POST',
          body: JSON.stringify({ version: EXT_VERSION })
        });
        if (res && res.ok) {
          console.log(`[Fleet:${profile.name}] Heartbeat active (v${EXT_VERSION})`);
        }
      } catch (_) {}
    };
    sendPing();
    setInterval(sendPing, PING_INTERVAL_MS);

    // Poll wallet & limits every 5 minutes (low bandwidth)
    const pollWallet = async () => {
      try {
        const [walletRes, limitsRes] = await Promise.all([
          authManager.apiFetch('/wallet', { method: 'GET' }),
          authManager.apiFetch('/ads/limits', { method: 'GET' })
        ]);
        let pendingCents = 0;
        let clearedCents = 0;
        let earnedDayMicros = 0;
        if (walletRes && walletRes.ok) {
          const w = await walletRes.json();
          pendingCents = Number(w.pendingCents || 0);
          clearedCents = Number(w.clearedCents || 0);
        }
        if (limitsRes && limitsRes.ok) {
          const l = await limitsRes.json();
          earnedDayMicros = Number(l.earnedDayMicros || 0);
        }
        const totalUsd = (pendingCents + clearedCents) / 100;
        const todayUsd = earnedDayMicros / 100000;
        console.log(`[Profile:${profile.name}] Wallet: pending=${pendingCents}¢ · cleared=${clearedCents}¢ · dayMicros=${earnedDayMicros}`);
        if (process.send) {
          process.send({
            type: 'earnings',
            profileName: profile.name,
            todayUsd,
            lifetimeUsd: totalUsd,
            pendingCents,
            clearedCents,
            earnedDayMicros
          });
        }
      } catch (_) {}
    };
    pollWallet();
    setInterval(pollWallet, WALLET_POLL_MS);

    // Run 1 cooldown-aligned worker per account (since cooldown is account-wide)
    runCooldownScheduler(`${profile.name}_v1`, authManager);
  });
}

start();
