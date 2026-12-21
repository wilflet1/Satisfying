#!/usr/bin/env node
// PCLink fast relay: a plain TCP byte pipe between the phone and the PC.
//
// The HTTPS relay (relay.php) turns every message into a web request, which
// adds a round trip to every tap and frame. Here both sides keep an ordinary
// TCP connection open instead, so bytes flow as soon as they're written.
// The phone's TLS session (pinned to the PC's certificate) runs end to end
// through the pipe: this relay only forwards ciphertext it cannot read.
//
// Every connection starts with one line, then (after "OK") raw bytes:
//   PC control:  "PCLINK-PIPE 1 WAIT <room>"     -> "OK", later "SESSION <sid>" per phone, "PING" keepalives
//   Phone:       "PCLINK-PIPE 1 OPEN <room>"     -> "OK" once the PC has joined, then the pipe
//   PC data:     "PCLINK-PIPE 1 ACCEPT <sid>"    -> "OK", then the pipe
// <room> is the PC's 64-hex secret room id, <sid> a 32-hex session id.
//
// Env: PIPE_PORT (default 47900), PIPE_HOST (default 0.0.0.0).

'use strict';
const net = require('net');
const crypto = require('crypto');

const PORT = Number(process.env.PIPE_PORT || 47900);
const HOST = process.env.PIPE_HOST || '0.0.0.0';
const HEADER_MAX = 200;
const HEADER_MS = 10_000;        // time to send the first line
const JOIN_MS = 15_000;          // how long a phone waits for the PC to join
const PING_MS = 25_000;          // keepalive on PC control connections
const MAX_PENDING_PER_ROOM = 4;
const MAX_CONNS = 400;

const ROOM = /^[0-9a-f]{64}$/;
const SID = /^[0-9a-f]{32}$/;

/** room -> PC control socket (the newest one wins). */
const waiting = new Map();
/** sid -> { phone, room, timer } */
const pending = new Map();
let conns = 0;

function log(...a) { console.log(new Date().toISOString(), ...a); }

function tune(sock) {
  sock.setNoDelay(true);
  sock.setKeepAlive(true, 30_000);
}

function readHeader(sock, cb) {
  let buf = Buffer.alloc(0);
  const timer = setTimeout(() => sock.destroy(), HEADER_MS);
  const onData = (chunk) => {
    buf = Buffer.concat([buf, chunk]);
    const nl = buf.indexOf(10);
    if (nl < 0) {
      if (buf.length > HEADER_MAX) sock.destroy();
      return;
    }
    clearTimeout(timer);
    sock.removeListener('data', onData);
    sock.pause();
    const line = buf.subarray(0, nl).toString('ascii').trim();
    const rest = buf.subarray(nl + 1);
    cb(line, rest);
  };
  sock.on('data', onData);
}

// ---------------------------------------------------------------- usage
// Server load and this month's traffic, for the phone's usage widget.
// Monthly counters live in STATE_DIR/usage.json (systemd StateDirectory).

const fs = require('fs');
const os = require('os');
const { execFile } = require('child_process');
const STATE_DIR = process.env.STATE_DIRECTORY || '/tmp';
const USAGE_FILE = `${STATE_DIR}/usage.json`;
const BW_LIMIT = Number(process.env.BW_LIMIT_BYTES || 8e12); // Hostinger KVM 2: 8 TB a month
const NET_IF = process.env.NET_IF || 'eth0';

const month = () => new Date().toISOString().slice(0, 7);
let usage = { month: month(), net: 0, lastNetRaw: null, rooms: {} };
try { usage = { ...usage, ...JSON.parse(fs.readFileSync(USAGE_FILE, 'utf8')) }; } catch (_) {}

function rollMonth() {
  if (usage.month !== month()) { usage.month = month(); usage.net = 0; usage.rooms = {}; }
}

function netRaw() {
  const line = fs.readFileSync('/proc/net/dev', 'utf8').split('\n').find((l) => l.trim().startsWith(NET_IF + ':'));
  if (!line) return 0;
  const f = line.split(':')[1].trim().split(/\s+/).map(Number);
  return f[0] + f[8]; // received + sent bytes since boot
}

/** Adds interface traffic since the last look (survives reboots: counters restart at 0). */
function sampleNet() {
  rollMonth();
  const raw = netRaw();
  const last = usage.lastNetRaw;
  usage.net += last == null ? 0 : raw >= last ? raw - last : raw;
  usage.lastNetRaw = raw;
}

function countRoom(room, bytes) {
  rollMonth();
  usage.rooms[room] = (usage.rooms[room] || 0) + bytes;
}

function save() {
  try { sampleNet(); fs.writeFileSync(USAGE_FILE, JSON.stringify(usage)); } catch (_) {}
}
setInterval(save, 60_000);
process.on('SIGTERM', () => { save(); process.exit(0); });

function disk() {
  return new Promise((resolve) => {
    execFile('df', ['-B1', '--output=used,size', '/'], (err, out) => {
      if (err) return resolve(null);
      const [used, size] = out.trim().split('\n')[1].trim().split(/\s+/).map(Number);
      resolve({ used, total: size });
    });
  });
}

async function stats(room) {
  sampleNet();
  const mem = fs.readFileSync('/proc/meminfo', 'utf8');
  const kb = (k) => Number((mem.match(new RegExp(`^${k}:\\s+(\\d+)`, 'm')) || [])[1] || 0) * 1024;
  return {
    host: os.hostname(),
    at: Date.now(),
    cpus: os.cpus().length,
    load: os.loadavg(),
    mem: { used: kb('MemTotal') - kb('MemAvailable'), total: kb('MemTotal') },
    disk: await disk(),
    bandwidth: { month: usage.month, used: usage.net, limit: BW_LIMIT },
    relay: { month: usage.month, bytes: usage.rooms[room] || 0 },
    uptime: os.uptime(),
  };
}

function splice(a, b, restA, restB, room) {
  if (room) {
    a.on('data', (d) => countRoom(room, d.length));
    b.on('data', (d) => countRoom(room, d.length));
  }
  // Bytes that arrived with the header line go first.
  if (restA && restA.length) b.write(restA);
  if (restB && restB.length) a.write(restB);
  a.pipe(b);
  b.pipe(a);
  const end = () => { a.destroy(); b.destroy(); };
  a.on('close', end);
  b.on('close', end);
  a.resume();
  b.resume();
}

// TURN logins: the secret coturn shares, read fresh each time (never logged).
const TURN_SECRET_FILE = process.env.TURN_SECRET_FILE || '';
const TURN_TTL = 12 * 3600;
function turnSecret() {
  if (!TURN_SECRET_FILE) return '';
  try { return fs.readFileSync(TURN_SECRET_FILE, 'utf8').trim(); } catch { return ''; }
}

const server = net.createServer((sock) => {
  if (++conns > MAX_CONNS) { conns--; sock.destroy(); return; }
  sock.on('close', () => { conns--; });
  sock.on('error', () => {});
  tune(sock);
  readHeader(sock, (line, rest) => {
    const parts = line.split(' ');
    if (parts.length !== 4 || parts[0] !== 'PCLINK-PIPE' || parts[1] !== '1') return sock.destroy();
    const [, , verb, id] = parts;

    if (verb === 'WAIT' && ROOM.test(id)) {
      const old = waiting.get(id);
      if (old && old !== sock) old.destroy();
      waiting.set(id, sock);
      sock.write('OK\n');
      const ping = setInterval(() => sock.write('PING\n'), PING_MS);
      sock.on('close', () => {
        clearInterval(ping);
        if (waiting.get(id) === sock) waiting.delete(id);
      });
      // The PC never sends anything else on this connection; drain it.
      sock.on('data', () => {});
      sock.resume();
      log('pc waiting', id.slice(0, 8));
      return;
    }

    if (verb === 'OPEN' && ROOM.test(id)) {
      const pc = waiting.get(id);
      if (!pc) { sock.end('ERR offline\n'); return; }
      let inRoom = 0;
      for (const p of pending.values()) if (p.room === id) inRoom++;
      if (inRoom >= MAX_PENDING_PER_ROOM) { sock.end('ERR busy\n'); return; }
      const sid = crypto.randomBytes(16).toString('hex');
      const timer = setTimeout(() => {
        pending.delete(sid);
        sock.end('ERR timeout\n');
      }, JOIN_MS);
      pending.set(sid, { phone: sock, room: id, timer, rest });
      sock.on('close', () => {
        const p = pending.get(sid);
        if (p && p.phone === sock) { clearTimeout(p.timer); pending.delete(sid); }
      });
      pc.write(`SESSION ${sid}\n`);
      log('phone open', id.slice(0, 8), sid.slice(0, 8));
      return;
    }

    if (verb === 'STATS' && ROOM.test(id)) {
      // Only a PC that's registered here (waiting in its room) may ask.
      if (!waiting.has(id)) { sock.end('ERR offline\n'); return; }
      stats(id).then((s) => sock.end(JSON.stringify(s) + '\n'), () => sock.end('ERR stats\n'));
      return;
    }

    if (verb === 'TURN' && ROOM.test(id)) {
      // A 12-hour login for the TURN server (coturn use-auth-secret), so the
      // shared secret never leaves this server. Same rule as STATS.
      if (!waiting.has(id)) { sock.end('ERR offline\n'); return; }
      const secret = turnSecret();
      if (!secret) { sock.end('ERR turn\n'); return; }
      const username = `${Math.floor(Date.now() / 1000) + TURN_TTL}:pclink`;
      const credential = crypto.createHmac('sha1', secret).update(username).digest('base64');
      sock.end(JSON.stringify({ username, credential, ttl: TURN_TTL }) + '\n');
      return;
    }

    if (verb === 'ACCEPT' && SID.test(id)) {
      const p = pending.get(id);
      if (!p) { sock.end('ERR gone\n'); return; }
      pending.delete(id);
      clearTimeout(p.timer);
      p.phone.write('OK\n');
      sock.write('OK\n');
      splice(p.phone, sock, p.rest, rest, p.room);
      log('joined', id.slice(0, 8));
      return;
    }

    sock.destroy();
  });
});

server.on('error', (e) => { log('server error', e.message); process.exit(1); });
server.listen(PORT, HOST, () => log(`pclink pipe relay on ${HOST}:${PORT}`));

// ---------------------------------------------------------------- UDP
// Direct connections. Each side asks "what's my public address?" here, swaps
// addresses with the other over the pipe, and punches through its router.
// When that fails, the same datagrams bounce through here instead.
//   "PCLINK-STUN 1"                              -> "ADDR <ip>:<port>"
//   "PCLINK-BIND 1 <room> <sid16hex> pc|phone"   -> "BOUND" | "ERR room"
//     (only for a room whose PC is waiting on the pipe, like STATS)
//   then any datagram starting with the 8 sid bytes is forwarded to the
//   other side's last BIND address. Bindings expire after 60 s idle; both
//   sides re-BIND with their keep-alives.

const dgram = require('dgram');
const UDP_PORT = Number(process.env.UDP_PORT || 47901);
const BIND_SID = /^[0-9a-f]{16}$/;
const BIND_IDLE_MS = 60_000;
const MAX_BINDS = 2000;
/** sidHex -> { pc, phone, room, at } (pc/phone: {address, port}) */
const binds = new Map();

// Dual-stack by default (IPv4 arrives as ::ffff:a.b.c.d): mobile networks often use IPv6.
const UDP_HOST = process.env.UDP_HOST || (HOST === '0.0.0.0' ? '::' : HOST);
const udp = dgram.createSocket({ type: UDP_HOST.includes(':') ? 'udp6' : 'udp4' });
udp.on('error', (e) => log('udp error', e.message));
udp.on('message', (msg, from) => {
  if (msg.length >= 7 && msg.subarray(0, 7).toString('latin1') === 'PCLINK-') {
    const parts = msg.toString('latin1').trim().split(' ');
    const reply = (s) => udp.send(Buffer.from(s), from.port, from.address);
    if (parts[0] === 'PCLINK-STUN' && parts[1] === '1') {
      const ip = from.address.startsWith('::ffff:') ? from.address.slice(7) : from.address;
      return reply(ip.includes(':') ? `ADDR [${ip}]:${from.port}` : `ADDR ${ip}:${from.port}`);
    }
    if (parts[0] === 'PCLINK-BIND' && parts[1] === '1' && parts.length === 5) {
      const [, , room, sid, role] = parts;
      if (!ROOM.test(room) || !BIND_SID.test(sid) || (role !== 'pc' && role !== 'phone')) return;
      if (!waiting.has(room)) return reply('ERR room');
      let b = binds.get(sid);
      if (b && b.room !== room) return reply('ERR room');
      if (!b) {
        if (binds.size >= MAX_BINDS) return;
        b = { room, pc: null, phone: null, at: 0 };
        binds.set(sid, b);
      }
      b[role] = { address: from.address, port: from.port };
      b.at = Date.now();
      return reply('BOUND');
    }
    return;
  }
  if (msg.length < 9) return;
  const b = binds.get(msg.subarray(0, 8).toString('hex'));
  if (!b) return;
  const same = (e) => e && e.address === from.address && e.port === from.port;
  const to = same(b.pc) ? b.phone : same(b.phone) ? b.pc : null;
  if (!to) return;
  b.at = Date.now();
  countRoom(b.room, msg.length);
  udp.send(msg, to.port, to.address);
});
setInterval(() => {
  const now = Date.now();
  for (const [sid, b] of binds) if (now - b.at > BIND_IDLE_MS) binds.delete(sid);
}, 15_000).unref();
udp.bind(UDP_PORT, UDP_HOST, () => log(`pclink udp on ${UDP_HOST}:${UDP_PORT}`));
