//! TURN logins for WebRTC. The relay server's pipe hands out 12-hour logins
//! (coturn's use-auth-secret) to a PC waiting in its room; the shared secret
//! never leaves the server (relay/turn/README.md).

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

pub const TURN_PORT: u16 = 3478;

/// ICE servers for the phone, from the pipe's reply.
pub fn ice_servers(host: &str, reply: &Value) -> Result<Value> {
    let username = reply["username"].as_str().context("no TURN username")?;
    let credential = reply["credential"].as_str().context("no TURN credential")?;
    Ok(json!({
        "urls": [format!("turn:{host}:{TURN_PORT}?transport=udp"), format!("stun:{host}:{TURN_PORT}")],
        "username": username,
        "credential": credential,
    }))
}

/// The `rtc.turn` op.
pub async fn op(agent: Arc<crate::agent::Agent>) -> Result<Value> {
    let base = crate::relay::endpoint(&agent.cfg.relay).context("no relay server configured")?;
    let host = crate::relay::pipe_host(&base).context("bad relay address")?;
    let room = agent.state.lock().unwrap().relay_room.clone();
    let mut s = crate::relay::pipe_connect(&host).await?;
    s.write_all(format!("PCLINK-PIPE 1 TURN {room}\n").as_bytes()).await?;
    let mut out = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(10), tokio::io::AsyncReadExt::read_to_end(&mut s, &mut out))
        .await
        .context("TURN login timed out")??;
    let text = String::from_utf8_lossy(&out);
    let line = text.trim();
    if let Some(err) = line.strip_prefix("ERR ") {
        bail!("server: {err}");
    }
    ice_servers(&host, &serde_json::from_str(line).context("TURN login")?)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn turn_reply_becomes_ice_servers() {
        let v = ice_servers("relay.example", &json!({"username": "1797811200:pclink", "credential": "abc=", "ttl": 43200})).unwrap();
        assert_eq!(v["urls"][0], "turn:relay.example:3478?transport=udp");
        assert_eq!(v["urls"][1], "stun:relay.example:3478");
        assert_eq!(v["username"], "1797811200:pclink");
        assert_eq!(v["credential"], "abc=");
        assert!(ice_servers("h", &json!({"error": "x"})).is_err());
    }
}
