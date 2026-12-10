require('dotenv').config();
const express = require('express');
const { fork } = require('child_process');
const path = require('path');
const { loadConfig, saveConfig } = require('./db');

const app = express();
const PORT = process.env.PORT || 3002;
const DASHBOARD_PASSWORD = process.env.DASHBOARD_PASSWORD || 'Ankitsin';
const STARTED_AT = Date.now();

app.use(express.json());
app.use((req, res, next) => {
  res.header('Access-Control-Allow-Origin', '*');
  res.header('Access-Control-Allow-Headers', 'Authorization, Content-Type');
  res.header('Access-Control-Allow-Methods', 'GET, POST, OPTIONS');
  if (req.method === 'OPTIONS') return res.sendStatus(200);
  next();
});

function checkAuth(req, res, next) {
  if (!DASHBOARD_PASSWORD) return next();
  const authHeader = req.headers.authorization;
  if (!authHeader || !authHeader.startsWith('Bearer ')) {
    return res.status(401).json({ error: 'Unauthorized' });
  }
  if (authHeader.substring(7) !== DASHBOARD_PASSWORD) {
    return res.status(401).json({ error: 'Unauthorized' });
  }
  next();
}

let simulatorProcess = null;
const logs = [];
const clients = {};
const profiles = {};

function appendLog(msg) {
  const lines = String(msg).split('\n').filter(Boolean);
  for (const line of lines) {
    logs.push({ time: new Date().toLocaleTimeString(), message: line });
    if (logs.length > 200) logs.shift();
  }
}

function startSimulator() {
  if (simulatorProcess) return false;
  appendLog('SYSTEM: Starting uwait simulator process...');
  const proc = fork(path.join(__dirname, 'simulator.js'), [], { silent: true });
  simulatorProcess = proc;

  proc.stdout.on('data', (d) => appendLog(d.toString()));
  proc.stderr.on('data', (d) => appendLog(`ERROR: ${d.toString()}`));
  proc.on('message', (msg) => {
    if (!msg || typeof msg !== 'object') return;
    if (msg.type === 'client_update') {
      clients[msg.name] = {
        ...msg,
        lastTickTime: new Date().toLocaleTimeString(),
        updatedAt: new Date().toISOString()
      };
    } else if (msg.type === 'earnings') {
      profiles[msg.profileName] = {
        name: msg.profileName,
        currentTodayUsd: msg.todayUsd,
        currentLifetimeUsd: msg.lifetimeUsd,
        pendingCents: msg.pendingCents,
        clearedCents: msg.clearedCents,
        earnedDayMicros: msg.earnedDayMicros
      };
    }
  });
  proc.on('exit', (code) => {
    appendLog(`SYSTEM: Simulator exited with code ${code}`);
    if (simulatorProcess === proc) {
      simulatorProcess = null;
    }
  });
  return true;
}

function stopSimulator() {
  if (!simulatorProcess) return false;
  simulatorProcess.kill('SIGTERM');
  simulatorProcess = null;
  appendLog('SYSTEM: Simulator stopped.');
  return true;
}

app.get('/', (_req, res) => {
  const profileList = Object.values(profiles);
  const clientList = Object.values(clients);
  const totalTicks = clientList.reduce((sum, c) => sum + Number(c.ticks || 0), 0);
  const validImpressions = clientList.reduce((sum, c) => sum + Number(c.billing_count || 0), 0);
  const sessionRevenueUsd = clientList.reduce((sum, c) => sum + Number(c.revenue_usd || 0), 0);
  const primary = profileList[0] || {};

  res.json({
    status: 'ok',
    service: 'uwait-simulator',
    instanceName: process.env.INSTANCE_NAME || 'uwait_render',
    running: Boolean(simulatorProcess),
    uptimeSeconds: Math.floor((Date.now() - STARTED_AT) / 1000),
    storage: process.env.DATABASE_URL ? 'postgres' : 'local',
    earnings: {
      pendingCents: primary.pendingCents ?? 0,
      clearedCents: primary.clearedCents ?? 0,
      lifetimeUsd: Number((primary.currentLifetimeUsd ?? 0).toFixed(4)),
      earnedDayMicros: primary.earnedDayMicros ?? 0,
      todayUsd: Number((primary.currentTodayUsd ?? 0).toFixed(6)),
      sessionRevenueUsd: Number(sessionRevenueUsd.toFixed(6))
    },
    stats: {
      activeWorkers: clientList.length,
      totalTicks,
      validImpressions
    },
    workers: clientList.map((c) => ({
      name: c.name,
      adTitle: c.adTitle,
      ticks: c.ticks,
      validImpressions: c.billing_count,
      revenueUsd: c.revenue_usd,
      lastStatus: c.lastStatus,
      lastTickTime: c.lastTickTime
    })),
    recentLogs: logs.slice(-10)
  });
});

app.get('/health', (_req, res) => res.status(200).send('ok'));

app.post('/api/login', (req, res) => {
  if (req.body?.password === DASHBOARD_PASSWORD) return res.json({ success: true });
  return res.status(401).json({ error: 'Invalid password' });
});

app.get('/api/status', checkAuth, async (_req, res) => {
  const configProfiles = await loadConfig();
  res.json({
    running: Boolean(simulatorProcess),
    instanceName: process.env.INSTANCE_NAME || 'uwait_render',
    configProfiles,
    profiles: Object.values(profiles),
    clients: Object.values(clients),
    logs
  });
});

app.post('/api/start', checkAuth, (_req, res) => {
  startSimulator();
  res.json({ success: true });
});

app.post('/api/stop', checkAuth, (_req, res) => {
  stopSimulator();
  res.json({ success: true });
});

app.post('/api/clear-logs', checkAuth, (_req, res) => {
  logs.length = 0;
  res.json({ success: true });
});

app.post('/api/config', checkAuth, async (req, res) => {
  await saveConfig(req.body);
  stopSimulator();
  startSimulator();
  res.json({ success: true });
});

app.listen(PORT, async () => {
  console.log(`\n🚀 uwait Simulator Backend live at http://localhost:${PORT}\n`);
  try {
    const cfg = await loadConfig();
    if (Array.isArray(cfg) && cfg.length > 0) {
      startSimulator();
    } else {
      console.log('SYSTEM: No accounts in config. Set UWAIT_CONFIG_JSON or run mint.js.');
    }
  } catch (err) {
    console.error('SYSTEM: Boot failed:', err.message);
  }

  // Keep-alive self-ping on Render if RENDER_EXTERNAL_URL is set
  if (process.env.RENDER_EXTERNAL_URL) {
    setInterval(() => {
      fetch(`${process.env.RENDER_EXTERNAL_URL}/health`).catch(() => {});
    }, 10 * 60 * 1000);
  }
});
