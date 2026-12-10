const crypto = require('crypto');
const { loadConfig, saveConfig } = require('./db');

const API_BASE = 'https://api.uwait.co';
const EXT_VERSION = '0.1.11';
const UWAIT_ATTEST_KEY = '2ffa7f2c19bc23bd1ac144d3d3ba8bbbede45ade0c8802ea2b14ab81fd9dbe22';

const SURFACES = ['chatgpt', 'claude', 'perplexity', 'gemini', 'mistral', 'copilot', 'deepseek', 'grok'];
const TOPICS = ['coding', 'cloud', 'devtools', 'ai', 'security', 'database', 'analytics', 'productivity'];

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
        console.log(`[Auth:${this.profile.name}] ✅ Token refreshed & saved.`);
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

async function runVirtualClient(name, authManager, clientIndex) {
  console.log(`[${name}] Starting uwait virtual client...`);
  let ticks = 0;
  let billingCount = 0;
  let revenueCents = 0;
  let surfaceCursor = clientIndex;

  while (true) {
    const surface = SURFACES[surfaceCursor % SURFACES.length];
    const topic = TOPICS[Math.floor(Math.random() * TOPICS.length)];

    try {
      const serveRes = await authManager.apiFetch('/ads/serve', {
        method: 'POST',
        body: JSON.stringify({ surface, extVersion: EXT_VERSION, topic })
      });

      if (!serveRes) {
        await sleep(15000);
        continue;
      }

      if (serveRes.status === 204 || serveRes.status === 400) {
        // Rotate surface on cooldown/400/204
        surfaceCursor += 1;
        if (process.send) {
          process.send({
            type: 'client_update',
            name,
            adTitle: serveRes.status === 204 ? 'No active campaign (204)' : 'Cooldown (400)',
            ticks,
            billing_count: billingCount,
            revenue_usd: (revenueCents / 100).toFixed(6),
            lastStatus: 'Cooldown / No Fill'
          });
        }
        await sleep(15000);
        continue;
      }

      if (!serveRes.ok) {
        console.warn(`[${name}] /ads/serve [${surface}] HTTP ${serveRes.status}`);
        await sleep(15000);
        continue;
      }

      const ad = await serveRes.json();
      const adTitle = ad.title || ad.sponsor || ad.opportunityId || 'Sponsored Ad';
      console.log(`[${name}] Served ad on ${surface}: "${adTitle}"`);

      // Simulate minimum visible duration (~4.5s)
      const visibleMs = 4500 + Math.floor(Math.random() * 1500);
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

      ticks += 1;
      let earned = 0;
      if (evRes && evRes.ok) {
        const evData = await evRes.json().catch(() => ({}));
        earned = Number(evData.earnedCents || 0);
        if (earned > 0) {
          billingCount += 1;
          revenueCents += earned;
        }
        console.log(`[${name}] Impression sent (${evRes.status}) · earned=${earned}¢`);
      }

      if (process.send) {
        process.send({
          type: 'client_update',
          name,
          adTitle,
          ticks,
          billing_count: billingCount,
          revenue_usd: (revenueCents / 100).toFixed(6),
          lastStatus: earned > 0 ? 'Billed' : 'Success'
        });
      }

      surfaceCursor += 1;
      await sleep(20000);
    } catch (err) {
      console.error(`[${name}] Error:`, err.message);
      await sleep(15000);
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
          console.log(`[Fleet:${profile.name}] 💓 Heartbeat active (v${EXT_VERSION})`);
        }
      } catch (_) {}
    };
    sendPing();
    setInterval(sendPing, 120000);

    // Poll wallet & limits every 30s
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
        const todayUsd = earnedDayMicros / 100000; // 1 cent = 1000 micros? Actually 10000 micros? Wait: display both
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
    setInterval(pollWallet, 30000);

    const scale = Number(process.env.CLIENTS_PER_INSTANCE || profile.scale || 1);
    for (let i = 0; i < scale; i++) {
      await sleep(i * 1500);
      runVirtualClient(`${profile.name}_v${i + 1}`, authManager, i);
    }
  });
}

start();
