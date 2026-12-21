# Direct connection: UDP tunnel and WebRTC, with a toggle

Date: 2026-12-21. Status: draft for review.

## Goal

Make the live PC screen as smooth and responsive as Chrome Remote Desktop
while the phone is away from home (mobile data, other Wi-Fi). Today every
byte goes phone ↔ relay server ↔ PC over TCP: about 0.3 s round trip, and a
lost packet stalls everything behind it.

Success:
- Most connections go phone ↔ PC directly (no extra trip via the server).
- A tap reaches the PC in roughly the direct network round trip.
- The live view holds 30 fps at 2K without delay building up.
- When no direct path exists, everything still works through the server.
- A setting switches between the two new transports, so they can be compared.

Said by the user: both transports, a toggle to switch, works away from home.
Assumed: phone usually on mobile data; PC at home behind a normal router;
the relay server stays as introducer and fallback; nothing that works today
may break.

## The two transports

### A. Direct tunnel (KCP over UDP)

A drop-in replacement for the TCP relay pipe: it carries the *whole* existing
PCLink connection (TLS + JSON frames), so files, notifications, input and video
all benefit and no higher layer changes.

- **Finding each other.** Each side asks the server's UDP reflector (new,
  `relay-pipe.js`, UDP port 47901) for its public address, then sends its
  candidates (public IPv4, IPv6 addresses, LAN addresses) to the other side
  over the connection that already exists (relay pipe), as a `p2p.offer` /
  `p2p.answer` op.
- **Punching.** Both sides send small probe packets to every candidate of the
  other for up to 3 s; the first pair that gets a reply both ways wins. IPv6 is
  tried in parallel (often needs no punching at all).
- **Reliable stream.** KCP (fast retransmit, no exponential back-off,
  `nodelay` mode, 10 ms interval) carries an ordered byte stream. Every
  datagram is tagged with a random 64-bit session id; anything else is
  ignored. TLS on top still authenticates the PC (pinned certificate) and
  encrypts everything.
- **Fallback, in order:** direct UDP → UDP bounced through the server (same
  KCP, no TCP stalls, same 0.3 s round trip) → today's TCP pipe → HTTPS relay.
- **Switch-over.** The phone keeps the working relay connection until the
  tunnel's TLS handshake succeeds, then moves to it (the same path as a normal
  reconnect today); if the tunnel dies, it falls back the same way.
- **Keep-alive.** A packet every 15 s keeps router mappings open.

Pieces:
- PC (Rust): `p2p/stun.rs` (reflector client), `p2p/punch.rs` (candidate
  probing), `p2p/kcp.rs` (KCP via the `kcp` crate, exposed as
  `AsyncRead + AsyncWrite`, handed to `server::handle_relayed`).
- Phone (Kotlin): `P2p.kt`. The same steps, with a vendored KCP port (about
  600 lines, MIT). It is bridged to a local port the way `Relay.openPipe` already
  is, so `Link.open(LOCAL_HOST, port)` stays unchanged.
- Server: UDP reflector + UDP bounce in `relay-pipe.js` (rooms as today).

### B. WebRTC (live view only)

What Chrome Remote Desktop uses. Only the live screen moves to it; everything
else stays on the normal connection.

- **Video.** The PC's existing graphics-card H.264 frames go out as a WebRTC
  video track (`webrtc-rs`, `TrackLocalStaticSample`, no re-encode). WebRTC
  adds pacing, NACK resends and congestion feedback. The phone decodes with
  `org.webrtc` (hardware decoder) into a texture we place exactly like today's
  TextureView, so zoom, pan, the phone-drawn pointer and the keyboard
  behaviour stay the same.
- **Input.** A data channel `input-fast` (unordered, no retransmits) carries
  pointer moves; `input` (reliable, ordered) carries clicks, keys, scroll.
  Same JSON as today's `screen.pointer` / `input` ops.
- **Bandwidth.** WebRTC's estimate (transport-cc / REMB) sets the
  encoder's bitrate every second, from 2 to 20 Mbps, instead of a fixed 12 Mbps.
  The PC can't use the browser's encoder hooks, so it reads the estimate and
  calls the encoder's bitrate setter.
- **Signalling.** The SDP offer/answer and ICE candidates go over the existing
  connection (`rtc.offer`, `rtc.answer`, `rtc.candidate` ops). STUN is the
  server's reflector. TURN is `coturn` on the server (UDP 3478, credentials
  minted per session by the PC agent over the existing connection, so no
  secret lives in the app).
- **Fallback.** If ICE doesn't connect within 5 s, the live view uses today's
  video-over-connection path.

Pieces:
- PC: `rtc.rs` (webrtc-rs peer, track, data channels, bitrate loop).
- Phone: `RtcView.kt` (peer connection, renderer to the panel's texture,
  data channels). Dependency: the prebuilt WebRTC Android library (adds about
  10 MB to the APK).
- Server: coturn, logged and firewalled like other services.

## The toggle

Settings → "Connection for the live screen":
- **Direct tunnel** (default): A, for everything.
- **WebRTC**: A for everything else, B for the live screen.
- **Server only**: today's behaviour (for comparison and troubleshooting).

The live view's top row shows the path in use: "direct", "via server (UDP)",
"via server". This lets the user compare the transports, and shows when their
network blocks direct links.

## Order of work

1. Server: UDP reflector + bounce. Check it from the PC with a test client.
2. PC + phone: tunnel (A) behind the toggle, with fallback. Test on mobile data.
3. Pacing check over the tunnel: the in-flight limit and allowance from build 43
   may be loosened now that the round trip is short.
4. Server: coturn. PC + phone: WebRTC live view (B).
5. Toggle UI and path label; compare both on the phone and keep the better
   one as the default.

## Error handling

- Every step has a timeout and falls back; failures are logged on the PC
  (`agent.log`) with the stage (`stun`, `punch`, `kcp`, `tls`, `ice`).
- A tunnel or ICE drop mid-session triggers today's reconnect, not a crash.
- Anything unexpected from the network is dropped by session-id check before
  parsing.

## Testing

- Rust unit tests: KCP stream over a lossy in-memory channel (10% loss,
  reordering) delivers bytes intact; candidate pairing; reflector parsing.
- Local end-to-end: PC agent ↔ a test phone client over loopback UDP with
  injected loss.
- Real: phone on mobile data with the PC at home, measuring tap round trip and
  fps from the PC log under each toggle setting.

## Not in scope

- Replacing the TLS layer, or moving file transfer off the tunnel.
- Changing audio streaming.
- Multiple phones viewing at once.

## Risks

- Some mobile carriers' address sharing (symmetric NAT) blocks punching. Then
  the session runs bounced through the server over UDP: smoother than today,
  not faster. IPv6 often avoids this.
- `webrtc-rs` maturity: if it misbehaves with our H.264, it falls back to
  today's video path; the tunnel still helps.
- APK size grows about 10 MB with WebRTC.
