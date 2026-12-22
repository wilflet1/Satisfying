//! Remote desktop: H.264 viewport streaming, JPEG snapshots and pointer
//! input normalized to the entire selected monitor.

use crate::input::Action;
use crate::platform::{self, InputCmd};
use anyhow::{anyhow, Result};
use base64::Engine;
use serde_json::{json, Value};

fn select_monitor<'a>(mons: &'a [platform::Monitor], args: &Value) -> Result<&'a platform::Monitor> {
    let i = args["monitor"].as_u64().unwrap_or(0) as usize;
    mons.get(i)
        .or_else(|| mons.first())
        .ok_or_else(|| anyhow!("no monitors"))
}

pub(crate) fn monitor(args: &Value) -> Result<platform::Monitor> {
    select_monitor(&platform::monitors(), args).cloned()
}

/// `{monitor, max_w, quality}` -> `{jpeg (base64), w, h, t, monitors}`.
/// Several can run at once (the phone pipelines requests); `t` orders them.
pub fn frame(args: &Value) -> Result<Value> {
    let t = crate::util::now_millis();
    let m = monitor(args)?;
    let max_w = args["max_w"].as_u64().unwrap_or(1280).clamp(320, 3840) as i32;
    // Optional crop {x, y, w, h} (0..1 of the monitor): the phone's home-screen
    // widget shows just the part the user was zoomed into, at full sharpness.
    let (cx, cy, cw, ch) = frame_crop(args, m.width, m.height);
    let (dw, dh) = if cw > max_w { (max_w, ((ch as i64 * max_w as i64 / cw as i64) as i32).max(1)) } else { (cw, ch) };
    let bgra = platform::capture_bgra(m.x + cx, m.y + cy, cw, ch, dw, dh)?;
    let q = args["quality"].as_u64().unwrap_or(50).clamp(20, 95) as u8;
    let mut jpeg = Vec::with_capacity(256 * 1024);
    jpeg_encoder::Encoder::new(&mut jpeg, q).encode(&bgra, dw as u16, dh as u16, jpeg_encoder::ColorType::Bgra)?;
    Ok(json!({
        "jpeg": base64::engine::general_purpose::STANDARD.encode(jpeg),
        "w": dw,
        "h": dh,
        "t": t,
        "monitors": platform::monitors().len(),
    }))
}

/// The pixel rectangle of `frame`'s optional crop; the whole monitor when absent or invalid.
fn frame_crop(args: &Value, mw: i32, mh: i32) -> (i32, i32, i32, i32) {
    let get = |k: &str| args[k].as_f64().filter(|v| v.is_finite());
    let (Some(x), Some(y), Some(w), Some(h)) = (get("x"), get("y"), get("w"), get("h")) else {
        return (0, 0, mw, mh);
    };
    let x = x.clamp(0.0, 1.0);
    let y = y.clamp(0.0, 1.0);
    let w = w.clamp(0.0, 1.0 - x);
    let h = h.clamp(0.0, 1.0 - y);
    let px = |f: f64, total: i32| (f * total as f64).round() as i32;
    let (cw, ch) = (px(w, mw), px(h, mh));
    if cw < 16 || ch < 16 {
        return (0, 0, mw, mh);
    }
    (px(x, mw).min(mw - cw), px(y, mh).min(mh - ch), cw, ch)
}

#[cfg(test)]
mod frame_crop_tests {
    use super::frame_crop;
    use serde_json::json;

    #[test]
    fn whole_monitor_without_crop() {
        assert_eq!(frame_crop(&json!({}), 2560, 1440), (0, 0, 2560, 1440));
    }

    #[test]
    fn crop_maps_to_pixels_and_stays_inside() {
        assert_eq!(frame_crop(&json!({"x": 0.5, "y": 0.25, "w": 0.25, "h": 0.5}), 2560, 1440), (1280, 360, 640, 720));
        assert_eq!(frame_crop(&json!({"x": 0.9, "y": 0.9, "w": 0.5, "h": 0.5}), 2560, 1440), (2304, 1296, 256, 144));
    }

    #[test]
    fn tiny_crop_falls_back_to_whole() {
        assert_eq!(frame_crop(&json!({"x": 0.5, "y": 0.5, "w": 0.001, "h": 0.001}), 2560, 1440), (0, 0, 2560, 1440));
    }
}

/// `{monitor, x, y (0..1), action: move|click|right|double|down|up|scroll, dy, hold}`.
pub fn pointer(args: &Value) -> Result<Action> {
    pointer_on(&monitor(args)?, args)
}

fn pointer_on(m: &platform::Monitor, args: &Value) -> Result<Action> {
    let f = |k: &str| args[k].as_f64().unwrap_or(0.5).clamp(0.0, 1.0);
    let x = m.x + (f("x") * (m.width - 1) as f64).round() as i32;
    let y = m.y + (f("y") * (m.height - 1) as f64).round() as i32;
    let click = |button: &str, double| Some(InputCmd::Click { button: button.into(), double });
    let left = |down| Some(InputCmd::Button { button: "left".into(), down });
    let cmd = match args["action"].as_str().unwrap_or("move") {
        "move" => None,
        "click" => click("left", false),
        "double" => click("left", true),
        "right" => click("right", false),
        "down" => left(true),
        "up" => left(false),
        "scroll" => Some(InputCmd::Scroll { dx: 0, dy: args["dy"].as_i64().unwrap_or(0) as i32 }),
        other => return Err(anyhow!("unknown pointer action {other}")),
    };
    // `hold`: the phone keeps saying the button is down, so it may time out.
    Ok(Action::At { x, y, cmd, expires: args["hold"].as_bool().unwrap_or(false) })
}

#[cfg(test)]
mod pointer_tests {
    use super::*;

    #[test]
    fn maps_to_the_monitor() {
        let m = platform::Monitor { index: 1, primary: false, x: -1920, y: 100, width: 1920, height: 1080 };
        let args = json!({"x": 1.0, "y": 0.0, "action": "down", "hold": true});
        let Ok(Action::At { x, y, cmd, expires }) = pointer_on(&m, &args) else { panic!() };
        assert_eq!((x, y, expires), (-1, 100, true));
        assert!(matches!(cmd, Some(InputCmd::Button { down: true, .. })));
        assert!(pointer_on(&m, &json!({"action": "fly"})).is_err());
    }
}

// ---------------------------------------------------------------- video

use openh264::encoder::{BitRate, Complexity, Encoder, EncoderConfig, FrameRate, FrameType, IntraFramePeriod, UsageType};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

/// Frames sent but not yet acked. The relay round trip is ~0.3 s, so 3 capped
/// the stream near 10 fps; 12 allows 30 fps up to ~0.4 s and still slows
/// down when the link truly can't keep up.
const MAX_IN_FLIGHT: u64 = 12;
/// How much queueing delay the pacing tolerates before holding frames back.
/// Covers a big frame's own transfer time and mobile jitter; more than this
/// means frames are piling up.
const QUEUE_ALLOWANCE: Duration = Duration::from_millis(200);

/// Pixel edges relative to the full monitor. Only the encoder output needs
/// even dimensions, so an odd-sized monitor still includes its last pixel.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Crop {
    left: i32,
    top: i32,
    w: i32,
    h: i32,
}

impl Crop {
    fn full(m: &platform::Monitor) -> Self {
        Self { left: 0, top: 0, w: m.width, h: m.height }
    }

    fn parse(m: &platform::Monitor, args: &Value) -> Result<Self> {
        let axis = |pos: &str, size: &str, pixels: i32| -> Result<(i32, i32)> {
            let start = args[pos].as_f64().ok_or_else(|| anyhow!("missing {pos}"))?;
            let len = args[size].as_f64().ok_or_else(|| anyhow!("missing {size}"))?;
            // Android subtracts Float edges, so tolerate rounding at the far edge.
            if !(0.0..1.0).contains(&start) || len <= 0.0 || start + len > 1.000001 {
                return Err(anyhow!("invalid viewport {pos}/{size}"));
            }
            let lo = (start * pixels as f64).round() as i32;
            let hi = ((start + len).min(1.0) * pixels as f64).round() as i32;
            Ok((lo, hi - lo))
        };
        let (left, w) = axis("x", "w", m.width)?;
        let (top, h) = axis("y", "h", m.height)?;
        Ok(Self { left, top, w, h })
    }

    fn output(self, max_w: i32) -> Result<(i32, i32)> {
        // OpenH264 accepts up to 3840x2160 in either orientation.
        let (limit_w, limit_h) = if self.w >= self.h { (3840, 2160) } else { (2160, 3840) };
        let w = self.w.min(max_w).min(limit_w) & !1;
        if w < 16 || self.h < 16 {
            return Err(anyhow!("viewport too small for H.264"));
        }
        let scale = (w as f64 / self.w as f64).min(limit_h as f64 / self.h as f64);
        let even = |n: i32| ((n as f64 * scale + 1.0) as i32).min(n) & !1;
        let size = (even(self.w), even(self.h));
        if size.0 < 16 || size.1 < 16 {
            return Err(anyhow!("viewport too narrow for H.264"));
        }
        Ok(size)
    }

    fn rect(self, m: &platform::Monitor) -> Value {
        json!({
            "x": self.left as f64 / m.width as f64, "y": self.top as f64 / m.height as f64,
            "w": self.w as f64 / m.width as f64, "h": self.h as f64 / m.height as f64,
        })
    }
}

#[derive(Clone, Copy)]
struct Viewport {
    revision: u64,
    crop: Crop,
    size: (i32, i32),
}

/// One reader owns the controls. The worker snapshots the latest viewport
/// once per capture, so later requests cannot relabel a frame in progress.
struct Video {
    id: Option<u64>,
    monitor: platform::Monitor,
    max_w: i32,
    viewport: Mutex<Viewport>,
    stop: AtomicBool,
    acked: AtomicU64,
    sent: AtomicU64,
    keyframe: AtomicBool,
    /// Frames sent and not yet acked: (seq, when sent), oldest first.
    unacked: Mutex<VecDeque<(u64, Instant)>>,
    /// Lowest recent round trip: the link's own delay without any queue.
    base_rtt: Mutex<(Duration, Instant)>,
}

impl Video {
    fn new(monitor: platform::Monitor, args: &Value) -> Result<Self> {
        let id = args
            .get("stream_id")
            .map(|v| v.as_u64().filter(|&id| id > 0).ok_or_else(|| anyhow!("invalid stream_id")))
            .transpose()?;
        let max_w = args["max_w"].as_u64().unwrap_or(1600).clamp(320, 3840) as i32;
        let crop = Crop::full(&monitor);
        let viewport = Viewport { revision: 0, crop, size: crop.output(max_w)? };
        Ok(Self {
            id,
            monitor,
            max_w,
            viewport: Mutex::new(viewport),
            stop: AtomicBool::new(false),
            acked: AtomicU64::new(0),
            sent: AtomicU64::new(0),
            keyframe: AtomicBool::new(false),
            unacked: Mutex::new(VecDeque::new()),
            base_rtt: Mutex::new((Duration::from_secs(5), Instant::now())),
        })
    }

    fn on_sent(&self, seq: u64) {
        self.sent.store(seq, Ordering::Relaxed);
        self.unacked.lock().unwrap().push_back((seq, Instant::now()));
    }

    fn on_ack(&self, seq: u64) {
        self.acked.fetch_max(seq, Ordering::Relaxed);
        let mut q = self.unacked.lock().unwrap();
        while let Some(&(s, at)) = q.front() {
            if s > seq {
                break;
            }
            q.pop_front();
            if s == seq {
                let rtt = at.elapsed();
                let mut b = self.base_rtt.lock().unwrap();
                // Forget the minimum after 10 s, so a route change is noticed.
                if rtt < b.0 || b.1.elapsed() > Duration::from_secs(10) {
                    *b = (rtt, Instant::now());
                }
            }
        }
    }

    /// Pacing like a congestion controller: send while the oldest unacked
    /// frame is no later than the link's own round trip plus a little. Once
    /// frames start waiting in a queue somewhere, hold back, so the next one
    /// sent is the newest picture instead of adding delay. The frame cap only
    /// guards against a stuck link.
    fn can_send(&self) -> bool {
        let unacked = self.sent.load(Ordering::Relaxed).saturating_sub(self.acked.load(Ordering::Relaxed));
        if unacked == 0 {
            return true;
        }
        if unacked >= MAX_IN_FLIGHT {
            return false;
        }
        let oldest = match self.unacked.lock().unwrap().front() {
            Some(&(_, at)) => at.elapsed(),
            None => return true,
        };
        let base = self.base_rtt.lock().unwrap().0;
        oldest <= base + QUEUE_ALLOWANCE.max(base / 2) || oldest > Duration::from_secs(3)
    }

    fn matches(&self, args: &Value) -> bool {
        match self.id {
            Some(id) => args["stream_id"].as_u64() == Some(id),
            None => args.get("stream_id").is_none(),
        }
    }

    fn set_viewport(&self, args: &Value) -> Result<()> {
        let revision = args["revision"].as_u64().ok_or_else(|| anyhow!("missing revision"))?;
        let mut current = self.viewport.lock().unwrap();
        if revision > current.revision {
            let crop = Crop::parse(&self.monitor, args)?;
            *current = Viewport { revision, crop, size: crop.output(self.max_w)? };
        }
        Ok(())
    }

    fn start_reply(&self, count: usize) -> Value {
        let (w, h) = self.viewport.lock().unwrap().size;
        json!({
            "stream_id": self.id, "roi_supported": true,
            "monitor": self.monitor.index, "monitors": count,
            "source_w": self.monitor.width, "source_h": self.monitor.height,
            "w": w, "h": h,
        })
    }

    fn frame_event(&self, view: Viewport, seq: u64, keyframe: bool, data: &[u8]) -> Value {
        json!({
            "stream_id": self.id, "revision": view.revision, "rect": view.crop.rect(&self.monitor),
            "seq": seq, "w": view.size.0, "h": view.size.1, "keyframe": keyframe,
            "cursor": platform::cursor_pos().and_then(|(x, y)| {
                let m = &self.monitor;
                let (fx, fy) = ((x - m.x) as f64 / m.width as f64, (y - m.y) as f64 / m.height as f64);
                ((0.0..=1.0).contains(&fx) && (0.0..=1.0).contains(&fy)).then(|| json!([fx, fy]))
            }),
            "data": base64::engine::general_purpose::STANDARD.encode(data),
        })
    }
}

#[derive(Default)]
pub(crate) struct VideoStream(Option<Arc<Video>>);

impl Drop for VideoStream {
    fn drop(&mut self) {
        self.stop();
    }
}

impl VideoStream {
    fn stop(&mut self) {
        if let Some(v) = self.0.take() {
            v.stop.store(true, Ordering::Relaxed);
        }
    }

    pub fn control(&mut self, op: &str, args: &Value) -> Result<Value> {
        let Some(v) = self.0.as_ref().filter(|v| v.matches(args)) else {
            return Ok(json!({}));
        };
        match op {
            "screen.viewport" => v.set_viewport(args)?,
            "screen.stop" => self.stop(),
            "screen.ack" => {
                if let Some(seq) = args["seq"].as_u64().filter(|&s| s <= v.sent.load(Ordering::Relaxed)) {
                    v.on_ack(seq);
                }
            }
            "screen.key" => v.keyframe.store(true, Ordering::Relaxed),
            _ => return Err(anyhow!("unknown video control {op}")),
        }
        Ok(json!({}))
    }

    pub fn start(&mut self, link: Arc<crate::link::Link>, args: &Value) -> Result<Value> {
        let monitors = platform::monitors();
        let m = select_monitor(&monitors, args)?;
        let video = Arc::new(Video::new(m.clone(), args)?);
        let reply = video.start_reply(monitors.len());
        let fps = args["fps"].as_f64().unwrap_or(30.0).clamp(5.0, 60.0);
        let bitrate = args["bitrate"].as_u64().unwrap_or(4_000_000).clamp(300_000, 20_000_000) as u32;
        let config = EncoderConfig::new()
            .bitrate(BitRate::from_bps(bitrate))
            .max_frame_rate(FrameRate::from_hz(fps as f32))
            .usage_type(UsageType::ScreenContentRealTime)
            // Speed over squeezing the last bits: frames were taking ~100 ms on one core.
            .complexity(Complexity::Low)
            .num_threads(4)
            .intra_frame_period(IntraFramePeriod::from_num_frames((fps * 4.0) as u32))
            .skip_frames(true);
        let enc = VideoEncoder::new(config)?;
        let rt = tokio::runtime::Handle::current();
        self.stop();
        let worker = video.clone();
        std::thread::Builder::new().name("pclink-video".into()).spawn(move || {
            let period = Duration::from_secs_f64(1.0 / fps);
            #[cfg(windows)]
            {
                let m = &worker.monitor;
                match platform::gpu::GpuVideo::new(m.x, m.y, m.width, m.height, fps as u32, bitrate) {
                    Ok(gpu) => {
                        tracing::info!("video: on the graphics card ({})", gpu.name);
                        match run_video_gpu(&worker, &link, &rt, gpu, period) {
                            Ok(()) => return,
                            Err(e) => tracing::warn!("video: graphics card failed, using the CPU: {e:#}"),
                        }
                    }
                    Err(e) => tracing::warn!("video: no graphics card path, using the CPU: {e:#}"),
                }
            }
            run_video(&worker, &link, rt, enc, period);
        })?;
        self.0 = Some(video);
        Ok(reply)
    }
}

struct VideoEncoder {
    encoder: Encoder,
    // None also means the decoder needs to resynchronize after a dropped frame.
    last_crop: Option<Crop>,
}

impl VideoEncoder {
    fn new(config: EncoderConfig) -> Result<Self> {
        let encoder = Encoder::with_api_config(openh264::OpenH264API::from_source(), config)?;
        Ok(Self { encoder, last_crop: None })
    }

    fn encode(&mut self, view: Viewport, bgra: &[u8], request_key: bool) -> Result<Option<(Vec<u8>, bool)>> {
        let (dw, dh) = view.size;
        let yuv = openh264::formats::YUVBuffer::from_rgb_source(openh264::formats::BgraSliceU8::new(
            bgra,
            (dw as usize, dh as usize),
        ));
        // OpenH264 reconfigures on size changes. A pan can change the crop
        // without changing dimensions, and still needs an independent frame.
        let need_key = request_key || self.last_crop != Some(view.crop);
        if need_key {
            self.last_crop = None;
            self.encoder.force_intra_frame();
        }
        let frame = self.encoder.encode(&yuv)?;
        let keyframe = matches!(frame.frame_type(), FrameType::IDR | FrameType::I);
        let data = frame.to_vec();
        if data.is_empty() || (need_key && !keyframe) {
            return Ok(None); // A skipped frame leaves a pending key request intact.
        }
        // Reserve room for the JSON envelope and kind byte after base64 expansion.
        if data.len().div_ceil(3) * 4 + 1024 > crate::proto::MAX_FRAME {
            self.last_crop = None;
            return Ok(None);
        }
        self.last_crop = Some(view.crop);
        Ok(Some((data, keyframe)))
    }
}

fn run_video(v: &Video, link: &crate::link::Link, rt: tokio::runtime::Handle, mut enc: VideoEncoder, period: Duration) {
    // Capture and encode overlap: one thread grabs the next frame while this
    // one compresses the last, so a frame costs max(capture, encode), not both.
    let m = v.monitor.clone();
    let sent = std::sync::atomic::AtomicU64::new(0);
    let quit = AtomicBool::new(false);
    let waits = std::sync::atomic::AtomicU32::new(0);
    let cap_ns = AtomicU64::new(0);
    let (tx, rx) = std::sync::mpsc::sync_channel::<(Viewport, Vec<u8>)>(1);
    std::thread::scope(|s| {
        s.spawn(|| {
            let mut next = Instant::now();
            while !quit.load(Ordering::Relaxed) && !v.stop.load(Ordering::Relaxed) && !link.is_closed() {
                std::thread::sleep(next.saturating_duration_since(Instant::now()));
                next = Instant::now() + period;
                if !v.can_send() {
                    waits.fetch_add(1, Ordering::Relaxed);
                    continue;
                }
                let view = *v.viewport.lock().unwrap();
                let c = view.crop;
                let (dw, dh) = view.size;
                let t0 = Instant::now();
                match platform::capture_bgra(m.x + c.left, m.y + c.top, c.w, c.h, dw, dh) {
                    Ok(bgra) => {
                        cap_ns.fetch_add(t0.elapsed().as_nanos() as u64, Ordering::Relaxed);
                        if tx.send((view, bgra)).is_err() {
                            break;
                        }
                    }
                    Err(e) => {
                        tracing::debug!("video capture: {e:#}");
                        std::thread::sleep(Duration::from_millis(200));
                    }
                }
            }
        });

        let mut seq = 0u64;
        // Measured frame rate and where the time goes, logged every 5 s.
        let (mut stat_from, mut stat_frames, mut stat_enc) = (Instant::now(), 0u32, Duration::ZERO);
        loop {
            if stat_from.elapsed() >= Duration::from_secs(5) {
                let n = stat_frames.max(1) as u64;
                tracing::info!(
                    "video: {:.1} fps, capture {} ms, encode {} ms, {} waits for acks",
                    stat_frames as f64 / stat_from.elapsed().as_secs_f64(),
                    cap_ns.swap(0, Ordering::Relaxed) / n / 1_000_000,
                    (stat_enc / stat_frames.max(1)).as_millis(),
                    waits.swap(0, Ordering::Relaxed)
                );
                (stat_from, stat_frames, stat_enc) = (Instant::now(), 0, Duration::ZERO);
            }
            let (view, bgra) = match rx.recv_timeout(Duration::from_millis(500)) {
                Ok(f) => f,
                Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                    if v.stop.load(Ordering::Relaxed) || link.is_closed() {
                        break;
                    }
                    continue;
                }
                Err(_) => break,
            };
            let t1 = Instant::now();
            let encoded = enc.encode(view, &bgra, v.keyframe.swap(false, Ordering::Relaxed));
            stat_enc += t1.elapsed();
            stat_frames += 1;
            let (data, keyframe) = match encoded {
                Ok(Some(frame)) => frame,
                Ok(None) => continue,
                Err(e) => {
                    tracing::warn!("video encode: {e}");
                    break;
                }
            };
            if v.stop.load(Ordering::Relaxed) || link.is_closed() {
                break;
            }
            seq += 1;
            let ev = v.frame_event(view, seq, keyframe, &data);
            v.on_sent(seq);
            sent.store(seq, Ordering::Relaxed);
            if rt.block_on(link.event("screen.video", ev)).is_err() {
                break;
            }
        }
        quit.store(true, Ordering::Relaxed);
        drop(rx);
    });
}

/// The graphics-card pipeline: grab, scale and encode on the GPU, one thread.
/// Returns Err only for failures before anything was sent, so the caller can
/// fall back to the CPU path.
#[cfg(windows)]
fn run_video_gpu(
    v: &Video,
    link: &crate::link::Link,
    rt: &tokio::runtime::Handle,
    mut gpu: platform::gpu::GpuVideo<Viewport>,
    period: Duration,
) -> Result<()> {
    let mut seq = 0u64;
    let mut next = Instant::now();
    let (mut stat_from, mut stat_frames, mut stat_work, mut stat_waits) = (Instant::now(), 0u32, Duration::ZERO, 0u32);
    loop {
        if stat_from.elapsed() >= Duration::from_secs(5) {
            tracing::info!(
                "video: {:.1} fps (gpu), {} ms per frame, {} waits for acks",
                stat_frames as f64 / stat_from.elapsed().as_secs_f64(),
                (stat_work / stat_frames.max(1)).as_millis(),
                stat_waits
            );
            (stat_from, stat_frames, stat_work, stat_waits) = (Instant::now(), 0, Duration::ZERO, 0);
        }
        std::thread::sleep(next.saturating_duration_since(Instant::now()));
        if v.stop.load(Ordering::Relaxed) || link.is_closed() {
            return Ok(());
        }
        next = Instant::now() + period;
        if !v.can_send() {
            stat_waits += 1;
            continue;
        }
        let view = *v.viewport.lock().unwrap();
        let c = view.crop;
        let key = v.keyframe.swap(false, Ordering::Relaxed);
        let t0 = Instant::now();
        let frames = match gpu.frame((c.left, c.top, c.w, c.h), view.size, key, view) {
            Ok(f) => f,
            Err(e) if seq == 0 => return Err(e),
            Err(e) => {
                // Mid-stream: ask for a fresh start rather than dropping to the CPU.
                tracing::warn!("video (gpu): {e:#}");
                v.keyframe.store(true, Ordering::Relaxed);
                std::thread::sleep(Duration::from_millis(100));
                continue;
            }
        };
        stat_work += t0.elapsed();
        for (view, data, keyframe) in frames {
            if data.len().div_ceil(3) * 4 + 1024 > crate::proto::MAX_FRAME {
                v.keyframe.store(true, Ordering::Relaxed);
                continue;
            }
            if v.stop.load(Ordering::Relaxed) || link.is_closed() {
                return Ok(());
            }
            seq += 1;
            stat_frames += 1;
            let ev = v.frame_event(view, seq, keyframe, &data);
            v.on_sent(seq);
            if rt.block_on(link.event("screen.video", ev)).is_err() {
                return Ok(());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn display() -> platform::Monitor {
        platform::Monitor { index: 1, primary: false, x: -3840, y: -100, width: 3840, height: 2160 }
    }

    #[test]
    fn monitor_selection_and_start_reply() {
        let primary = platform::Monitor { index: 0, primary: true, x: 0, y: 0, ..display() };
        let monitors = [primary, display()];
        let args = json!({"monitor": 1, "stream_id": 42, "max_w": 1920});
        let m = select_monitor(&monitors, &args).unwrap();
        let video = Video::new(m.clone(), &args).unwrap();
        assert_eq!(
            video.start_reply(monitors.len()),
            json!({
                "monitor": 1, "monitors": 2, "stream_id": 42, "roi_supported": true,
                "source_w": 3840, "source_h": 2160, "w": 1920, "h": 1080
            })
        );
        assert!(select_monitor(&monitors[..1], &args).unwrap().primary);
        assert!(select_monitor(&[], &args).is_err());
    }

    #[test]
    fn crop_is_native_and_frame_keeps_its_captured_revision() {
        let v = Arc::new(Video::new(display(), &json!({"stream_id": 7, "max_w": 1920})).unwrap());
        let mut stream = VideoStream(Some(v.clone()));
        let request = json!({"stream_id": 7, "revision": 2, "x": 0.5, "y": 0.5, "w": 0.5, "h": 0.5});
        assert_eq!(stream.control("screen.viewport", &request).unwrap(), json!({}));
        let view = *v.viewport.lock().unwrap();
        assert_eq!(view.size, (1920, 1080));
        assert_eq!(view.crop, Crop { left: 1920, top: 1080, w: 1920, h: 1080 });
        assert_eq!((v.monitor.x + view.crop.left, v.monitor.y + view.crop.top), (-1920, 980));
        let mut reset = json!({"stream_id": 7, "revision": 1, "x": 0, "y": 0, "w": 1, "h": 1});
        for revision in [1, 2, 3] {
            reset["revision"] = json!(revision);
            stream.control("screen.viewport", &reset).unwrap();
            let current = *v.viewport.lock().unwrap();
            assert_eq!(current.crop, if revision < 3 { view.crop } else { Crop::full(&v.monitor) });
        }
        let mut ev = v.frame_event(view, 5, true, &[1, 2, 3]);
        // The pointer position is the real one: present, but not compared.
        assert!(ev.as_object_mut().unwrap().remove("cursor").is_some());
        assert_eq!(
            ev,
            json!({
                "stream_id": 7, "revision": 2, "seq": 5, "keyframe": true, "data": "AQID",
                "w": 1920, "h": 1080, "rect": {"x": 0.5, "y": 0.5, "w": 0.5, "h": 0.5}
            })
        );
    }

    #[test]
    fn pacing_holds_back_only_when_frames_queue() {
        let v = Video::new(display(), &json!({"stream_id": 7, "max_w": 1920})).unwrap();
        assert!(v.can_send());
        // A first round trip of ~0 sets the base; a fresh frame may go.
        v.on_sent(1);
        v.on_ack(1);
        v.on_sent(2);
        assert!(v.can_send(), "a frame younger than base + allowance does not block");
        std::thread::sleep(QUEUE_ALLOWANCE + Duration::from_millis(30));
        assert!(!v.can_send(), "an old unacked frame means a queue: hold back");
        v.on_ack(2);
        assert!(v.can_send());
        assert!(v.unacked.lock().unwrap().is_empty());
    }

    #[test]
    fn odd_edges_and_float_roundoff_report_actual_pixels() {
        let m = platform::Monitor { width: 1921, height: 1081, ..display() };
        let args = json!({"x": 0.75, "y": 0.5, "w": 0.25000003, "h": 0.5});
        let c = Crop::parse(&m, &args).unwrap();
        assert_eq!(c, Crop { left: 1441, top: 541, w: 480, h: 540 });
        assert_eq!(c.output(1920).unwrap(), (480, 540));
        assert_eq!(Crop::parse(&m, &c.rect(&m)).unwrap(), c);
        assert_eq!(Crop::full(&m).rect(&m), json!({"x": 0.0, "y": 0.0, "w": 1.0, "h": 1.0}));
        assert_eq!(Crop::full(&m).output(1281).unwrap(), (1280, 720));
    }

    #[test]
    fn portrait_and_landscape_crops_fit_encoder_without_upscaling() {
        for (w, h, max_w, expected) in [
            (4320, 7680, 3840, (2160, 3840)),
            (5120, 2880, 1920, (1920, 1080)),
            (1920, 1080, 3840, (1920, 1080)),
            (900, 1600, 640, (640, 1138)),
            (3840, 3840, 3840, (2160, 2160)),
        ] {
            let crop = Crop { left: 0, top: 0, w, h };
            assert_eq!(crop.output(max_w).unwrap(), expected);
        }
    }

    #[test]
    fn bad_viewports_leave_last_valid_state_intact() {
        let v = Video::new(display(), &json!({"stream_id": 8})).unwrap();
        for (field, value) in [
            ("x", json!(-0.1)),
            ("y", json!(1)),
            ("w", json!(0)),
            ("h", json!(0.0001)),
            ("w", json!(0.81)),
            ("revision", json!(-1)),
            ("x", Value::Null),
        ] {
            let mut args = json!({"revision": 1, "x": 0.2, "y": 0, "w": 0.8, "h": 1});
            args[field] = value;
            assert!(v.set_viewport(&args).is_err(), "{args}");
            assert_eq!(v.viewport.lock().unwrap().revision, 0);
        }
    }

    #[test]
    fn stale_controls_cannot_touch_replacement_or_another_link() {
        let args = json!({"stream_id": 91, "seq": 3});
        let v = Arc::new(Video::new(display(), &args).unwrap());
        let mut stream = VideoStream(Some(v.clone()));
        let other = Arc::new(Video::new(display(), &args).unwrap());
        let other_link = VideoStream(Some(other.clone()));
        v.sent.store(3, Ordering::Relaxed);
        for stale in [json!({"stream_id": 90, "seq": 3}), json!({"seq": 3})] {
            for op in ["screen.ack", "screen.key", "screen.stop", "screen.viewport"] {
                stream.control(op, &stale).unwrap();
            }
        }
        stream.control("screen.ack", &json!({"stream_id": 91, "seq": 999})).unwrap();
        assert_eq!(v.acked.load(Ordering::Relaxed), 0);
        assert!(!v.keyframe.load(Ordering::Relaxed));
        assert!(!v.stop.load(Ordering::Relaxed));
        stream.control("screen.ack", &args).unwrap();
        stream.control("screen.key", &args).unwrap();
        stream.control("screen.stop", &args).unwrap();
        assert_eq!(v.acked.load(Ordering::Relaxed), 3);
        assert!(v.keyframe.load(Ordering::Relaxed));
        assert!(v.stop.load(Ordering::Relaxed));
        assert!(!other.stop.load(Ordering::Relaxed));
        drop(other_link);
        assert!(other.stop.load(Ordering::Relaxed));
    }

    #[test]
    fn legacy_stream_accepts_only_untagged_controls() {
        let video = Arc::new(Video::new(display(), &json!({})).unwrap());
        let mut stream = VideoStream(Some(video.clone()));
        stream.control("screen.stop", &json!({"stream_id": 0})).unwrap();
        assert!(!video.stop.load(Ordering::Relaxed));
        stream.control("screen.stop", &json!({})).unwrap();
        assert!(video.stop.load(Ordering::Relaxed));
    }

    #[test]
    fn encodes_a_frame_quickly() {
        let (w, h) = (1600u16, 900u16);
        let bgra: Vec<u8> = (0..w as usize * h as usize * 4).map(|i| ((i / 7) ^ (i / 3001)) as u8).collect();
        let t = std::time::Instant::now();
        let mut jpeg = Vec::new();
        jpeg_encoder::Encoder::new(&mut jpeg, 50).encode(&bgra, w, h, jpeg_encoder::ColorType::Bgra).unwrap();
        eprintln!("1600x900 JPEG: {} KB in {:?}", jpeg.len() / 1024, t.elapsed());
        assert!(jpeg.starts_with(&[0xFF, 0xD8]));
    }

    #[test]
    fn pan_resize_and_resync_produce_independent_h264_frames() {
        let config = EncoderConfig::new().usage_type(UsageType::ScreenContentRealTime).skip_frames(false);
        let mut encoder = VideoEncoder::new(config).unwrap();
        let initial = Crop { left: 0, top: 0, w: 640, h: 360 };
        let pan = Crop { left: 128, ..initial };
        let zoom = Crop { w: 320, h: 180, ..pan };
        for (revision, crop) in [initial, pan, zoom, zoom].into_iter().enumerate() {
            let size = crop.output(640).unwrap();
            let view = Viewport { revision: revision as u64, crop, size };
            let bgra = vec![128; (size.0 * size.1 * 4) as usize];
            let (bytes, keyframe) = encoder.encode(view, &bgra, revision == 3).unwrap().unwrap();
            assert!(keyframe);
            // Verify an Annex B IDR slice as well as the encoder's frame type.
            assert!(bytes.windows(4).any(|b| b[..3] == [0, 0, 1] && b[3] & 0x1f == 5));
        }
    }

    #[test]
    fn encodes_h264() {
        use openh264::encoder::{Encoder, EncoderConfig, UsageType};
        let (w, h) = (1600usize, 900usize);
        let bgra: Vec<u8> = (0..w * h * 4).map(|i| ((i / 7) ^ (i / 3001)) as u8).collect();
        let cfg = EncoderConfig::new().usage_type(UsageType::ScreenContentRealTime);
        let mut enc = Encoder::with_api_config(openh264::OpenH264API::from_source(), cfg).unwrap();
        let t = std::time::Instant::now();
        let yuv = openh264::formats::YUVBuffer::from_rgb_source(openh264::formats::BgraSliceU8::new(&bgra, (w, h)));
        let first = enc.encode(&yuv).unwrap().to_vec();
        let second = enc.encode(&yuv).unwrap().to_vec();
        eprintln!("H.264 1600x900: key {} KB, next {} B, {:?} for both", first.len() / 1024, second.len(), t.elapsed());
        // Annex B with SPS (type 7) up front, so the phone's decoder can start.
        assert_eq!(&first[..4], &[0, 0, 0, 1]);
        assert_eq!(first[4] & 0x1F, 7);
    }
}
