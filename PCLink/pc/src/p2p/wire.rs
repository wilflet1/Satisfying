//! Every tunnel datagram: 8-byte session id, 1-byte kind, payload.

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(u8)]
pub enum Kind {
    Probe = 0,
    ProbeAck = 1,
    Kcp = 2,
    KeepAlive = 3,
}

pub fn encode(sid: u64, kind: Kind, payload: &[u8]) -> Vec<u8> {
    let mut b = Vec::with_capacity(9 + payload.len());
    b.extend_from_slice(&sid.to_be_bytes());
    b.push(kind as u8);
    b.extend_from_slice(payload);
    b
}

pub fn decode(buf: &[u8]) -> Option<(u64, Kind, &[u8])> {
    if buf.len() < 9 {
        return None;
    }
    let sid = u64::from_be_bytes(buf[..8].try_into().ok()?);
    let kind = match buf[8] {
        0 => Kind::Probe,
        1 => Kind::ProbeAck,
        2 => Kind::Kcp,
        3 => Kind::KeepAlive,
        _ => return None,
    };
    Some((sid, kind, &buf[9..]))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let b = encode(0x0123_4567_89ab_cdef, Kind::Kcp, b"hello");
        assert_eq!(&b[..8], &[0x01, 0x23, 0x45, 0x67, 0x89, 0xab, 0xcd, 0xef]);
        assert_eq!(decode(&b), Some((0x0123_4567_89ab_cdef, Kind::Kcp, &b"hello"[..])));
    }

    #[test]
    fn short_or_bad_kind_is_none() {
        assert_eq!(decode(&[1, 2, 3, 4, 5, 6, 7, 8]), None);
        let mut b = encode(7, Kind::Probe, b"");
        b[8] = 9;
        assert_eq!(decode(&b), None);
    }
}
