const fs = require('fs');
const path = require('path');
const readline = require('readline');

const API_BASE = 'https://api.uwait.co';
const WEB_BASE = 'https://www.uwait.co';
const CONFIG_PATH = path.join(__dirname, 'config.json');

const rl = readline.createInterface({ input: process.stdin, output: process.stdout });
const ask = (q) => new Promise((resolve) => rl.question(q, resolve));

async function saveAccount(accessToken, refreshToken) {
  const account = {
    name: `uwait_account_${Date.now().toString().slice(-4)}`,
    accessToken,
    refreshToken,
    scale: 3
  };
  fs.writeFileSync(CONFIG_PATH, JSON.stringify([account], null, 2));
  console.log('\n✅ Account saved to backend/config.json!');
  console.log('Restarting or ready for ./start.sh.');
}

async function mint() {
  console.log('\n=================================================');
  console.log('🔐 uwait Account Pairing');
  console.log('=================================================');
  console.log('Choose a method:');
  console.log('  1) Email & Password (uwait.co account)');
  console.log('  2) Paste Refresh Token or Web Bearer Token');
  console.log('  3) Paste one-time Extension Claim Code');

  const choice = (await ask('\nSelect [1/2/3]: ')).trim();

  try {
    if (choice === '1') {
      const email = (await ask('Email: ')).trim();
      const password = (await ask('Password: ')).trim();
      const loginRes = await fetch(`${API_BASE}/auth/login`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ email, password })
      });
      if (!loginRes.ok) {
        console.error(`❌ Login failed (${loginRes.status}):`, await loginRes.text());
        process.exit(1);
      }
      const loginData = await loginRes.json();
      const webToken = loginData.accessToken || loginData.token;
      if (!webToken) {
        console.error('❌ Login response missing accessToken.');
        process.exit(1);
      }
      // Call /auth/extension/connect -> /auth/extension/claim
      const connRes = await fetch(`${API_BASE}/auth/extension/connect`, {
        method: 'POST',
        headers: {
          'Content-Type': 'application/json',
          'Authorization': `Bearer ${webToken}`
        }
      });
      if (!connRes.ok) {
        console.error(`❌ /auth/extension/connect failed (${connRes.status}):`, await connRes.text());
        process.exit(1);
      }
      const { code } = await connRes.json();
      const claimRes = await fetch(`${API_BASE}/auth/extension/claim`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ code })
      });
      if (!claimRes.ok) {
        console.error(`❌ /auth/extension/claim failed (${claimRes.status}):`, await claimRes.text());
        process.exit(1);
      }
      const claimData = await claimRes.json();
      await saveAccount(claimData.accessToken, claimData.refreshToken);
    } else if (choice === '2') {
      const tok = (await ask('Paste Refresh Token or Web Bearer Token: ')).trim().replace(/^Bearer\s+/i, '');
      // Try refresh first
      const refRes = await fetch(`${API_BASE}/auth/refresh`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ refreshToken: tok })
      });
      if (refRes.ok) {
        const d = await refRes.json();
        await saveAccount(d.accessToken, d.refreshToken || tok);
      } else {
        // Try as web Bearer token -> /auth/extension/connect -> /auth/extension/claim
        const connRes = await fetch(`${API_BASE}/auth/extension/connect`, {
          method: 'POST',
          headers: {
            'Content-Type': 'application/json',
            'Authorization': `Bearer ${tok}`
          }
        });
        if (!connRes.ok) {
          console.error(`❌ Token rejected by both /auth/refresh (${refRes.status}) and /auth/extension/connect (${connRes.status}).`);
          process.exit(1);
        }
        const { code } = await connRes.json();
        const claimRes = await fetch(`${API_BASE}/auth/extension/claim`, {
          method: 'POST',
          headers: { 'Content-Type': 'application/json' },
          body: JSON.stringify({ code })
        });
        const claimData = await claimRes.json();
        await saveAccount(claimData.accessToken, claimData.refreshToken);
      }
    } else if (choice === '3') {
      const code = (await ask('Paste Claim Code: ')).trim();
      const claimRes = await fetch(`${API_BASE}/auth/extension/claim`, {
        method: 'POST',
        headers: { 'Content-Type': 'application/json' },
        body: JSON.stringify({ code })
      });
      if (!claimRes.ok) {
        console.error(`❌ /auth/extension/claim failed (${claimRes.status}):`, await claimRes.text());
        process.exit(1);
      }
      const claimData = await claimRes.json();
      await saveAccount(claimData.accessToken, claimData.refreshToken);
    } else {
      console.error('❌ Invalid option.');
      process.exit(1);
    }
  } catch (err) {
    console.error('❌ Error:', err.message);
    process.exit(1);
  } finally {
    rl.close();
  }
}

mint();
