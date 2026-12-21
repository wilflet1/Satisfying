//! Finding a direct path: list this side's addresses, then fire probes at all
//! of the other side's until one answers both ways (which also opens both
//! routers). If none does, bind the session on the relay server's UDP bounce.

use super::wire::{self, Kind};
use anyhow::{anyhow, Result};
use serde::{Deserialize, Serialize};
use std::net::{IpAddr, SocketAddr};
use std::time::Duration;
use tokio::net::UdpSocket;
use tokio::time::Instant;

pub const PUNCH_TIMEOUT: Duration = Duration::from_secs(3);
const PROBE_EVERY: Duration = Duration::from_millis(100);

#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq)]
pub struct Candidates {
    pub addrs: Vec<SocketAddr>,
}

/// One UDP socket for both IPv4 and IPv6 (dual-stack), or IPv4 only if the
/// system has no IPv6.
pub fn bind_dual() -> Result<UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let s = match Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP)) {
        Ok(s) if s.set_only_v6(false).is_ok() && s.bind(&"[::]:0".parse::<SocketAddr>()?.into()).is_ok() => s,
        _ => {
            let s = Socket::new(Domain::IPV4, Type::DGRAM, Some(Protocol::UDP))?;
            s.bind(&"0.0.0.0:0".parse::<SocketAddr>()?.into())?;
            s
        }
    };
    s.set_nonblocking(true)?;
    Ok(UdpSocket::from_std(s.into())?)
}

/// The address to send to from `sock`: IPv4 as ::ffff:a.b.c.d on a dual socket.
pub fn dest(sock: &UdpSocket, a: SocketAddr) -> SocketAddr {
    match (sock.local_addr(), a) {
        (Ok(SocketAddr::V6(_)), SocketAddr::V4(v4)) => SocketAddr::new(IpAddr::V6(v4.ip().to_ipv6_mapped()), v4.port()),
        _ => a,
    }
}

/// The plain form of an address (::ffff:a.b.c.d back to a.b.c.d).
pub fn plain(a: SocketAddr) -> SocketAddr {
    match a {
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(IpAddr::V4(v4), v6.port()),
            None => a,
        },
        _ => a,
    }
}

/// This side's addresses: public IPv4 from the reflector, the LAN address,
/// and the primary global IPv6, all on `sock`'s port.
pub async fn gather(sock: &UdpSocket, reflector: SocketAddr) -> Candidates {
    let port = sock.local_addr().map(|a| a.port()).unwrap_or(0);
    let mut addrs = Vec::new();
    match super::stun::public_addr(sock, dest(sock, reflector)).await {
        Ok(a) => addrs.push(plain(a)),
        Err(e) => tracing::info!("[p2p] stun: {e:#}"),
    }
    for ip in crate::util::local_ipv4s() {
        addrs.push(SocketAddr::new(IpAddr::V4(ip), port));
    }
    if let Some(ip) = global_ipv6() {
        addrs.push(SocketAddr::new(IpAddr::V6(ip), port));
    }
    let mut seen = Vec::new();
    addrs.retain(|a| !seen.contains(a) && {
        seen.push(*a);
        true
    });
    Candidates { addrs }
}

/// Like `gather`, without asking a reflector (no relay server configured).
pub fn gather_local(sock: &UdpSocket) -> Candidates {
    let port = sock.local_addr().map(|a| a.port()).unwrap_or(0);
    let mut addrs: Vec<SocketAddr> = crate::util::local_ipv4s().into_iter().map(|ip| SocketAddr::new(IpAddr::V4(ip), port)).collect();
    if let Some(ip) = global_ipv6() {
        addrs.push(SocketAddr::new(IpAddr::V6(ip), port));
    }
    Candidates { addrs }
}

/// The address the system would use to reach the IPv6 internet, if any.
fn global_ipv6() -> Option<std::net::Ipv6Addr> {
    let s = std::net::UdpSocket::bind("[::]:0").ok()?;
    s.connect("[2001:4860:4860::8888]:9").ok()?;
    match s.local_addr().ok()? {
        SocketAddr::V6(a) if !a.ip().is_loopback() && (a.ip().segments()[0] & 0xe000) == 0x2000 => Some(*a.ip()),
        _ => None,
    }
}

/// Probes every candidate until one answers our probe and we've answered
/// one of theirs. Returns the working address (plain form).
pub async fn punch(sock: &UdpSocket, sid: u64, theirs: &Candidates, timeout: Duration) -> Result<SocketAddr> {
    let deadline = Instant::now() + timeout;
    let probe = wire::encode(sid, Kind::Probe, b"");
    let ack = wire::encode(sid, Kind::ProbeAck, b"");
    let mut acked_by: Option<SocketAddr> = None;
    let mut heard_probe = false;
    let mut next_probe = Instant::now();
    let mut buf = [0u8; 2048];
    while Instant::now() < deadline {
        if Instant::now() >= next_probe {
            next_probe = Instant::now() + PROBE_EVERY;
            for a in &theirs.addrs {
                let _ = sock.send_to(&probe, dest(sock, *a)).await;
            }
        }
        let wait = next_probe.min(deadline);
        let Ok(Ok((n, from))) = tokio::time::timeout_at(wait, sock.recv_from(&mut buf)).await else { continue };
        let Some((s, kind, _)) = wire::decode(&buf[..n]) else { continue };
        if s != sid {
            continue;
        }
        match kind {
            Kind::Probe => {
                heard_probe = true;
                let _ = sock.send_to(&ack, from).await;
            }
            Kind::ProbeAck => acked_by = Some(plain(from)),
            _ => {}
        }
        if let (Some(a), true) = (acked_by, heard_probe) {
            return Ok(a);
        }
    }
    Err(anyhow!("no direct path (tried {} addresses)", theirs.addrs.len()))
}

/// Binds this session on the relay server's UDP bounce; returns the address
/// to send the tunnel to (the server's).
pub async fn bounce(sock: &UdpSocket, reflector: SocketAddr, room: &str, sid: u64, role: &str) -> Result<SocketAddr> {
    let msg = format!("PCLINK-BIND 1 {room} {sid:016x} {role}");
    let to = dest(sock, reflector);
    let mut buf = [0u8; 128];
    for _ in 0..3 {
        sock.send_to(msg.as_bytes(), to).await?;
        let until = Instant::now() + Duration::from_millis(500);
        while let Ok(Ok((n, from))) = tokio::time::timeout_at(until, sock.recv_from(&mut buf)).await {
            if plain(from) != plain(reflector) {
                continue;
            }
            match &buf[..n] {
                b"BOUND" => return Ok(reflector),
                b"ERR room" => return Err(anyhow!("the relay server refused the session")),
                _ => {}
            }
        }
    }
    Err(anyhow!("no reply from the relay server's UDP bounce"))
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn v4() -> UdpSocket {
        UdpSocket::bind("127.0.0.1:0").await.unwrap()
    }

    #[tokio::test]
    async fn punches_on_loopback() {
        let (a, b) = (v4().await, v4().await);
        let ca = Candidates { addrs: vec![a.local_addr().unwrap()] };
        let cb = Candidates { addrs: vec![b.local_addr().unwrap()] };
        let t = Instant::now();
        let (ra, rb) = tokio::join!(punch(&a, 9, &cb, PUNCH_TIMEOUT), punch(&b, 9, &ca, PUNCH_TIMEOUT));
        assert_eq!(ra.unwrap(), b.local_addr().unwrap());
        assert_eq!(rb.unwrap(), a.local_addr().unwrap());
        assert!(t.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn falls_back_to_bounce_when_no_probe_reply() {
        let a = v4().await;
        let closed = v4().await.local_addr().unwrap(); // dropped: nobody there
        let t = Instant::now();
        let r = punch(&a, 9, &Candidates { addrs: vec![closed] }, PUNCH_TIMEOUT).await;
        assert!(r.is_err());
        assert!(t.elapsed() >= PUNCH_TIMEOUT && t.elapsed() < PUNCH_TIMEOUT + Duration::from_millis(500));

        let fake = v4().await;
        let reflector = fake.local_addr().unwrap();
        tokio::spawn(async move {
            let mut b = [0u8; 128];
            let (n, from) = fake.recv_from(&mut b).await.unwrap();
            assert!(std::str::from_utf8(&b[..n]).unwrap().starts_with("PCLINK-BIND 1 room 0000000000000009 pc"));
            fake.send_to(b"BOUND", from).await.unwrap();
        });
        assert_eq!(bounce(&a, reflector, "room", 9, "pc").await.unwrap(), reflector);
    }

    #[test]
    fn mapped_addresses_round_trip() {
        let v4: SocketAddr = "1.2.3.4:5".parse().unwrap();
        let mapped: SocketAddr = "[::ffff:1.2.3.4]:5".parse().unwrap();
        assert_eq!(plain(mapped), v4);
        assert_eq!(plain(v4), v4);
    }
}
