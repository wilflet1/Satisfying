# Direct Connection (UDP tunnel + WebRTC) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Phone and PC talk directly over UDP (a KCP tunnel that carries all of
PCLink), with WebRTC as a switchable transport for the live screen, falling
back to the relay server.

**Architecture:** The relay server adds a UDP reflector and a UDP bounce. The
PC agent and the phone swap address candidates over their existing
connection, punch through both routers, and run KCP. The KCP stream is
handed to the existing TLS + JSON layers, the same way the TCP relay pipe is
today. Separately, a WebRTC peer carries the H.264 the graphics card already
makes, plus input data channels, for the live screen. A setting chooses
Direct tunnel / WebRTC / Server only.

**Tech Stack:**
- PC: Rust (tokio); crates `kcp` 0.5 and `webrtc` 0.12.
- Phone: Kotlin. A KCP port of `ikcp.c` (MIT) and `io.github.webrtc-sdk:android:125.6422.07`.
- Relay server: Node (`relay-pipe.js`) and coturn.

**Spec:** `docs/superpowers/specs/2026-12-21-direct-connection-design.md`

## Global Constraints

- Server UDP port **47901** (reflector + bounce); TURN **3478/udp**. TCP pipe **47900** is unchanged.
- Datagram header: `sid` (8 bytes, random per session) + `kind` (1 byte): `0` probe, `1` probe-ack, `2` kcp, `3` keep-alive. Anything without a known `sid` is dropped unread.
- KCP: `conv` = low 32 bits of `sid`; `nodelay(1, 10, 2, 1)`; window 1024/1024; MTU 1200.
- Timeouts: punching **3 s**; ICE **5 s**; keep-alive every **15 s**; tunnel declared dead after **10 s** silence.
- Fallback order: direct UDP → UDP bounce via server → TCP pipe → HTTPS relay.
- TLS with the pinned PC certificate always runs on top of the tunnel. Nothing is ever sent unencrypted beyond the probe and bounce headers.
- Path label wording: "direct", "via server (UDP)", "via server".
- Toggle wording: Settings → "Connection for the live screen": "Direct tunnel" (default), "WebRTC", "Server only".
- User-visible text never names the server "Mary".
- Relay server changes follow the mary skill: read status first, log every change, run `systemctl is-active caddy` after any reload, never print secrets.

## Review Focus

- Phone switches Wi-Fi ↔ mobile data mid-session → the tunnel dies within 10 s and today's reconnect brings it back via whichever path works. *Test: Task 7, `tunnel_dies_on_silence`.*
- Router blocks all punching (symmetric NAT) → the session lands on UDP bounce within 3 s, never hangs. *Test: Task 4, `falls_back_to_bounce_when_no_probe_reply`.*
- Stray or forged datagrams to the PC's UDP port → ignored, no panic, no reply. *Test: Task 3, `unknown_sid_is_dropped`.*
- Big bursts (a 2K keyframe, ~300 KB) over 5% loss → delivered intact and in order. *Test: Task 3, `kcp_stream_survives_loss`.*
- Two phones or an old app version → an old phone never asks for `p2p.offer`, so it keeps working over the relay. *Test: Task 5, `offer_is_optional`.*

---

### Task 1: Relay server UDP reflector and bounce

**Files:**
- Modify: `relay/pipe/relay-pipe.js`
- Create: `relay/pipe/udp-test.js`
- Modify: `relay/pipe/pclink-pipe.service` (comment only, port note)

**Interfaces:**
- Produces, UDP 47901:
  - `PCLINK-STUN 1` → reply `ADDR <ip>:<port>`.
  - `PCLINK-BIND 1 <room> <sid-hex> <pc|phone>` → reply `BOUND`. Accepted only for a room with a waiting PC on the TCP pipe (same rule as `STATS`), else `ERR room`.
  - Afterwards, any datagram whose first 8 bytes equal a bound `sid` is forwarded to the other side's last-seen address. Bounce bytes count toward the room's monthly relay total.

- [ ] **Step 1:** Write `udp-test.js`. It starts the relay on random ports, opens a fake waiting PC on the TCP port, and checks:
  - STUN returns `127.0.0.1:<sender port>`.
  - BIND for an unknown room returns `ERR room`.
  - After both sides BIND, a datagram from phone `[sid|2|"hi"]` arrives at the PC unchanged.
  - A datagram with an unbound sid gets no reply.
- [ ] **Step 2:** Run `node relay/pipe/udp-test.js`. Expected: FAIL, no UDP listener.
- [ ] **Step 3:** Add a `dgram` socket (IPv6 dual-stack) to `relay-pipe.js`. Bindings live in `Map<sidHex, {pc, phone, room, at}>` and expire after 60 s idle.
- [ ] **Step 4:** Run the test. Expected: `ok` printed 4 times.
- [ ] **Step 5:** Deploy with the mary skill:
  1. `status`.
  2. Copy the file; `ufw allow 47901/udp`; `systemctl restart pclink-pipe`.
  3. From the PC, check that STUN answers.
  4. `mary.mjs log "pclink-pipe: UDP 47901 reflector + bounce"`.

### Task 2: PC datagram wire format and reflector client

**Files:**
- Create: `pc/src/p2p/mod.rs`, `pc/src/p2p/wire.rs`, `pc/src/p2p/stun.rs`
- Modify: `pc/src/lib.rs` (`pub mod p2p;`), `pc/Cargo.toml` (`kcp = "0.5"`)

**Interfaces:**
- Produces:
  - `wire::Kind { Probe = 0, ProbeAck = 1, Kcp = 2, KeepAlive = 3 }`
  - `wire::encode(sid: u64, kind: Kind, payload: &[u8]) -> Vec<u8>`
  - `wire::decode(buf: &[u8]) -> Option<(u64, Kind, &[u8])>`
  - `stun::public_addr(sock: &tokio::net::UdpSocket, server: SocketAddr) -> Result<SocketAddr>` (3 tries, 500 ms each)

- [ ] **Step 1:** Write tests in `wire.rs`:
  - `roundtrip`: encode then decode gives the same sid, kind and payload.
  - `short_or_bad_kind_is_none`: under 9 bytes, or kind 9, gives `None`.
- [ ] **Step 2:** Write a test in `stun.rs`, `parses_addr_reply`. A local fake reflector replies `ADDR 1.2.3.4:5678`, and the result is `1.2.3.4:5678`.
- [ ] **Step 3:** Run `cargo test p2p::`. Expected: FAIL (missing).
- [ ] **Step 4:** Implement both. Run again. Expected: 3 pass.

### Task 3: PC KCP stream over UDP

**Files:**
- Create: `pc/src/p2p/kcp_stream.rs`

**Interfaces:**
- Consumes: `wire::{encode, decode, Kind}`.
- Produces: `KcpStream::new(sock: Arc<UdpSocket>, peer: Arc<Mutex<SocketAddr>>, sid: u64) -> KcpStream`, implementing `AsyncRead + AsyncWrite + Unpin + Send`.
  - A driver task ticks KCP every 10 ms, routes `Kind::Kcp` payloads in, and answers `Probe` with `ProbeAck`.
  - Every datagram sets `last_heard`. After 10 s of silence, reads return `UnexpectedEof`.
  - `peer` is updated to the source of the latest valid datagram (handles NAT rebinding).

- [ ] **Step 1:** Write the tests, with two `KcpStream`s over loopback sockets joined by an in-process lossy forwarder (seeded RNG):
  - `kcp_stream_survives_loss`: 300 KB of random bytes at 5% loss and with reordering arrive identical within 5 s.
  - `unknown_sid_is_dropped`: 1000 datagrams with another sid. The stream reads nothing, no task panics, and nothing goes back to the sender.
  - `tunnel_dies_on_silence`: with the peer gone, a read returns `UnexpectedEof` after 10 to 11 s. Use `tokio::time::pause` and advance the clock.
- [ ] **Step 2:** Run `cargo test kcp_stream`. Expected: FAIL.
- [ ] **Step 3:** Implement with the `kcp` crate (`Kcp::new(conv, Output)` where `Output` writes `wire::encode(sid, Kcp, ..)` to the socket). Apply the Global Constraints settings.
- [ ] **Step 4:** Run the tests. Expected: 3 pass.

### Task 4: PC candidates and punching

**Files:**
- Create: `pc/src/p2p/punch.rs`

**Interfaces:**
- Consumes: `stun::public_addr`, `wire`.
- Produces:
  - `struct Candidates { addrs: Vec<SocketAddr> }` (serde).
  - `gather(sock: &UdpSocket, reflector: SocketAddr) -> Candidates`: public v4 from the reflector, plus every local non-loopback IPv4 and IPv6 address with the socket's port.
  - `punch(sock: &UdpSocket, sid: u64, theirs: &Candidates, timeout: Duration) -> Result<SocketAddr>`: sends `Probe` to every candidate every 100 ms. Done when a `ProbeAck` arrives and a `Probe` from them has been acked.
  - `bounce(sock: &UdpSocket, reflector: SocketAddr, room: &str, sid: u64, role: &str) -> Result<SocketAddr>`: sends BIND and returns the reflector address as the peer.

- [ ] **Step 1:** Write the tests:
  - `punches_on_loopback`: two sockets, each given the other's `Candidates`. Both return the other's address within 1 s.
  - `falls_back_to_bounce_when_no_probe_reply`: the candidates point at a closed port. `punch` returns `Err` after 3 s (paused time). The caller then calls `bounce`, against the Task 1 fake reflector, and gets `Ok`.
- [ ] **Step 2:** Run them. Expected: FAIL. Implement. Run again. Expected: PASS.

### Task 5: PC `p2p.offer` op wired to the agent

**Files:**
- Create: `pc/src/p2p/session.rs`
- Modify: `pc/src/agent.rs` (op match near `"usage.report"`), `pc/src/relay.rs` (expose `pipe_host()` and the room for the reflector address)

**Interfaces:**
- Consumes: Tasks 2–4. `server::handle_relayed(agent, stream)` already accepts any `AsyncRead + AsyncWrite`.
- Produces: op `p2p.offer {sid: hex, candidates: Candidates}` → `{candidates: Candidates}`, then (spawned) punching, falling back to bounce, then `KcpStream`, then `handle_relayed`. Each stage is logged: `[p2p] stun|punch|bounce|kcp|tls …`.

- [ ] **Step 1:** Write the test `offer_is_optional`: an agent with no `p2p.offer` ever called still serves `screen.start` over the existing test link (the existing e2e harness).
- [ ] **Step 2:** Write the test `offer_returns_candidates`: calling the op on a test agent returns at least one candidate.
- [ ] **Step 3:** Implement and run `cargo test`. Expected: all pass, including the existing 40.

### Task 6: Phone KCP port

**Files:**
- Create: `android/app/src/main/java/dev/pclink/Kcp.kt`, `android/app/src/test/java/dev/pclink/KcpTest.kt`
- Modify: `android/app/build.gradle.kts` (`testImplementation("junit:junit:4.13.2")`)

**Interfaces:**
- Produces: `class Kcp(conv: Int, output: (ByteArray, Int) -> Unit)` with `send(buf: ByteArray, off: Int, len: Int)`, `input(buf: ByteArray, off: Int, len: Int): Int`, `recv(dst: ByteArray): Int` (-1 when empty), `update(nowMs: Long)`, `nodelay(nd, interval, resend, nc)`, `wndsize(snd, rcv)`, `setMtu(mtu)`. It ports `ikcp.c` one-to-one, credited in the file header.

- [ ] **Step 1:** Write `KcpTest.kcpSurvivesLoss`: two `Kcp`s joined by a 5%-loss shuffling queue deliver 300 KB intact.
- [ ] **Step 2:** Write `KcpTest.interopWithRust`: decode a captured byte sequence produced by the PC's `kcp` crate. The fixture is written by a Rust test in Task 3 to `pc/tests/fixtures/kcp-hello.bin`.
- [ ] **Step 3:** Run `./gradlew testReleaseUnitTest`. Expected: FAIL. Implement. Run again. Expected: PASS.

### Task 7: Phone tunnel and switch-over

**Files:**
- Create: `android/app/src/main/java/dev/pclink/P2p.kt`
- Modify: `LinkService.kt` (connect loop), `Link.kt` (`viaSlowRelay`, plus a new `val path: String`)

**Interfaces:**
- Consumes: `Kcp`. Op `p2p.offer` (Task 5). The server UDP protocol (Task 1).
- Produces: `P2p.open(link: Link, host: String, room: String): Pair<Int, String>?`. It returns a local bridge port, in the same style as `Relay.openPipe`, and the path ("direct" or "via server (UDP)"). It returns `null` on failure.
- Behaviour in `LinkService`: after a relay link is up and the setting is not "Server only", call `P2p.open` on a background thread. On success, open a new `Link` on the bridge port, swap it in as `current` (the same path as a reconnect), and close the relay link. Keep-alive is every 15 s; 10 s of silence ends the bridge, which triggers today's reconnect.

- [ ] **Step 1:** Write `P2pTest.tunnelDiesOnSilence` (JVM). The bridge port closes 10 s after the last datagram, using an injected clock.
- [ ] **Step 2:** Implement. Build `PCLINK_BUILD=46`.
- [ ] **Step 3 (real):** With the phone on mobile data, `agent.log` shows `[p2p] tls ok` and the path. Report the PC's `video:` fps and `waits for acks` against today's figures.

### Task 8: Toggle and path label

**Files:**
- Modify: `Prefs.kt` (`var transport: String`, one of `"tunnel"`, `"webrtc"`, `"server"`, default `"tunnel"`), `MainActivity.kt` (the Settings radio group with the Global Constraints wording), `ScreenPanel.kt` (a label in the top row showing `link.path`)

- [ ] **Step 1:** Implement. "Server only" skips `P2p.open`. Changing the setting reconnects.
- [ ] **Step 2:** Build. Check on the phone that each option shows the expected label.

### Task 9: Pacing retune over the tunnel

**Files:**
- Modify: `pc/src/screen.rs` (`QUEUE_ALLOWANCE`, `MAX_IN_FLIGHT`)

- [ ] **Step 1:** From `agent.log` over the tunnel, record the base round trip and fps.
- [ ] **Step 2:** Lower `QUEUE_ALLOWANCE` to `max(60 ms, base)`. Keep `pacing_holds_back_only_when_frames_queue` passing, updated to the new constant. Re-measure, and keep the setting only if fps holds.

### Task 10: TURN on the relay server

**Files:**
- Create: `relay/turn/turnserver.conf`, `relay/turn/README.md`
- Modify: PC config `config.toml` (new `turn_secret`, never logged), `pc/src/p2p/turn.rs`

**Interfaces:**
- Produces: op `rtc.turn` → `{urls: ["turn:<host>:3478?transport=udp"], username: "<expiry>:pclink", credential: base64(HMAC-SHA1(secret, username))}`, valid for 12 h (coturn `use-auth-secret`).

- [ ] **Step 1:** Write the test `turn_credential_matches_coturn_rule`, which checks the HMAC against a fixed vector.
- [ ] **Step 2:** Install coturn on the server with the mary skill:
  1. `status`.
  2. `apt install coturn`; config with `use-auth-secret`, `realm=<relay host>` and `no-tcp-relay`; `ufw allow 3478/udp` and relay ports `49160:49200/udp`.
  3. Put the secret into PC config without printing it.
  4. Log the change.
- [ ] **Step 3:** Check with `turnutils_uclient` from the PC that allocation succeeds.

### Task 11: PC WebRTC live screen

**Files:**
- Create: `pc/src/rtc.rs`
- Modify: `pc/src/screen.rs` (an `rtc` sink option on `run_video_gpu`, sending frames to a `TrackLocalStaticSample` instead of `screen.video` events), `pc/src/agent.rs` (ops `rtc.offer`, `rtc.candidate`), `pc/Cargo.toml` (`webrtc = "0.12"`)

**Interfaces:**
- Consumes: `GpuVideo` (existing), `rtc.turn` (Task 10), `parse_input` / `screen.pointer` handlers (existing).
- Produces:
  - Ops: `rtc.offer {sdp, monitor, fps, max_w}` → `{sdp}`; `rtc.candidate {candidate}` in both directions, as events.
  - Data channels: `input-fast` (unordered, `maxRetransmits 0`), carrying `screen.pointer` move JSON; `input` (reliable), carrying any other `input` / `screen.pointer` JSON. Both use the existing handlers.
  - Bitrate loop: once a second, from RTCP receiver-report loss: above 5% loss, ×0.85; under 2%, ×1.05; clamped to 2–20 Mbps. It calls a new `GpuVideo::set_bitrate(bps: u32)`, which uses `CODECAPI_AVEncCommonMeanBitRate`.

- [ ] **Step 1:** Write the test `rtc_loopback_delivers_h264`: two webrtc-rs peers in-process. Ten encoded frames from `gpu_live`-style capture arrive as samples on the other side. Mark it `#[ignore]`, since it needs the GPU.
- [ ] **Step 2:** Write the test `bitrate_loop_steps`: a feed of loss values gives the expected bitrates.
- [ ] **Step 3:** Implement. Run `cargo test`. Expected: all pass.

### Task 12: Phone WebRTC live screen

**Files:**
- Create: `android/app/src/main/java/dev/pclink/RtcView.kt`
- Modify: `ScreenPanel.kt` (when `prefs.transport == "webrtc"`, start `RtcView` instead of `restart()`'s `screen.start`, and send input through its channels), `android/app/build.gradle.kts` (`implementation("io.github.webrtc-sdk:android:125.6422.07")`)

**Interfaces:**
- Consumes: ops `rtc.turn`, `rtc.offer`, `rtc.candidate`.
- Produces: `RtcView.start(link: Link, monitor: Int, texture: SurfaceTexture, onSize: (Int, Int) -> Unit)`, `sendInput(json: JSONObject, fast: Boolean)`, `stop()`.
  - Video renders through `EglRenderer.createEglSurface(texture)` into the panel's existing `TextureView`, so `place()`, zoom, the pointer and the keyboard restore all work unchanged. The frame rect is always the whole monitor.
- Fallback: no ICE connection within 5 s, or the peer fails → `stop()`, then today's `restart()`.

- [ ] **Step 1:** Implement. Build `PCLINK_BUILD=47`.
- [ ] **Step 2 (real):** On mobile data with "WebRTC" chosen, the label shows the path and the PC log shows rtc fps and bitrate. Compare a fast pan and a tap against "Direct tunnel".

### Task 13: Compare and choose the default

- [ ] **Step 1:** With the user, use each toggle option for a minute on mobile data, and record fps, tap delay (from the phone's tap to the PC log) and the user's verdict.
- [ ] **Step 2:** Set the default in `Prefs.transport` to the winner. Build and send.
