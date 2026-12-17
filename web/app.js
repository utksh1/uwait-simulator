/* uwait dashboard — live app */
const TOKEN = localStorage.getItem('uwait_token') || '';
const PAGE = location.pathname.split('/').pop() || 'index.html';
let STATUS = null;

const $ = (id) => document.getElementById(id);
const esc = (s) => String(s ?? '').replace(/[&<>"']/g, c => ({'&':'&amp;','<':'&lt;','>':'&gt;','"':'&quot;',"'":'&#39;'}[c]));
const money = (v) => '$' + (Number(v) || 0).toFixed(4);
const cents = (c) => ((Number(c) || 0) / 100).toFixed(2) + '¢';

async function api(path, opts = {}) {
  const res = await fetch(path, {
    ...opts,
    headers: { 'Content-Type': 'application/json', 'Authorization': 'Bearer ' + TOKEN, ...(opts.headers || {}) },
  });
  if (res.status === 401) { localStorage.removeItem('uwait_token'); location.href = 'login.html'; throw new Error('unauthorized'); }
  return res.json();
}

function shell(active) {
  const nav = (href, icon, label, cls) =>
    `<a href="${href}"${cls ? ` class="${cls}"` : ''}><span class="nav-icon" aria-hidden="true">${icon}</span>${label}</a>`;
  return `<div class="shell">
<aside class="sidebar">
<a class="brand" href="index.html"><span class="brand-mark">≋</span>uwait</a>
<nav class="nav" aria-label="Main navigation">${nav('index.html','⌂','Overview',active==='index.html'?'active':'')}${nav('accounts.html','♙','Accounts',active==='accounts.html'?'active':'')}${nav('earnings.html','▥','Earnings',active==='earnings.html'?'active':'')}${nav('clients.html','▣','Live clients',active==='clients.html'?'active':'')}${nav('logs.html','▤','Activity logs',active==='logs.html'?'active':'')}</nav>
<div class="side-bottom"><nav class="nav" aria-label="Settings navigation">${nav('settings.html','⚙','Settings',active==='settings.html'?'active':'')}${nav('security.html','◇','Security',active==='security.html'?'active':'')}<a href="#" id="navLogout"><span class="nav-icon" aria-hidden="true">↪</span>Logout</a></nav></div>
</aside>
<main class="main" id="main"></main>
</div>`;
}

function topbar(title, subtitle, actions = '') {
  return `<header class="topbar"><div><div class="title-line"><h1>${title}</h1><span class="status" id="runStatus">…</span></div>${subtitle ? `<p class="subtitle">${subtitle}</p>` : ''}</div><div class="actions">${actions}</div></header>`;
}

function nextAdLabel(u) {
  if (!u || u.status !== 'running' || !u.nextAdAt) return '—';
  const ms = u.nextAdAt - Date.now();
  if (ms <= 0) return 'soon…';
  const s = Math.ceil(ms / 1000);
  if (s < 60) return s + 's';
  const m = Math.floor(s / 60);
  return m + 'm ' + (s % 60) + 's';
}

function statusPill(s) {
  const cls = s === 'running' ? 'running' : (s === 'stopped' ? 'stopped' : 'degraded');
  return `<span class="pill ${cls}">${esc(s || 'unknown')}</span>`;
}

function metric(icon, cls, label, value) {
  return `<article class="metric"><span class="symbol ${cls}" aria-hidden="true">${icon}</span><div><div class="metric-label">${label}</div><div class="metric-value ${cls === 'teal' ? 'teal' : ''}">${value}</div></div></article>`;
}

function emptyState(icon, cls, title, sub = '') {
  return `<div class="empty"><span class="symbol ${cls}" aria-hidden="true">${icon}</span><h3>${title}</h3>${sub ? `<p>${sub}</p>` : ''}</div>`;
}

/* ---------- data helpers ---------- */
function userMap() { const m = {}; (STATUS?.users || []).forEach(u => m[u.name] = u); return m; }
function profileMap() { const m = {}; (STATUS?.profiles || []).forEach(p => m[p.name] = p); return m; }
function clientMap() { const m = {}; (STATUS?.clients || []).forEach(c => m[c.name] = c); return m; }
function configNames() { return (STATUS?.configProfiles || []).map(p => p.name); }

function totals() {
  const profs = STATUS?.profiles || [];
  const clients = STATUS?.clients || [];
  return {
    accounts: configNames().length,
    running: (STATUS?.users || []).filter(u => u.status === 'running').length,
    ticks: clients.reduce((a, c) => a + (c.ticks || 0), 0),
    impressions: clients.reduce((a, c) => a + (c.billing_count || 0), 0),
    today: profs.reduce((a, p) => a + (Number(p.currentTodayUsd) || 0), 0),
    lifetime: profs.reduce((a, p) => a + (Number(p.currentLifetimeUsd) || 0), 0),
  };
}

/* ---------- page renderers ---------- */
function renderOverview() {
  const t = totals();
  const um = userMap(), pm = profileMap(), cm = clientMap();
  const names = configNames();
  const actions = `<button class="button" id="btnRefresh">↻ Refresh</button><button class="button primary" id="btnStartAll">▷ Start all</button><button class="button" id="btnStopAll">■ Stop all</button><a class="button" href="accounts.html">Manage accounts</a>`;
  let html = topbar('Overview', 'Live status of your uwait accounts.', actions);
  html += `<div class="metrics">${metric('♙','purple','Accounts',t.accounts)}${metric('▷','amber','Running',t.running)}${metric('≋','blue','Scheduler ticks',t.ticks)}${metric('◉','purple','Valid impressions',t.impressions)}${metric('▥','teal','Earned today',money(t.today))}${metric('↗','gray','Lifetime',money(t.lifetime))}</div>`;
  html += `<div class="dashboard-grid">
<section class="panel"><header class="panel-heading"><h2><span class="symbol teal" aria-hidden="true">▥</span>Earnings</h2><span class="amount">${money(t.today)}</span></header><p class="subtitle" style="margin:0">Lifetime ${money(t.lifetime)} across ${profsCount()} account(s)</p></section>
<section class="panel"><header class="panel-heading"><h2><span class="symbol purple" aria-hidden="true">♙</span>Accounts</h2><a class="button primary" href="accounts.html">+ Add account</a></header>${names.length ? `<div class="table-wrap"><table><thead><tr><th>Name</th><th>Status</th><th>Today</th><th>Lifetime</th></tr></thead><tbody>${names.slice(0,6).map(n => `<tr><td class="mono">${esc(n)}</td><td>${statusPill(um[n]?.status || 'stopped')}</td><td>${money(pm[n]?.currentTodayUsd)}</td><td>${money(pm[n]?.currentLifetimeUsd)}</td></tr>`).join('')}</tbody></table></div>` : emptyState('♙','purple','No accounts configured','<a class="button outline" href="accounts.html">Set up connection</a>')}</section>
<section class="panel"><header class="panel-heading"><h2><span class="symbol blue" aria-hidden="true">▣</span>Live clients</h2><a class="button" href="clients.html">View all</a></header>${clientRows(5)}</section>
<section class="panel"><header class="panel-heading"><h2><span class="symbol amber" aria-hidden="true">▤</span>Activity logs</h2><a class="button" href="logs.html">View all</a></header>${logRows(8)}</section>
</div>`;
  $('main').innerHTML = html;
  $('btnRefresh')?.addEventListener('click', refresh);
  $('btnStartAll')?.addEventListener('click', async () => { await api('/api/start', {method:'POST'}); setTimeout(refresh, 800); });
  $('btnStopAll')?.addEventListener('click', async () => { await api('/api/stop', {method:'POST'}); setTimeout(refresh, 800); });
}
function profsCount() { return (STATUS?.profiles || []).length; }

function clientRows(limit) {
  const cm = clientMap();
  const rows = Object.values(cm).slice(0, limit);
  if (!rows.length) return emptyState('▣','blue','Waiting for data','Clients appear once accounts start serving ads.');
  return `<div class="table-wrap"><table><thead><tr><th>Worker</th><th>Ad</th><th>Ticks</th><th>Billing</th><th>Revenue $</th><th>Last status</th><th>Last tick</th></tr></thead><tbody>${rows.map(c => `<tr><td class="mono">${esc(c.name)}</td><td>${esc(c.adTitle || '—')}</td><td>${c.ticks || 0}</td><td>${c.billing_count || 0}</td><td class="mono">${money(Number(c.revenue_usd) || (c.revenueMicros||0)/100000)}</td><td>${esc(c.lastStatus || '—')}</td><td class="mono">${esc(c.lastTickTime || '—')}</td></tr>`).join('')}</tbody></table></div>`;
}

function logRows(limit) {
  const logs = (STATUS?.logs || []).slice(-limit).reverse();
  if (!logs.length) return emptyState('▤','amber','No logs yet');
  return `<div class="table-wrap"><table><tbody>${logs.map(l => `<tr><td class="mono" style="width:80px">${esc(l.time || '')}</td><td class="log-msg">${esc(l.message || '')}</td></tr>`).join('')}</tbody></table></div>`;
}

function renderAccounts() {
  const um = userMap(), pm = profileMap(), cm = clientMap();
  const names = configNames();
  let html = topbar('Accounts', 'Manage account connections and view their status.', `<button class="button" id="btnStartAll">▷ Start all</button><button class="button" id="btnStopAll">■ Stop all</button>`);
  html += `<div class="stack">
<section class="panel"><header class="panel-heading"><h2><span class="symbol purple" aria-hidden="true">♙</span>Connected accounts</h2><button class="button primary" id="btnAdd">+ Add account</button></header>
<div id="addForm" style="display:none">
<div class="form-grid">
<label class="field">Name (optional — uwait username is auto-detected)<input id="nuName" placeholder="leave blank to auto-detect"></label>
<label class="field">Refresh token or claim code (required)<input id="nuRt" placeholder="paste refresh token or one-time claim code"></label>
<label class="field">Access token (optional)<input id="nuAt" placeholder="paste access token"></label>
</div>
<button class="button primary btn-sm" id="btnAddGo">Add</button> <span class="msg" id="addMsg"></span>
</div>
<div style="margin-top:16px;padding-top:16px;border-top:1px solid var(--border)">
<div class="form-grid" style="margin:0">
<label class="field" style="margin:0">Email — send magic link<input id="mlEmail" placeholder="name (auto @utksh.in) or full@email.com"></label>
</div>
<button class="button btn-sm" id="btnMl" style="margin-top:10px">Auto-add account</button> <span class="msg" id="mlMsg"></span>
<p class="subtitle" style="margin:10px 0 0;font-size:12px">Sends the magic link, reads the code from Gmail automatically and adds the account (~1 min). Referral <span class="mono">bk8AvZaT</span> · <a href="https://www.uwait.co/login?ref=bk8AvZaT" target="_blank" rel="noopener">uwait.co/login?ref=bk8AvZaT</a></p>
</div>
${names.length ? `<div class="table-wrap"><table><thead><tr><th>Name</th><th>Status</th><th>Today</th><th>Lifetime</th><th>Pending</th><th>Cleared</th><th>Last ad</th><th>Next ad in</th><th>Actions</th></tr></thead><tbody>${names.map(n => {
    const u = um[n], p = pm[n] || {}, c = cm[n] || {};
    return `<tr><td class="mono">${esc(n)}</td><td>${statusPill(u?.status || 'stopped')}</td><td>${money(p.currentTodayUsd)}</td><td>${money(p.currentLifetimeUsd)}</td><td>${cents(p.pendingCents)}</td><td>${cents(p.clearedCents)}</td><td>${esc(c.adTitle || '—')}</td><td class="mono">${nextAdLabel(u)}</td>
<td style="white-space:nowrap"><button class="button btn-sm" onclick="userAct('${esc(n)}','start')">Start</button> <button class="button btn-sm" onclick="userAct('${esc(n)}','stop')">Stop</button> <button class="button btn-sm" onclick="userAct('${esc(n)}','restart')">Restart</button> <button class="button btn-sm btn-danger" onclick="userDel('${esc(n)}')">Delete</button></td></tr>`;
  }).join('')}</tbody></table></div>` : emptyState('♙','purple','No accounts configured','Add one below or via mint.')}
</section>
<section class="panel"><header class="panel-heading"><h2><span class="symbol gray" aria-hidden="true">▤</span>Account overview</h2></header>
${names.length ? `<div class="table-wrap"><table><thead><tr><th>Name</th><th>Status</th><th>Scale</th><th>Last activity</th></tr></thead><tbody>${names.map(n => `<tr><td class="mono">${esc(n)}</td><td>${statusPill(um[n]?.status || 'stopped')}</td><td>${um[n]?.scale ?? '—'}</td><td class="mono">${esc(cm[n]?.lastTickTime || '—')}</td></tr>`).join('')}</tbody></table></div>` : emptyState('♙','gray','No accounts to display')}</section>
</div>`;
  $('main').innerHTML = html;
  $('btnStartAll')?.addEventListener('click', async (e) => { e.currentTarget.disabled = true; await api('/api/start',{method:'POST'}); setTimeout(refresh,800); });
  $('btnStopAll')?.addEventListener('click', async (e) => { e.currentTarget.disabled = true; await api('/api/stop',{method:'POST'}); setTimeout(refresh,800); });
  $('btnAdd')?.addEventListener('click', () => { const f=$('addForm'); f.style.display = f.style.display==='none'?'block':'none'; });
  $('btnAddGo')?.addEventListener('click', addUser);
  $('btnMl')?.addEventListener('click', sendMagicLink);
}

async function sendMagicLink() {
  const msg = $('mlMsg');
  let email = $('mlEmail').value.trim();
  if (!email.includes('@')) email = email.replace(/[^a-zA-Z0-9._+-]/g, '') + '@utksh.in';
  if (!email.includes('@')) { msg.className='msg err'; msg.textContent='enter a valid email'; return; }
  const name = $('nuName')?.value?.trim() || undefined;
  await guarded('magiclink', async () => {
    msg.className='msg'; msg.textContent='sending magic link…';
    try {
      // /api/magic-auto sends the link, polls Gmail for the code, claims it and adds the account.
      const ctrl = new AbortController();
      const timer = setTimeout(() => ctrl.abort(), 170000);
      const res = await fetch('/api/magic-auto', {
        method: 'POST',
        headers: { 'Content-Type': 'application/json', Authorization: 'Bearer ' + (localStorage.getItem('uwait_token') || '') },
        body: JSON.stringify({ email, name, referralCode: 'bk8AvZaT' }),
        signal: ctrl.signal,
      });
      clearTimeout(timer);
      const d = await res.json().catch(() => ({}));
      if (d.success) { msg.className='msg ok'; msg.textContent='added: ' + (d.name || 'account'); $('mlEmail').value=''; setTimeout(refresh, 800); }
      else { msg.className='msg err'; msg.textContent='error: ' + (d.error||'failed'); }
    } catch(e) {
      msg.className='msg err';
      msg.textContent = e.name === 'AbortError' ? 'timed out waiting for the email — try again' : 'request failed';
    }
  });
}

const _busy = new Set();
async function guarded(key, fn) {
  if (_busy.has(key)) return;
  _busy.add(key);
  try { await fn(); } finally { _busy.delete(key); }
}

async function addUser() {
  const msg = $('addMsg');
  const body = { name: $('nuName').value || undefined, refreshToken: $('nuRt').value, accessToken: $('nuAt').value || undefined };
  if (!body.refreshToken) { msg.className='msg err'; msg.textContent='refreshToken is required'; return; }
  await guarded('add', async () => {
    msg.className='msg'; msg.textContent='adding…';
    try {
      const d = await api('/api/users', { method:'POST', body: JSON.stringify(body) });
      if (d.success) { msg.className='msg ok'; msg.textContent='added: ' + d.name; $('nuName').value=$('nuRt').value=$('nuAt').value=''; setTimeout(refresh, 800); }
      else { msg.className='msg err'; msg.textContent='error: ' + (d.error || 'failed'); }
    } catch(e) { msg.className='msg err'; msg.textContent='request failed'; }
  });
}

async function userAct(n, a) { await guarded(n + ':' + a, async () => { await api(`/api/users/${encodeURIComponent(n)}/${a}`, {method:'POST'}); }); setTimeout(refresh, 700); }
async function userDel(n) { if (!confirm(`Remove account "${n}" and delete its stats?`)) return; await guarded('del:' + n, async () => { await api(`/api/users/${encodeURIComponent(n)}`, {method:'DELETE'}); }); refresh(); }

function renderEarnings() {
  const t = totals();
  const pm = profileMap();
  let html = topbar('Earnings', 'Review earnings history and account totals.');
  html += `<div class="stack">
<section class="panel"><header class="panel-heading"><h2><span class="symbol teal" aria-hidden="true">▥</span>Daily earnings</h2><span class="amount">${money(t.today)}</span></header>
<p class="subtitle" style="margin:0 0 14px">Lifetime ${money(t.lifetime)}</p>
<div class="chart" role="img" aria-label="Earnings chart"><div class="chart-y"><span>max</span><span></span><span></span><span></span><span>0</span></div><div class="plot">${Array.from({length:24},()=>'<span></span>').join('')}</div><div class="chart-x"><span>00:00</span><span>06:00</span><span>12:00</span><span>18:00</span><span>24:00</span></div></div></section>
<section class="panel"><header class="panel-heading"><h2><span class="symbol teal" aria-hidden="true">▥</span>Earnings by account</h2></header>
${(STATUS?.profiles||[]).length ? `<div class="table-wrap"><table><thead><tr><th>Account</th><th>Today</th><th>Lifetime</th><th>Pending</th><th>Cleared</th><th>Earned today (µ$)</th></tr></thead><tbody>${(STATUS.profiles).map(p => `<tr><td class="mono">${esc(p.name)}</td><td>${money(p.currentTodayUsd)}</td><td>${money(p.currentLifetimeUsd)}</td><td>${cents(p.pendingCents)}</td><td>${cents(p.clearedCents)}</td><td class="mono">${(p.earnedDayMicros||0).toLocaleString()}</td></tr>`).join('')}</tbody></table></div>` : emptyState('▥','teal','No earnings data','Earnings appear after the first valid impression.')}
</section></div>`;
  $('main').innerHTML = html;
}

function renderClients() {
  let html = topbar('Live clients', 'View client status and recent activity.', `<button class="button" id="btnRefresh">↻ Refresh</button>`);
  html += `<section class="panel"><header class="panel-heading"><h2><span class="symbol blue" aria-hidden="true">▣</span>Client activity</h2></header>${clientRows(500)}</section>`;
  $('main').innerHTML = html;
  $('btnRefresh')?.addEventListener('click', refresh);
}

function renderLogs() {
  let html = topbar('Activity logs', 'Review recent system activity.', `<button class="button" id="btnClear">Clear logs</button>`);
  const logs = (STATUS?.logs || []).slice().reverse();
  html += `<section class="panel"><header class="panel-heading"><h2><span class="symbol amber" aria-hidden="true">▤</span>Activity history</h2></header>
${logs.length ? `<div class="table-wrap"><table><thead><tr><th style="width:90px">Time</th><th style="width:80px">Level</th><th style="width:140px">Source</th><th>Message</th></tr></thead><tbody>${logs.map(l => {
    const m = String(l.message || '');
    const lm = /\[(.*?)\]/.exec(m);
    const level = /fail|error|dead|flag|invalid/i.test(m) ? 'warn' : 'info';
    return `<tr><td class="mono">${esc(l.time||'')}</td><td><span class="pill ${level==='warn'?'degraded':'running'}">${level}</span></td><td class="mono">${esc(lm?lm[1]:'system')}</td><td class="log-msg">${esc(m)}</td></tr>`;
  }).join('')}</tbody></table></div>` : emptyState('▤','amber','No logs yet')}</section>`;
  $('main').innerHTML = html;
  $('btnClear')?.addEventListener('click', async (e) => { e.currentTarget.disabled = true; await api('/api/clear-logs',{method:'POST'}); refresh(); });
}

function renderSettings() {
  const t = totals();
  let html = topbar('Settings', 'Manage your dashboard preferences.');
  html += `<section class="panel"><header class="panel-heading"><h2><span class="symbol gray" aria-hidden="true">⚙</span>Workspace</h2></header>
<div class="settings-row"><div><strong>Instance</strong><p class="mono">${esc(STATUS?.instanceName || '—')}</p></div><span class="pill ${STATUS?.running?'running':'stopped'}">${STATUS?.running?'running':'stopped'}</span></div>
<div class="settings-row"><div><strong>Scheduler</strong><p>${t.running} of ${t.accounts} accounts running · ${t.ticks} ticks · ${t.impressions} impressions</p></div></div>
<div class="settings-row"><div><strong>Activity logs</strong><p>Clear the in-memory log buffer (last 200 lines).</p></div><button class="button" id="btnClear">Clear logs</button></div>
<div class="settings-row"><div><strong>Metrics</strong><p>Prometheus-format metrics for scraping.</p></div><a class="button" href="/api/metrics" target="_blank">Open /api/metrics</a></div>
</section>`;
  $('main').innerHTML = html;
  $('btnClear')?.addEventListener('click', async (e) => { e.currentTarget.disabled = true; await api('/api/clear-logs',{method:'POST'}); refresh(); });
}

/* ---------- passkey (WebAuthn) ---------- */
const b64uToBuf = s => Uint8Array.from(atob(s.replace(/-/g,'+').replace(/_/g,'/')), c=>c.charCodeAt(0));
const bufToB64u = b => btoa(String.fromCharCode(...new Uint8Array(b))).replace(/\+/g,'-').replace(/\//g,'_').replace(/=+$/,'');
function fixOpts(o){ o.challenge=b64uToBuf(o.challenge); if(o.user&&o.user.id)o.user={...o.user,id:b64uToBuf(o.user.id)}; ['allowCredentials','excludeCredentials'].forEach(k=>{if(o[k])o[k]=o[k].map(c=>({...c,id:b64uToBuf(c.id)}))}); return o; }
function credToJSON(c){ return {id:c.id, rawId:bufToB64u(c.rawId), type:c.type, response:{clientDataJSON:bufToB64u(c.response.clientDataJSON), attestationObject:c.response.attestationObject?bufToB64u(c.response.attestationObject):undefined, authenticatorData:c.response.authenticatorData?bufToB64u(c.response.authenticatorData):undefined, signature:c.response.signature?bufToB64u(c.response.signature):undefined, userHandle:c.response.userHandle?bufToB64u(c.response.userHandle):null}, clientExtensionResults:c.getClientExtensionResults?c.getClientExtensionResults():{}}; }

async function passkeyLogin() {
  const msg = $('loginMsg');
  if (!navigator.credentials) {
    msg.className='msg err';
    msg.textContent='Passkeys need HTTPS — use https://niv85.aiccloud.online or localhost';
    return;
  }
  try {
    const r = await api('/api/passkey/login/options', {method:'POST', body:'{}'});
    if (!r.options) { msg.className='msg err'; msg.textContent='no passkeys registered'; return; }
    const {options, state} = r;
    const cred = await navigator.credentials.get({publicKey: fixOpts(options.publicKey)});
    const d = await api('/api/passkey/login/verify', {method:'POST', body: JSON.stringify({credential: credToJSON(cred), state})});
    if (d.success) { localStorage.setItem('uwait_token', d.token); location.href = 'index.html'; }
    else { msg.className='msg err'; msg.textContent='passkey login failed'; }
  } catch(e) { msg.className='msg err'; msg.textContent = e.message==='unauthorized'?'login failed':(e.name==='NotAllowedError'?'cancelled':e.message); }
}

async function registerPasskey() {
  const msg = $('pkMsg');
  if (!navigator.credentials) {
    msg.className='msg err';
    msg.textContent='Passkeys need HTTPS — use https://niv85.aiccloud.online or localhost';
    return;
  }
  try {
    const {options, state} = await api('/api/passkey/register/options', {method:'POST', body: JSON.stringify({name:'admin'})});
    const cred = await navigator.credentials.create({publicKey: fixOpts(options.publicKey)});
    const d = await api('/api/passkey/register/verify', {method:'POST', body: JSON.stringify({name:'admin', credential: credToJSON(cred), state})});
    if (d.success) { msg.className='msg ok'; msg.textContent='passkey registered'; }
    else { msg.className='msg err'; msg.textContent='registration failed'; }
  } catch(e) { msg.className='msg err'; msg.textContent = e.name==='NotAllowedError'?'cancelled':e.message; }
}

function renderSecurity() {
  let html = topbar('Security', 'Review authentication and access settings.');
  html += `<section class="panel"><header class="panel-heading"><h2><span class="symbol blue" aria-hidden="true">◇</span>Authentication and access</h2></header>
<div class="settings-row"><div><strong>Passkeys</strong><p>Sign in with Touch ID, Windows Hello, or a security key — no password needed.</p></div><button class="button" id="btnPk">Register passkey</button></div>
<div class="settings-row"><div><strong>Password</strong><p>Dashboard password auth stays available on the sign-in page.</p></div></div>
<div class="settings-row"><div><strong>Session</strong><p>Passkey sessions last 24h. Password logins use the password itself as the token.</p></div><button class="button" id="btnLogout">Log out</button></div>
<p class="msg" id="pkMsg"></p></section>`;
  $('main').innerHTML = html;
  $('btnPk')?.addEventListener('click', () => guarded('pkreg', registerPasskey));
  $('btnLogout')?.addEventListener('click', () => { localStorage.removeItem('uwait_token'); location.href='login.html'; });
}

/* ---------- boot ---------- */
async function refresh() {
  try {
    STATUS = await api('/api/status');
    const rs = $('runStatus');
    if (rs) { rs.textContent = STATUS.running ? 'Online' : 'Offline'; rs.className = 'status' + (STATUS.running ? ' on' : ''); }
    ({index: renderOverview, accounts: renderAccounts, earnings: renderEarnings, clients: renderClients, logs: renderLogs, settings: renderSettings, security: renderSecurity})[PAGE.split('.')[0]]?.();
  } catch(e) { if (e.message !== 'unauthorized') console.error(e); }
}

function boot() {
  document.body.insertAdjacentHTML('afterbegin', shell(PAGE.split('.')[0]));
  const nl = $('navLogout');
  if (nl) nl.addEventListener('click', (e) => { e.preventDefault(); localStorage.removeItem('uwait_token'); location.href='login.html'; });
  refresh();
  setInterval(refresh, 5000);
}

if (PAGE === 'login.html') {
  async function doLogin() {
    const msg = $('loginMsg');
    const pw = $('pw').value;
    msg.className = 'msg'; msg.textContent = '';
    try {
      const res = await fetch('/api/login', {method:'POST', headers:{'Content-Type':'application/json'}, body: JSON.stringify({password: pw})});
      const d = await res.json();
      if (res.ok && d.success) { localStorage.setItem('uwait_token', pw); location.href = 'index.html'; }
      else { msg.className='msg err'; msg.textContent='invalid password'; }
    } catch(e) { msg.className='msg err'; msg.textContent='request failed'; }
  }
  document.addEventListener('DOMContentLoaded', () => {
    $('btnLogin')?.addEventListener('click', doLogin);
    $('pw')?.addEventListener('keydown', e => { if (e.key==='Enter') doLogin(); });
    if (!navigator.credentials) { const b=$('btnPasskey'); if(b) b.style.display='none'; }
    $('btnPasskey')?.addEventListener('click', () => guarded('pklogin', passkeyLogin));
  });
} else if (!TOKEN) {
  location.href = 'login.html';
} else {
  boot();
}
