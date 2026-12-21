//! Asks the relay server's UDP reflector for this socket's public address.

use anyhow::{anyhow, Result};
use std::net::SocketAddr;
use std::time::Duration;
use tokio::net::UdpSocket;

/// Three tries, 500 ms each. Other datagrams arriving meanwhile are ignored.
pub async fn public_addr(sock: &UdpSocket, server: SocketAddr) -> Result<SocketAddr> {
    let mut buf = [0u8; 128];
    for _ in 0..3 {
        sock.send_to(b"PCLINK-STUN 1", server).await?;
        let deadline = tokio::time::Instant::now() + Duration::from_millis(500);
        while let Ok(Ok((n, from))) = tokio::time::timeout_at(deadline, sock.recv_from(&mut buf)).await {
            if from != server {
                continue;
            }
            if let Some(a) = std::str::from_utf8(&buf[..n]).ok().and_then(|s| s.strip_prefix("ADDR ")) {
                return Ok(a.trim().parse()?);
            }
        }
    }
    Err(anyhow!("no reply from the reflector"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn parses_addr_reply() {
        let fake = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let server = fake.local_addr().unwrap();
        tokio::spawn(async move {
            let mut b = [0u8; 64];
            let (n, from) = fake.recv_from(&mut b).await.unwrap();
            assert_eq!(&b[..n], b"PCLINK-STUN 1");
            fake.send_to(b"ADDR 1.2.3.4:5678", from).await.unwrap();
        });
        let sock = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        assert_eq!(public_addr(&sock, server).await.unwrap(), "1.2.3.4:5678".parse().unwrap());
    }
}
