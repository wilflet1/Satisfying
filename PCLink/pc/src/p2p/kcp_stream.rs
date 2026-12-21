//! A reliable byte stream over one UDP socket, using KCP: fast resends and no
//! exponential back-off, so a lost packet costs milliseconds, not a stall.
//!
//! `spawn` starts a driver task that owns the KCP state and the socket, and
//! returns the other end of an in-memory duplex: an ordinary
//! `AsyncRead + AsyncWrite` the TLS layer runs on, exactly like the relay pipe.

use super::wire::{self, Kind};
use std::collections::VecDeque;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt, DuplexStream};
use tokio::net::UdpSocket;
use tokio::time::Instant;

/// Nothing heard for this long: the tunnel is dead (the reader sees EOF).
pub const SILENCE: Duration = Duration::from_secs(10);
/// Well inside [`SILENCE`], so an idle tunnel (and the routers' mappings) stay up.
const KEEPALIVE: Duration = Duration::from_secs(3);
const TICK: Duration = Duration::from_millis(10);
const MTU: usize = 1200;
const WINDOW: u16 = 1024;

/// KCP's datagram sink: collects whole datagrams (with our header) for the driver to send.
struct Out {
    sid: u64,
    queue: Arc<Mutex<VecDeque<Vec<u8>>>>,
}

impl std::io::Write for Out {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.queue.lock().unwrap().push_back(wire::encode(self.sid, Kind::Kcp, buf));
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Starts the tunnel on `sock` (already punched through to `peer`) and
/// returns its byte stream.
pub fn spawn(sock: Arc<UdpSocket>, peer: SocketAddr, sid: u64) -> DuplexStream {
    let (ours, theirs) = tokio::io::duplex(256 * 1024);
    tokio::spawn(drive(sock, peer, sid, theirs));
    ours
}

fn new_kcp(sid: u64, queue: Arc<Mutex<VecDeque<Vec<u8>>>>) -> kcp::Kcp<Out> {
    let mut k = kcp::Kcp::new_stream(sid as u32, Out { sid, queue });
    k.set_nodelay(true, 10, 2, true);
    k.set_wndsize(WINDOW, WINDOW);
    let _ = k.set_mtu(MTU - 9);
    k
}

async fn drive(sock: Arc<UdpSocket>, mut peer: SocketAddr, sid: u64, mut app: DuplexStream) {
    let queue = Arc::new(Mutex::new(VecDeque::new()));
    let mut k = new_kcp(sid, queue.clone());
    let start = Instant::now();
    let now_ms = || start.elapsed().as_millis() as u32;
    let mut last_heard = Instant::now();
    let mut last_sent = Instant::now();
    let mut tick = tokio::time::interval(TICK);
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut net = vec![0u8; 2048];
    let mut out = vec![0u8; 64 * 1024];
    let mut app_open = true;
    loop {
        // Only take more from the app while KCP isn't backed up.
        let room = app_open && k.wait_snd() < 2 * WINDOW as usize;
        tokio::select! {
            r = sock.recv_from(&mut net) => {
                let Ok((n, from)) = r else { continue };
                let Some((s, kind, payload)) = wire::decode(&net[..n]) else { continue };
                if s != sid {
                    continue; // not ours: dropped unread
                }
                last_heard = Instant::now();
                peer = from; // follow NAT rebinding
                match kind {
                    Kind::Kcp => {
                        let _ = k.input(payload);
                    }
                    Kind::Probe => {
                        let _ = sock.send_to(&wire::encode(sid, Kind::ProbeAck, b""), peer).await;
                    }
                    Kind::ProbeAck | Kind::KeepAlive => {}
                }
            }
            r = app.read(&mut out), if room => {
                match r {
                    Ok(0) | Err(_) => app_open = false,
                    Ok(n) => { let _ = k.send(&out[..n]); }
                }
            }
            _ = tick.tick() => {}
        }
        let _ = k.update(now_ms());
        // Deliver whatever arrived in order.
        loop {
            match k.recv(&mut out) {
                Ok(n) if n > 0 => {
                    if app.write_all(&out[..n]).await.is_err() {
                        return;
                    }
                }
                _ => break,
            }
        }
        let pending: Vec<Vec<u8>> = queue.lock().unwrap().drain(..).collect();
        if !pending.is_empty() {
            last_sent = Instant::now();
        }
        for d in pending {
            let _ = sock.send_to(&d, peer).await;
        }
        if last_sent.elapsed() >= KEEPALIVE {
            last_sent = Instant::now();
            let _ = sock.send_to(&wire::encode(sid, Kind::KeepAlive, b""), peer).await;
        }
        if last_heard.elapsed() >= SILENCE {
            tracing::info!("[p2p] tunnel {sid:016x}: nothing heard for {}s, closing", SILENCE.as_secs());
            return; // dropping `app` gives the reader EOF
        }
        if !app_open && k.wait_snd() == 0 {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::{Rng, SeedableRng};

    async fn sock() -> Arc<UdpSocket> {
        Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap())
    }

    /// Forwards between `a` and `b`, dropping `loss` of datagrams and
    /// holding one back now and then (reordering).
    async fn lossy_forwarder(a: SocketAddr, b: SocketAddr, loss: f64) -> SocketAddr {
        let f = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let addr = f.local_addr().unwrap();
        tokio::spawn(async move {
            let mut rng = rand::rngs::StdRng::seed_from_u64(7);
            let mut held: Option<(Vec<u8>, SocketAddr)> = None;
            let mut buf = vec![0u8; 2048];
            loop {
                let (n, from) = f.recv_from(&mut buf).await.unwrap();
                let to = if from == a { b } else { a };
                if rng.gen::<f64>() < loss {
                    continue;
                }
                if held.is_none() && rng.gen::<f64>() < 0.05 {
                    held = Some((buf[..n].to_vec(), to));
                    continue;
                }
                f.send_to(&buf[..n], to).await.unwrap();
                if let Some((d, t)) = held.take() {
                    f.send_to(&d, t).await.unwrap();
                }
            }
        });
        addr
    }

    #[tokio::test]
    async fn kcp_stream_survives_loss() {
        let (sa, sb) = (sock().await, sock().await);
        let f = lossy_forwarder(sa.local_addr().unwrap(), sb.local_addr().unwrap(), 0.05).await;
        let mut a = spawn(sa, f, 42);
        let mut b = spawn(sb, f, 42);
        let mut rng = rand::rngs::StdRng::seed_from_u64(1);
        let data: Vec<u8> = (0..300_000).map(|_| rng.gen()).collect();
        let sent = data.clone();
        tokio::spawn(async move { a.write_all(&sent).await.unwrap(); tokio::time::sleep(Duration::from_secs(30)).await; drop(a) });
        let mut got = vec![0u8; data.len()];
        tokio::time::timeout(Duration::from_secs(5), b.read_exact(&mut got)).await.expect("in 5 s").unwrap();
        assert!(got == data, "bytes differ");
    }

    #[tokio::test]
    async fn unknown_sid_is_dropped() {
        let (sa, attacker) = (sock().await, sock().await);
        let peer = attacker.local_addr().unwrap();
        let mut a = spawn(sa.clone(), peer, 42);
        let target = sa.local_addr().unwrap();
        // Forged sid whose low 32 bits match the KCP conversation (KCP alone
        // would accept these), probes that would be answered, and junk.
        let fq = Arc::new(Mutex::new(VecDeque::new()));
        let mut forger = new_kcp(42 + (1 << 32), fq.clone());
        forger.send(b"forged").unwrap();
        forger.update(0).unwrap();
        forger.flush().unwrap();
        for i in 0..1000u32 {
            let d = wire::encode(42 + (1 << 32), Kind::Kcp, &i.to_be_bytes());
            attacker.send_to(&d, target).await.unwrap();
            attacker.send_to(&wire::encode(43, Kind::Probe, b""), target).await.unwrap();
            attacker.send_to(&[0xff; 3], target).await.unwrap();
        }
        let forged: Vec<Vec<u8>> = fq.lock().unwrap().drain(..).collect();
        assert!(!forged.is_empty());
        for d in forged {
            attacker.send_to(&d, target).await.unwrap();
        }
        let mut b = [0u8; 16];
        assert!(tokio::time::timeout(Duration::from_millis(300), a.read(&mut b)).await.is_err(), "nothing readable");
        let mut r = [0u8; 64];
        assert!(
            tokio::time::timeout(Duration::from_millis(200), attacker.recv_from(&mut r)).await.is_err(),
            "no reply to forged datagrams"
        );
    }

    #[tokio::test(start_paused = true)]
    async fn tunnel_dies_on_silence() {
        let (sa, gone) = (sock().await, sock().await);
        let mut a = spawn(sa, gone.local_addr().unwrap(), 42);
        drop(gone);
        let t = Instant::now();
        let mut b = [0u8; 8];
        let n = a.read(&mut b).await.unwrap();
        assert_eq!(n, 0, "EOF");
        let waited = t.elapsed();
        assert!(waited >= SILENCE && waited < SILENCE + Duration::from_secs(1), "{waited:?}");
    }

    #[tokio::test(start_paused = true)]
    async fn idle_tunnel_stays_up() {
        let (sa, sb) = (sock().await, sock().await);
        let (pa, pb) = (sa.local_addr().unwrap(), sb.local_addr().unwrap());
        let mut a = spawn(sa, pb, 42);
        let mut b = spawn(sb, pa, 42);
        // Nothing to say for half a minute: keep-alives must hold it open.
        tokio::time::sleep(Duration::from_secs(30)).await;
        a.write_all(b"still here").await.unwrap();
        let mut got = [0u8; 10];
        tokio::time::timeout(Duration::from_secs(2), b.read_exact(&mut got)).await.expect("in time").expect("tunnel open");
        assert_eq!(&got, b"still here");
    }

    /// The phone's KCP port is checked against these bytes (Task 6).
    #[test]
    fn writes_interop_fixture() {
        let queue = Arc::new(Mutex::new(VecDeque::new()));
        let mut k = new_kcp(0x0123_4567_89ab_cdef, queue.clone());
        k.send(b"hello").unwrap();
        k.update(0).unwrap();
        k.flush().unwrap();
        let d = queue.lock().unwrap().pop_front().expect("a datagram");
        let (sid, kind, payload) = wire::decode(&d).unwrap();
        assert_eq!((sid, kind), (0x0123_4567_89ab_cdef, Kind::Kcp));
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures");
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join("kcp-hello.bin"), payload).unwrap();
    }
}
