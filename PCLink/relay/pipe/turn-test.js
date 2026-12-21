// Checks the TURN verb: only a PC waiting in its room gets a login, and the
// login is coturn's use-auth-secret form, made with the server's secret.
//   node turn-test.js   → prints "ok" 3 times
const { spawn } = require('child_process');
const net = require('net');
const fs = require('fs');
const os = require('os');
const path = require('path');
const crypto = require('crypto');

const PORT = 47950;
const ROOM = 'cd'.repeat(32);
const dir = fs.mkdtempSync(path.join(os.tmpdir(), 'pipe-'));
const keyFile = path.join(dir, 'turn.key');
fs.writeFileSync(keyFile, 'north-wind\n');
const relay = spawn(process.execPath, [path.join(__dirname, 'relay-pipe.js')], {
  env: { ...process.env, PIPE_PORT: String(PORT), UDP_PORT: String(PORT + 1), PIPE_HOST: '127.0.0.1', STATE_DIRECTORY: dir, TURN_SECRET_FILE: keyFile },
  stdio: 'ignore',
});
const fail = (m) => { console.log('FAIL', m); relay.kill(); process.exit(1); };
setTimeout(() => fail('timeout'), 10_000);

const ask = (line) => new Promise((res) => {
  const s = net.connect(PORT, '127.0.0.1', () => s.write(line + '\n'));
  let b = '';
  s.on('data', (d) => { b += d; if (b.includes('\n')) { res(b.split('\n')[0]); s.destroy(); } });
  s.on('error', () => res('error'));
});

setTimeout(async () => {
  if ((await ask(`PCLINK-PIPE 1 TURN ${ROOM}`)) !== 'ERR offline') fail('no waiting PC must be refused');
  console.log('ok refused without a waiting PC');
  const pc = net.connect(PORT, '127.0.0.1', () => pc.write(`PCLINK-PIPE 1 WAIT ${ROOM}\n`));
  await new Promise((r) => pc.once('data', r));
  const reply = await ask(`PCLINK-PIPE 1 TURN ${ROOM}`);
  let t;
  try { t = JSON.parse(reply); } catch { fail('not JSON: ' + reply); }
  const [expiry, who] = t.username.split(':');
  const now = Date.now() / 1000;
  if (who !== 'pclink' || !(expiry > now + 11 * 3600 && expiry < now + 13 * 3600)) fail('username ' + t.username);
  console.log('ok username valid for 12 h');
  const want = crypto.createHmac('sha1', 'north-wind').update(t.username).digest('base64');
  if (t.credential !== want) fail('credential');
  console.log('ok credential matches coturn rule');
  pc.destroy(); relay.kill(); process.exit(0);
}, 500);
