# PCLink protocol (version 1)

## Transport

- The PC listens on **TCP 47810** with TLS (1.2/1.3). Its certificate is self-signed and
  long-lived; the phone pins its SHA-256 fingerprint (lowercase hex of the DER).
- The PC broadcasts a **UDP beacon** to `255.255.255.255:47811` every 3 s:
  `{"pclink":1,"id":"<pc id>","name":"DESKTOP","port":47810,"fp":"<fingerprint>"}`.
- Pairing QR codes encode `pclink://pair?h=<ip,ip>&p=<port>&fp=<fingerprint>&c=<code>&n=<name>&id=<pc id>`.

## Frames

```
u32 big-endian length (of everything after it) | u8 kind | payload
kind 0: UTF-8 JSON object with a "t" field
kind 1: u32 big-endian transfer id | raw file bytes (≤ 64 KiB per frame)
```
Frames larger than 4 MiB are rejected.

## Handshake

The phone's first frame is one of:
- `{"t":"pair","code":"ABCD2345","device_id":"<uuid>","device_name":"Pixel 9"}`
  → `{"t":"paired","token":"<64 hex>","pc_id":…,"pc_name":…,"mac":…,"version":…,"features":[…]}`
- `{"t":"hello","device_id":"<uuid>","token":"<token>","device_name":"Pixel 9"}`
  → `{"t":"welcome", …same fields minus token}`

Failure: `{"t":"error","error":"…"}` and the PC closes the connection.

## Messages

| Type | Fields | Meaning |
|---|---|---|
| `req` | `id`, `op`, `args` | request; ids are per-sender |
| `res` | `id`, `ok`, `data` or `error` | response |
| `ev` | `ev`, `data` | event, no response |
| `xfer_end` | `xfer`, `ok`, `size`, `name`, `error` | sender finished a transfer |
| `ping` / `pong` | | keepalive; the phone pings every 20 s, either side drops a link silent for 70 s |

### Transfers

Whoever **receives** data allocates the transfer id and registers it before data can
arrive: the PC uses odd ids, the phone even ids.
- Download: `req fs.read {path, offset, xfer}` → `res {name, size}`; the other side streams
  kind-1 frames for `xfer`, then `xfer_end`.
- Upload: `req fs.write {dir|null, name, size, kind}` → `res {xfer}`; the requester streams
  the data and `xfer_end`, then `req xfer.status {xfer}` → `res {path}`.

### Phone → PC requests
`status`, `fs.roots`, `fs.list {path}`, `fs.read`, `fs.write`, `xfer.status`,
`clip.get`, `clip.set {text}`, `open_url {url}`, `open_inbox`,
`input {kind: move|click|button|scroll|text|key|keydown|keyup|hold|release, …}` (see Input), `media {cmd}`,
`sys {cmd: lock|sleep|hibernate|shutdown|restart|signout|display_off}`,
`actions.list`, `actions.run {name, wait}`, `speaker.set {on}`, `notify {title, text}`,
`tasks.list`, `tasks.get {id, since}`, `tasks.start {prompt, resume, ask}`, `tasks.stop {id}`,
`tasks.answer {id, approval, option}` (answers a task's pending permission from the chat).

### PC → phone requests
`status`, `battery`, `fs.list {path|null}`, `fs.read`, `fs.write`, `xfer.status`,
`clip.get`, `clip.set {text}`, `notify {title, text, channel, url}`,
`ask {title, question, detail, options[], timeout_ms, channel, task?, approval?}` → `{answer|null}`,
`find_phone`, `open_url {url}`, `sms.latest_code` → `{code, from}`,
`media.latest {screenshots_only}` → `{path, taken}`, `notif.reply {key, text}`,
`notif.dismiss {key}`, `audio.start {key, rate, channels, frame_ms}` → `{port}`, `audio.stop`.

### Events
Phone → PC: `battery`, `status`, `notif.posted {key, package, app, title, text, time, can_reply, silent}`,
`notif.removed {key}`, `clip.changed {text}`, `speaker.stopped`.
PC → phone: `clip.changed {text}`, `action.done {job, name, code, ok, secs, output}`,
`task.event {id, status, event}`, `ask.cancel {task, approval}` (answered elsewhere; drop that question),
`input.state`, `input.released` (see Input).

## PC screen

The phone controls one H.264 stream per connection. Requests on that connection
take effect in arrival order. Use a fresh positive integer `stream_id` for each
start, including monitor swaps and reconnects. A successful start replaces the
old stream. Closing the link stops capture.

| Direction | Message | Fields and result |
|---|---|---|
| Phone → PC | request `screen.start` | `{stream_id, monitor, max_w, fps, bitrate}` → `{stream_id, monitor, monitors, source_w, source_h, w, h, roi_supported:true}` |
| Phone → PC | request `screen.viewport` | `{stream_id, revision, x, y, w, h}` → `{}` |
| PC → phone | event `screen.video` | `{stream_id, revision, rect:{x,y,w,h}, seq, w, h, keyframe, data}` |
| Phone → PC | event `screen.ack` | `{stream_id, seq}` acknowledges through this sequence |
| Phone → PC | event `screen.key` | `{stream_id}` requests a fresh keyframe |
| Phone → PC | request `screen.stop` | `{stream_id}` → `{}` |
| Phone → PC | request `screen.pointer` | `{monitor, x, y, action, dy?}` → `{}` |
| Phone → PC | request `screen.frame` | Independent JPEG snapshot, `{monitor, max_w, quality}` → `{jpeg, w, h, t, monitors}` |

Monitor indices start at 0 (primary). Each start enumerates displays again.
If the requested index is unavailable the PC returns the actual index 0.
Use that index for subsequent pointer requests. `monitors` is the display count.
`source_w,source_h` give the entire monitor size in physical pixels. The start
reply's `w,h` describe the initial full-monitor video. The PC accepts `max_w`
from 320 to 3840 pixels, `fps` from 5 to 60, and `bitrate` in bits per second
from 300000 to 20000000, clamping to those ranges.

Revision 0 covers the entire monitor. Send increasing integer revisions from 1.
The viewport is a normalized top-left origin and positive extent within [0,1]
on each axis. `{x:0,y:0,w:1,h:1}` restores the full monitor. The phone includes
any desired overscan. The PC rounds the edges to monitor pixels and uses the
latest accepted revision at capture time. Older or duplicate revisions have no
effect. Invalid or unencodable rectangles return a request error and leave the
previous viewport intact.

Frame `rect` reports the actual normalized capture rectangle. Place each frame
using its own rectangle, since older captures can arrive after a viewport reply.
Frame `w,h` are encoded pixel dimensions and can change during a stream. Width
is the smaller of the crop width and negotiated maximum, rounded down to even.
Height follows the crop aspect ratio with even rounding. Neither dimension is
upscaled. The encoder also limits the long and short sides to 3840 and 2160
pixels respectively, scaling both together when needed.

`data` is one base64 H.264 Annex B access unit. The first frame and the first
frame after a crop change are keyframes, including pans at unchanged dimensions.
`keyframe` is a boolean. `seq` starts at 1 and continues across revisions.
Acknowledge received frames promptly, including discarded frames for the current
stream. The PC allows three outstanding frames. Request a keyframe after losing
decoder state. Ignore events for old streams. The PC ignores stale controls and
replies `{}` to stale stop and viewport requests.

Pointer `x,y` always span the full monitor from 0 to 1, independent of the crop.
Actions are `move`, `click`, `double`, `right`, `down`, `up`, and `scroll` (with `dy`).
With `hold:true` the phone promises to repeat that the button is down (see Input).

For older PCs, absent `roi_supported` means the phone should zoom locally,
assume a full frame and use `w,h` when source dimensions are absent. Older
phones can omit `stream_id` at start and on subsequent controls. Such streams
return a null ID and only accept untagged controls.

## Input

The PC does `input`, `media` and `screen.pointer` requests in arrival order.

- `key {key, modifiers[]}` is a whole keypress. Modifiers that are already held
  stay held.
- `keydown {key}` / `keyup {key}` press and let go of one key (`ctrl`, `alt`,
  `shift`, `win`, `left`, `f5`, `c`…). Another `keydown` of a held key is
  auto-repeat. Only for PCs whose hello reply lists the feature `input.hold`;
  with older ones the phone sends `key` instead.
- `hold {keys[], pointer}` lists everything the phone still holds, once a second
  while there is anything. The PC lets go of what isn't listed. If a listed key
  isn't down any more it sends the event `input.released {}`, and the phone
  lets go of everything it shows as held.
- `release {}` lets go of everything.

Nothing stays down: the PC lets go of a phone's keys (and of a mouse button
pressed with `hold:true`) 4 s after the phone last mentioned them, and of
everything at `screen.stop`, `rtc.stop`, when the connection closes and when the
agent exits. A release that Windows ignored is done again once it listens.

When Windows would ignore the input the PC sends `input.state {ok:false, reason,
window, process, text}`, again every 3 s of trying, and `{ok:true}` when it works
again. `reason` is `elevated` (the window in front, or under the pointer, runs
with more rights than the agent), `secure` (lock screen or administrator
prompt) or `failed`. `text` is the message for the user. The PC also checks when
a screen stream starts.

**Over WebRTC** the same requests go as `{op, args}` on the `input` data channel.
Every request has a number `args.n`, increasing across the channel and the link.
If the `rtc.offer` reply has `input_ack:true` the PC answers each with `{"ack":n}`
on the channel. When a number stays unanswered for 1.5 s, or the channel closes,
the phone sends the unanswered ones again over the link, with the same numbers,
and continues there. The PC skips a number that isn't higher than the last one it
did on that connection. Before using the channel the phone waits for the answer
to a `ping` request, so nothing overtakes what it sent over the link.

## Speaker stream

UDP from the PC to the port returned by `audio.start`. Each packet:
`u64 big-endian sequence | AES-256-GCM ciphertext | 16-byte tag`, nonce = 4 zero bytes
followed by the sequence number, no AAD. The plaintext is interleaved little-endian
16-bit PCM at the announced rate and channel count, `frame_ms` long (5 ms by default).
The key is random per session and sent only over the TLS link.
