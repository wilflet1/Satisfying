#!/usr/bin/env node
// Tests the relay's UDP reflector and bounce: node relay/pipe/udp-test.js
'use strict';
const { spawn } = require('child_process');
const dgram = require('dgram');
const net = require('net');
const os = require('os');
const path = require('path');
const assert = require('assert');

const TCP = 47000 + Math.floor(Math.random() * 900);
const UDP = TCP + 1;
const ROOM = 'ab'.repeat(32);
const SID = Buffer.from('0123456789abcdef', 'hex');

const relay = spawn(process.execPath, [path.join(__dirname, 'relay-pipe.js')], {
  env: { ...process.env, PIPE_PORT: TCP, UDP_PORT: UDP, PIPE_HOST: '127.0.0.1', STATE_DIRECTORY: os.tmpdir() },
  stdio: ['ignore', 'ignore', 'inherit'],
});
const done = (code) => { relay.kill(); process.exit(code); };
setTimeout(() => { console.error('timeout'); done(1); }, 10_000);

const sock = () => new Promise((r) => { const s = dgram.createSocket('udp4'); s.bind(0, '127.0.0.1', () => r(s)); });
const ask = (s, msg) => new Promise((resolve) => {
  s.once('message', (m) => resolve(m));
  s.send(Buffer.isBuffer(msg) ? msg : Buffer.from(msg), UDP, '127.0.0.1');
});
const silent = (s, msg, ms = 400) => new Promise((resolve) => {
  const t = setTimeout(() => { s.removeListener('message', bad); resolve(); }, ms);
  const bad = () => { clearTimeout(t); resolve('got a reply'); };
  s.once('message', bad);
  s.send(msg, UDP, '127.0.0.1');
});

setTimeout(async () => {
  try {
    // A PC waiting in its room on the TCP pipe.
    const pc = net.connect(TCP, '127.0.0.1');
    await new Promise((r) => pc.once('connect', r));
    pc.write(`PCLINK-PIPE 1 WAIT ${ROOM}\n`);
    await new Promise((r) => pc.once('data', r));

    const a = await sock();
    const b = await sock();

    const addr = (await ask(a, 'PCLINK-STUN 1')).toString();
    assert.strictEqual(addr, `ADDR 127.0.0.1:${a.address().port}`);
    console.log('ok stun');

    assert.strictEqual((await ask(a, `PCLINK-BIND 1 ${'cd'.repeat(32)} ${SID.toString('hex')} pc`)).toString(), 'ERR room');
    console.log('ok unknown room refused');

    assert.strictEqual((await ask(a, `PCLINK-BIND 1 ${ROOM} ${SID.toString('hex')} pc`)).toString(), 'BOUND');
    assert.strictEqual((await ask(b, `PCLINK-BIND 1 ${ROOM} ${SID.toString('hex')} phone`)).toString(), 'BOUND');
    const pkt = Buffer.concat([SID, Buffer.from([2]), Buffer.from('hi')]);
    // b's packet is forwarded to a.
    const atPc = new Promise((r) => a.once('message', r));
    b.send(pkt, UDP, '127.0.0.1');
    assert.deepStrictEqual(await atPc, pkt);
    console.log('ok bounce');

    const stray = Buffer.concat([Buffer.from('fedcba9876543210', 'hex'), Buffer.from([2, 1, 2, 3])]);
    assert.strictEqual(await silent(b, stray), undefined);
    console.log('ok unbound sid ignored');
    done(0);
  } catch (e) {
    console.error(e);
    done(1);
  }
}, 600);
