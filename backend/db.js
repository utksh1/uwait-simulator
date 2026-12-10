const fs = require('fs');
const path = require('path');
const { Pool } = require('pg');

const CONFIG_PATH = path.join(__dirname, 'config.json');

let pool = null;
if (process.env.DATABASE_URL) {
  pool = new Pool({
    connectionString: process.env.DATABASE_URL,
    ssl: { rejectUnauthorized: false },
    max: 5,
    idleTimeoutMillis: 30000,
    connectionTimeoutMillis: 5000
  });
  pool.on('error', (err) => {
    console.error('DATABASE: Idle client error:', err.message);
  });
}

let tableReady = false;
async function ensureTable() {
  if (!pool || tableReady) return;
  await pool.query(`
    CREATE TABLE IF NOT EXISTS uwait_config (
      id TEXT PRIMARY KEY,
      data JSONB NOT NULL,
      updated_at TIMESTAMPTZ DEFAULT NOW()
    );
  `);
  tableReady = true;
}

async function loadConfig() {
  if (pool) {
    try {
      await ensureTable();
      const res = await pool.query(`SELECT data FROM uwait_config WHERE id = 'default';`);
      if (res.rows.length > 0 && Array.isArray(res.rows[0].data) && res.rows[0].data.length > 0) {
        return res.rows[0].data;
      }
    } catch (err) {
      console.error('DATABASE: loadConfig failed:', err.message);
    }
  }

  // Fallback 1: UWAIT_CONFIG_JSON env var (for initial Render boot)
  if (process.env.UWAIT_CONFIG_JSON) {
    try {
      const parsed = JSON.parse(process.env.UWAIT_CONFIG_JSON);
      if (Array.isArray(parsed) && parsed.length > 0) {
        if (pool) {
          await saveConfig(parsed).catch(() => {});
        }
        return parsed;
      }
    } catch {}
  }

  // Fallback 2: local config.json
  try {
    return JSON.parse(fs.readFileSync(CONFIG_PATH, 'utf8'));
  } catch {
    return [];
  }
}

async function saveConfig(cfg) {
  if (pool) {
    try {
      await ensureTable();
      await pool.query(
        `INSERT INTO uwait_config (id, data, updated_at)
         VALUES ('default', $1::jsonb, NOW())
         ON CONFLICT (id) DO UPDATE SET data = EXCLUDED.data, updated_at = NOW();`,
        [JSON.stringify(cfg)]
      );
    } catch (err) {
      console.error('DATABASE: saveConfig failed:', err.message);
    }
  }

  try {
    fs.writeFileSync(CONFIG_PATH, JSON.stringify(cfg, null, 2));
  } catch {}
}

module.exports = { loadConfig, saveConfig };
