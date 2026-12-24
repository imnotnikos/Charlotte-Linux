// Opens 36 tabs on Linux, one each second, and shows how much memory that takes and how fast the tab bar answers. Takes about a minute.
// Build it first, with cargo build --release. Usage: dbus-run-session -- xvfb-run -a -s "-screen 0 1280x900x24" node tests/many.mjs
import { spawn, execFileSync } from 'node:child_process';
import fs from 'node:fs';
import os from 'node:os';
import path from 'node:path';
const PORT = 9399, nine = ['www.youtube.com', 'www.bbc.com', 'github.com', 'en.wikipedia.org/wiki/Spider', 'developer.mozilla.org',
  'www.theguardian.com', 'stackoverflow.com', 'news.ycombinator.com', 'www.reddit.com'];
const sleep = ms => new Promise(r => setTimeout(r, ms)), folder = fs.mkdtempSync(path.join(os.tmpdir(), 'charlotte-'));
const app = spawn('target/release/charlotte', { stdio: 'ignore', env: { ...process.env, XDG_DATA_HOME: folder, CHARLOTTE_DEBUG_PORT: String(PORT) } });
const memory = () => Number(execFileSync('python3', ['tests/memory.py', '--now', String(app.pid)], { encoding: 'utf8' }));
try {
  let toolbar;
  for (let i = 0; i < 40 && !toolbar; i++) {
    await sleep(500);
    toolbar = await fetch(`http://127.0.0.1:${PORT}/json/list`).then(r => r.json()).then(all => all.find(t => t.title === 'Toolbar')).catch(() => null);
  }
  const ws = new WebSocket(toolbar.webSocketDebuggerUrl), waiting = new Map(); let n = 0;
  await new Promise(r => ws.onopen = r);
  ws.onmessage = e => { const m = JSON.parse(e.data); waiting.get(m.id)?.(m.result?.result?.value); };
  const js = expression => new Promise(r => { waiting.set(++n, r); ws.send(JSON.stringify({ id: n, method: 'Runtime.evaluate', params: { expression, awaitPromise: true, returnByValue: true } })); });
  await sleep(4000); // The filter lists arrive.
  let most = 0;
  for (let i = 0; i < 36; i++) {
    await js(`send('openTab https://${nine[i % 9]}')`); const next = sleep(1000);
    if (i % 3 === 2) most = Math.max(most, memory());
    await next;
  }
  for (let i = 0; i < 5; i++) { most = Math.max(most, memory()); await sleep(3000); }
  const loaded = await js(`state.tabs.filter(t => !t.asleep).length + ' of ' + state.tabs.length`);
  console.log(`RESULT 36 tabs: ${most} MB at most, ${memory()} MB 15 seconds after the last, ${loaded} loaded`);
  const clicks = [];
  for (let i = 0; i < 20; i++) {
    clicks.push(await js(`new Promise(done => { const id = state.tabs[${(i * 7) % 36}].id, start = performance.now(); send('select ' + id);
      const look = () => state.active === id || performance.now() - start > 2000 ? done(Math.round(performance.now() - start)) : setTimeout(look, 1); look(); })`));
    await sleep(400);
  }
  console.log(`RESULT clicks on tabs: ${clicks.sort((a, b) => a - b).join(' ')} ms`);
} finally {
  app.kill('SIGKILL');
}
process.exit(0);
