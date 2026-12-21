# TURN for the WebRTC live screen

coturn on the relay server, UDP 3478 plus relay ports 49160–49200.

- Config: `turnserver.conf` here → `/etc/turnserver.conf`, plus a final
  `static-auth-secret=` line made from `/etc/pclink-turn.key` at deploy time.
- Secret: `/etc/pclink-turn.key` (root:pclinkpipe, 0640), 32 random bytes in
  hex. Never printed or copied off the server.
- Logins: the pipe relay's `PCLINK-PIPE 1 TURN <room>` verb (only for a PC
  waiting in its room) returns `{username, credential, ttl}` valid 12 h.
  `relay/pipe/turn-test.js` checks it.
