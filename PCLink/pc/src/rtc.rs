//! The live screen over WebRTC (the phone's "WebRTC" setting): H.264 from the
//! graphics card as an RTP video track, with loss-driven bitrate, and the
//! phone's taps and keys over data channels. ICE uses the relay server for
//! STUN and, when no direct path exists, its TURN relay.
//!
//! Signalling rides the normal link: `rtc.offer {sdp, monitor, fps, max_w}`
//! -> `{sdp, w, h, monitors}` (no trickle: both sides gather first), and
//! `rtc.stop`. The phone's pointer position comes back as `{"cursor":[x,y]}`
//! messages on the "input" channel, since the video has no cursor in it.

use crate::agent::Agent;
use crate::link::Link;
use anyhow::{anyhow, Context, Result};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use webrtc::api::interceptor_registry::register_default_interceptors;
use webrtc::api::media_engine::{MediaEngine, MIME_TYPE_H264};
use webrtc::api::APIBuilder;
use webrtc::data_channel::data_channel_message::DataChannelMessage;
use webrtc::data_channel::RTCDataChannel;
use webrtc::ice_transport::ice_server::RTCIceServer;
use webrtc::interceptor::registry::Registry;
use webrtc::media::Sample;
use webrtc::peer_connection::configuration::RTCConfiguration;
use webrtc::peer_connection::peer_connection_state::RTCPeerConnectionState;
use webrtc::peer_connection::sdp::session_description::RTCSessionDescription;
use webrtc::peer_connection::RTCPeerConnection;
use webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecCapability;
use webrtc::track::track_local::track_local_static_sample::TrackLocalStaticSample;
use webrtc::track::track_local::TrackLocal;

pub const MIN_BPS: u32 = 2_000_000;
pub const MAX_BPS: u32 = 20_000_000;

/// One step of the rate control, run once a second from the phone's
/// receiver reports: back off on loss, creep up when clean.
pub fn next_bitrate(cur: u32, loss: f64) -> u32 {
    let next = if loss > 0.05 {
        cur as f64 * 0.85
    } else if loss < 0.02 {
        cur as f64 * 1.05
    } else {
        cur as f64
    };
    (next as u32).clamp(MIN_BPS, MAX_BPS)
}

/// The phone's H.264 entry to answer with: `(payload type, fmtp line)`,
/// packetization-mode 1 only, High profiles first (the graphics card's
/// stream is Main/High), then whatever else is offered.
pub fn pick_h264(offer: &str) -> Option<(u8, String)> {
    let h264: Vec<u8> = offer
        .lines()
        .filter_map(|l| l.trim().strip_prefix("a=rtpmap:"))
        .filter_map(|l| l.split_once(' '))
        .filter(|(_, codec)| codec.to_ascii_uppercase().starts_with("H264/"))
        .filter_map(|(pt, _)| pt.parse().ok())
        .collect();
    let mut found: Vec<(u8, String)> = offer
        .lines()
        .filter_map(|l| l.trim().strip_prefix("a=fmtp:"))
        .filter_map(|l| l.split_once(' '))
        .filter_map(|(pt, f)| Some((pt.parse::<u8>().ok()?, f.trim().to_string())))
        .filter(|(pt, f)| h264.contains(pt) && f.contains("packetization-mode=1"))
        .collect();
    let profile = |f: &str| f.split("profile-level-id=").nth(1).map(|p| p[..2.min(p.len())].to_ascii_lowercase());
    // Stable sort: High (64) first, then Main (4d), then the rest in offer order.
    found.sort_by_key(|(_, f)| match profile(f).as_deref() {
        Some("64") => 0,
        Some("4d") => 1,
        _ => 2,
    });
    found.into_iter().next()
}

/// What to capture and how.
#[derive(Clone, Copy, Debug)]
pub struct Source {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
    pub fps: u32,
    /// Encoded size.
    pub out: (i32, i32),
    pub bitrate: u32,
}

impl Source {
    pub fn new(m: &crate::platform::Monitor, fps: u32, max_w: i32, bitrate: u32) -> Self {
        let scale = (max_w as f64 / m.width as f64).min(1.0);
        let out = (((m.width as f64 * scale) as i32) & !1, ((m.height as f64 * scale) as i32) & !1);
        Source { x: m.x, y: m.y, w: m.width, h: m.height, fps: fps.clamp(5, 60), out, bitrate: bitrate.clamp(MIN_BPS, MAX_BPS) }
    }
}

/// Handles a message from the phone's data channels: `{op, args}`. Input is
/// numbered (`args.n`) and each number acknowledged, so the phone can tell a
/// dead channel from a quiet one.
pub type OnInput = Arc<dyn Fn(&str, &Value) + Send + Sync>;

/// A running WebRTC screen session.
pub struct Session {
    pub pc: Arc<RTCPeerConnection>,
    stop: Arc<AtomicBool>,
}

impl Session {
    pub async fn close(&self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.pc.close().await;
    }
}

/// Answers the phone's offer and starts streaming `src` once connected.
pub async fn answer(offer: String, ice: Vec<RTCIceServer>, src: Source, on_input: OnInput) -> Result<(String, Session)> {
    // Answer with exactly the H.264 the phone offered (libwebrtc offers
    // Constrained High, which the library's own list lacks).
    let (pt, fmtp) = pick_h264(&offer).ok_or_else(|| anyhow!("the phone offered no H.264 video"))?;
    let feedback = [("goog-remb", ""), ("ccm", "fir"), ("nack", ""), ("nack", "pli")]
        .iter()
        .map(|(t, p)| webrtc::rtp_transceiver::RTCPFeedback { typ: t.to_string(), parameter: p.to_string() })
        .collect::<Vec<_>>();
    let capability = RTCRtpCodecCapability {
        mime_type: MIME_TYPE_H264.to_owned(),
        clock_rate: 90_000,
        channels: 0,
        sdp_fmtp_line: fmtp,
        rtcp_feedback: feedback,
    };
    let mut media = MediaEngine::default();
    media.register_codec(
        webrtc::rtp_transceiver::rtp_codec::RTCRtpCodecParameters { capability: capability.clone(), payload_type: pt, ..Default::default() },
        webrtc::rtp_transceiver::rtp_codec::RTPCodecType::Video,
    )?;
    let registry = register_default_interceptors(Registry::new(), &mut media)?;
    let api = APIBuilder::new().with_media_engine(media).with_interceptor_registry(registry).build();
    let pc = Arc::new(api.new_peer_connection(RTCConfiguration { ice_servers: ice, ..Default::default() }).await?);
    let stop = Arc::new(AtomicBool::new(false));

    let track = Arc::new(TrackLocalStaticSample::new(
        capability,
        "screen".to_owned(),
        "pclink".to_owned(),
    ));
    let sender = pc.add_track(Arc::clone(&track) as Arc<dyn TrackLocal + Send + Sync>).await?;

    // RTCP from the phone: keyframe requests and loss for the rate control.
    let want_key = Arc::new(AtomicBool::new(true));
    let bitrate = Arc::new(AtomicU32::new(src.bitrate));
    {
        let (want_key, bitrate, stop) = (want_key.clone(), bitrate.clone(), stop.clone());
        tokio::spawn(async move {
            let mut loss_sum = 0f64;
            let mut loss_n = 0u32;
            let mut last_step = Instant::now();
            while let Ok((packets, _)) = sender.read_rtcp().await {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                use webrtc::rtcp::payload_feedbacks::full_intra_request::FullIntraRequest;
                use webrtc::rtcp::payload_feedbacks::picture_loss_indication::PictureLossIndication;
                use webrtc::rtcp::receiver_report::ReceiverReport;
                for p in packets {
                    let any = p.as_any();
                    if any.is::<PictureLossIndication>() || any.is::<FullIntraRequest>() {
                        want_key.store(true, Ordering::SeqCst);
                    } else if let Some(rr) = any.downcast_ref::<ReceiverReport>() {
                        for r in &rr.reports {
                            loss_sum += r.fraction_lost as f64 / 256.0;
                            loss_n += 1;
                        }
                    }
                }
                if last_step.elapsed() >= Duration::from_secs(1) && loss_n > 0 {
                    let loss = loss_sum / loss_n as f64;
                    let next = next_bitrate(bitrate.load(Ordering::SeqCst), loss);
                    bitrate.store(next, Ordering::SeqCst);
                    (loss_sum, loss_n, last_step) = (0.0, 0, Instant::now());
                }
            }
        });
    }

    // Input from the phone; the "input" channel also carries the cursor back.
    let input_dc: Arc<Mutex<Option<Arc<RTCDataChannel>>>> = Arc::default();
    {
        let input_dc = input_dc.clone();
        pc.on_data_channel(Box::new(move |dc: Arc<RTCDataChannel>| {
            let on_input = on_input.clone();
            if dc.label() == "input" {
                *input_dc.lock().unwrap() = Some(dc.clone());
            }
            Box::pin(async move {
                let ack_dc = Arc::downgrade(&dc);
                dc.on_message(Box::new(move |msg: DataChannelMessage| {
                    let mut ack = None;
                    if let Ok(v) = serde_json::from_slice::<Value>(&msg.data) {
                        if let Some(op) = v["op"].as_str() {
                            on_input(op, &v["args"]);
                            ack = v["args"]["n"].as_u64();
                        }
                    }
                    let dc = ack_dc.clone();
                    Box::pin(async move {
                        if let (Some(n), Some(dc)) = (ack, dc.upgrade()) {
                            let _ = dc.send_text(json!({"ack": n}).to_string()).await;
                        }
                    })
                }));
            })
        }));
    }

    let connected = Arc::new(tokio::sync::Notify::new());
    {
        let (stop, connected) = (stop.clone(), connected.clone());
        pc.on_peer_connection_state_change(Box::new(move |s: RTCPeerConnectionState| {
            tracing::info!("[rtc] {s}");
            match s {
                RTCPeerConnectionState::Connected => connected.notify_one(),
                RTCPeerConnectionState::Failed | RTCPeerConnectionState::Closed | RTCPeerConnectionState::Disconnected => {
                    stop.store(true, Ordering::SeqCst)
                }
                _ => {}
            }
            Box::pin(async {})
        }));
    }

    pc.set_remote_description(RTCSessionDescription::offer(offer)?).await?;
    let answer = pc.create_answer(None).await?;
    let mut gathered = pc.gathering_complete_promise().await;
    pc.set_local_description(answer).await?;
    let _ = tokio::time::timeout(Duration::from_secs(5), gathered.recv()).await;
    let sdp = pc.local_description().await.ok_or_else(|| anyhow!("no local description"))?.sdp;

    // Video: capture + encode on a thread, samples written from a task.
    let (tx, mut rx) = tokio::sync::mpsc::channel::<(Vec<u8>, Duration)>(4);
    {
        let stop = stop.clone();
        tokio::spawn(async move {
            // Nothing to send until the phone is actually there.
            let _ = tokio::time::timeout(Duration::from_secs(15), connected.notified()).await;
            let thread_stop = stop.clone();
            std::thread::Builder::new()
                .name("pclink-rtc-video".into())
                .spawn(move || {
                    if let Err(e) = video_loop(src, tx, want_key, bitrate, thread_stop) {
                        tracing::warn!("[rtc] video: {e:#}");
                    }
                })
                .ok();
            while let Some((data, duration)) = rx.recv().await {
                if stop.load(Ordering::SeqCst) {
                    break;
                }
                let _ = track.write_sample(&Sample { data: data.into(), duration, ..Default::default() }).await;
            }
        });
    }

    // The pointer position, whenever it moves.
    {
        let (stop, input_dc) = (stop.clone(), input_dc.clone());
        tokio::spawn(async move {
            let mut last = None;
            while !stop.load(Ordering::SeqCst) {
                tokio::time::sleep(Duration::from_millis(33)).await;
                let now = crate::platform::cursor_pos().map(|(cx, cy)| {
                    ((cx - src.x) as f64 / src.w as f64, (cy - src.y) as f64 / src.h as f64)
                });
                if now == last {
                    continue;
                }
                let dc = input_dc.lock().unwrap().clone();
                let Some(dc) = dc else { continue };
                let msg = match now {
                    Some((fx, fy)) if (0.0..=1.0).contains(&fx) && (0.0..=1.0).contains(&fy) => json!({"cursor": [fx, fy]}),
                    _ => json!({"cursor": null}),
                };
                // Until the channel is open sends fail: keep trying, so the
                // phone gets the position even if the mouse never moves.
                if dc.send_text(msg.to_string()).await.is_ok() {
                    last = now;
                }
            }
        });
    }

    Ok((sdp, Session { pc, stop }))
}

#[cfg(windows)]
fn video_loop(
    src: Source,
    tx: tokio::sync::mpsc::Sender<(Vec<u8>, Duration)>,
    want_key: Arc<AtomicBool>,
    bitrate: Arc<AtomicU32>,
    stop: Arc<AtomicBool>,
) -> Result<()> {
    let mut g = crate::platform::gpu::GpuVideo::<u64>::new(src.x, src.y, src.w, src.h, src.fps, src.bitrate)?;
    tracing::info!("[rtc] video {}x{} at {} fps on the graphics card", src.out.0, src.out.1, src.fps);
    let period = Duration::from_secs_f64(1.0 / src.fps as f64);
    let mut rate = src.bitrate;
    let mut last_sent = Instant::now();
    let (mut sent, mut stat_at) = (0u32, Instant::now());
    let mut n = 0u64;
    while !stop.load(Ordering::SeqCst) {
        let t0 = Instant::now();
        let b = bitrate.load(Ordering::SeqCst);
        if b != rate {
            rate = b;
            g.set_bitrate(b);
        }
        let key = want_key.swap(false, Ordering::SeqCst);
        for (_, data, _) in g.frame((0, 0, src.w, src.h), src.out, key, n)? {
            // Real elapsed time, so the phone's jitter buffer sees true timing
            // even when a still screen sends nothing for a while.
            let d = last_sent.elapsed().max(Duration::from_millis(1));
            last_sent = Instant::now();
            if tx.blocking_send((data, d)).is_err() {
                return Ok(());
            }
            sent += 1;
        }
        n += 1;
        if stat_at.elapsed() >= Duration::from_secs(5) {
            tracing::info!("[rtc] video: {:.1} fps, {:.1} Mbps target", sent as f64 / stat_at.elapsed().as_secs_f64(), rate as f64 / 1e6);
            (sent, stat_at) = (0, Instant::now());
        }
        if let Some(rest) = period.checked_sub(t0.elapsed()) {
            std::thread::sleep(rest);
        }
    }
    Ok(())
}

#[cfg(not(windows))]
fn video_loop(
    _src: Source,
    _tx: tokio::sync::mpsc::Sender<(Vec<u8>, Duration)>,
    _want_key: Arc<AtomicBool>,
    _bitrate: Arc<AtomicU32>,
    _stop: Arc<AtomicBool>,
) -> Result<()> {
    Err(anyhow!("WebRTC screen needs Windows"))
}

/// Sessions by device: a new offer from a device replaces its old session.
fn sessions() -> &'static tokio::sync::Mutex<HashMap<String, Session>> {
    static S: std::sync::OnceLock<tokio::sync::Mutex<HashMap<String, Session>>> = std::sync::OnceLock::new();
    S.get_or_init(Default::default)
}

/// The `rtc.offer` op.
pub async fn offer(agent: Arc<Agent>, link: Arc<Link>, args: &Value) -> Result<Value> {
    let sdp = args["sdp"].as_str().context("missing sdp")?.to_string();
    let m = crate::screen::monitor(args)?;
    let src = Source::new(
        &m,
        args["fps"].as_u64().unwrap_or(30) as u32,
        args["max_w"].as_i64().unwrap_or(2560) as i32,
        args["bitrate"].as_u64().unwrap_or(12_000_000) as u32,
    );
    let ice = match crate::p2p::turn::op(agent.clone()).await {
        Ok(v) => vec![RTCIceServer {
            urls: v["urls"].as_array().map(|a| a.iter().filter_map(|u| u.as_str().map(String::from)).collect()).unwrap_or_default(),
            username: v["username"].as_str().unwrap_or("").into(),
            credential: v["credential"].as_str().unwrap_or("").into(),
        }],
        Err(e) => {
            tracing::info!("[rtc] no TURN login ({e:#}); direct paths only");
            vec![]
        }
    };
    let from = link.clone();
    let on_input: OnInput = Arc::new(move |op: &str, args: &Value| {
        if let Err(e) = crate::input::from_phone(&from, op, args) {
            tracing::debug!("[rtc] input {op}: {e:#}");
        }
    });
    let (answer_sdp, session) = answer(sdp, ice, src, on_input).await?;
    if link.is_closed() {
        // The phone reconnected meanwhile: leave its newer session alone.
        session.close().await;
        return Err(anyhow!("phone disconnected"));
    }
    let _ = crate::input::queue(&link, crate::input::Action::Probe);
    let device = link.device_id.clone();
    if let Some(old) = sessions().lock().await.insert(device.clone(), session) {
        old.close().await;
    }
    // The session ends with the link.
    let mut closed = link.close_signal();
    tokio::spawn(async move {
        while !*closed.borrow() {
            if closed.changed().await.is_err() {
                break;
            }
        }
        if let Some(s) = sessions().lock().await.remove(&device) {
            s.close().await;
        }
    });
    Ok(json!({"sdp": answer_sdp, "w": src.w, "h": src.h, "monitor": m.index, "monitors": crate::platform::monitors().len(), "input_ack": true}))
}

/// The `rtc.stop` op.
pub async fn stop(link: &Arc<Link>) -> Result<Value> {
    crate::input::release(link);
    if let Some(s) = sessions().lock().await.remove(&link.device_id) {
        s.close().await;
    }
    Ok(json!({}))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What an Android phone (libwebrtc) offers: VP8 first, then H.264
    /// Constrained Baseline and Constrained High.
    const PHONE_OFFER: &str = "v=0\r\nm=video 9 UDP/TLS/RTP/SAVPF 96 97 102 103 104 105 127\r\n\
a=rtpmap:96 VP8/90000\r\n\
a=rtpmap:102 H264/90000\r\n\
a=fmtp:102 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=42e01f\r\n\
a=rtpmap:104 H264/90000\r\n\
a=fmtp:104 level-asymmetry-allowed=1;packetization-mode=0;profile-level-id=640c1f\r\n\
a=rtpmap:127 H264/90000\r\n\
a=fmtp:127 level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f\r\n";

    #[test]
    fn picks_the_phones_high_profile_h264() {
        assert_eq!(pick_h264(PHONE_OFFER), Some((127, "level-asymmetry-allowed=1;packetization-mode=1;profile-level-id=640c1f".into())));
        // Only baseline offered: take it.
        let base = PHONE_OFFER.replace("a=fmtp:127", "a=fmtp:x");
        assert_eq!(pick_h264(&base).unwrap().0, 102);
        assert_eq!(pick_h264("v=0\r\na=rtpmap:96 VP8/90000\r\n"), None);
    }

    #[test]
    fn bitrate_loop_steps() {
        assert_eq!(next_bitrate(10_000_000, 0.10), 8_500_000);
        assert_eq!(next_bitrate(10_000_000, 0.01), 10_500_000);
        assert_eq!(next_bitrate(10_000_000, 0.03), 10_000_000);
        assert_eq!(next_bitrate(2_100_000, 0.5), MIN_BPS);
        assert_eq!(next_bitrate(19_500_000, 0.0), MAX_BPS);
    }

    /// Two peers in this process: the "phone" offers to receive video, the
    /// PC answers and streams the real screen. Needs the graphics card.
    #[tokio::test(flavor = "multi_thread")]
    #[ignore]
    async fn rtc_loopback_delivers_h264() {
        use webrtc::rtp_transceiver::rtp_codec::RTPCodecType;
        use webrtc::rtp_transceiver::rtp_transceiver_direction::RTCRtpTransceiverDirection;
        use webrtc::rtp_transceiver::RTCRtpTransceiverInit;
        let mut media = MediaEngine::default();
        media.register_default_codecs().unwrap();
        let registry = register_default_interceptors(Registry::new(), &mut media).unwrap();
        let api = APIBuilder::new().with_media_engine(media).with_interceptor_registry(registry).build();
        let phone = Arc::new(api.new_peer_connection(RTCConfiguration::default()).await.unwrap());
        phone
            .add_transceiver_from_kind(
                RTPCodecType::Video,
                Some(RTCRtpTransceiverInit { direction: RTCRtpTransceiverDirection::Recvonly, send_encodings: vec![] }),
            )
            .await
            .unwrap();
        let input = phone.create_data_channel("input", None).await.unwrap();
        let frames = Arc::new(AtomicU32::new(0));
        let cursor_msgs = Arc::new(AtomicU32::new(0));
        let acked = Arc::new(AtomicU32::new(0));
        {
            let cursor_msgs = cursor_msgs.clone();
            let acked = acked.clone();
            input.on_message(Box::new(move |m: DataChannelMessage| {
                match serde_json::from_slice::<Value>(&m.data).unwrap()["ack"].as_u64() {
                    Some(n) => acked.store(n as u32, Ordering::SeqCst),
                    None => drop(cursor_msgs.fetch_add(1, Ordering::SeqCst)),
                }
                Box::pin(async {})
            }));
        }
        {
            let frames = frames.clone();
            phone.on_track(Box::new(move |track, _, _| {
                let frames = frames.clone();
                Box::pin(async move {
                    while let Ok((pkt, _)) = track.read_rtp().await {
                        if pkt.header.marker {
                            frames.fetch_add(1, Ordering::SeqCst);
                        }
                    }
                })
            }));
        }
        let offer = phone.create_offer(None).await.unwrap();
        let mut gathered = phone.gathering_complete_promise().await;
        phone.set_local_description(offer).await.unwrap();
        let _ = gathered.recv().await;
        let offer_sdp = phone.local_description().await.unwrap().sdp;

        let m = crate::platform::monitors().into_iter().next().unwrap();
        let got_input = Arc::new(AtomicU32::new(0));
        let gi = got_input.clone();
        let on_input: OnInput = Arc::new(move |op: &str, _: &Value| {
            if op == "test" {
                gi.fetch_add(1, Ordering::SeqCst);
            }
        });
        let (answer_sdp, session) = answer(offer_sdp, vec![], Source::new(&m, 30, 1280, 4_000_000), on_input).await.unwrap();
        phone.set_remote_description(RTCSessionDescription::answer(answer_sdp).unwrap()).await.unwrap();

        let t = Instant::now();
        while frames.load(Ordering::SeqCst) < 10 && t.elapsed() < Duration::from_secs(15) {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let _ = input.send_text(json!({"op": "test", "args": {"n": 7}}).to_string()).await;
        tokio::time::sleep(Duration::from_millis(500)).await;
        println!("frames {}, cursor messages {}, inputs {}", frames.load(Ordering::SeqCst), cursor_msgs.load(Ordering::SeqCst), got_input.load(Ordering::SeqCst));
        assert!(frames.load(Ordering::SeqCst) >= 10, "ten frames arrive");
        assert_eq!(got_input.load(Ordering::SeqCst), 1, "input reaches the PC");
        assert_eq!(acked.load(Ordering::SeqCst), 7, "and is acknowledged");
        // (A hidden pointer, e.g. while typing, sends nothing, correctly.)
        if crate::platform::cursor_pos().is_some() {
            assert!(cursor_msgs.load(Ordering::SeqCst) >= 1, "the pointer position reaches the phone");
        }
        session.close().await;
        let _ = phone.close().await;
    }
}
