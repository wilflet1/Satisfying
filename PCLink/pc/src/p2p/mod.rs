//! Direct phone <-> PC connections over UDP: the relay server tells each side
//! its public address, both punch through their routers, and a KCP stream
//! carries the normal (TLS) PCLink connection. See
//! docs/superpowers/specs/2026-12-21-direct-connection-design.md.

pub mod wire;
pub mod stun;
pub mod kcp_stream;
pub mod punch;
pub mod session;
pub mod turn;
