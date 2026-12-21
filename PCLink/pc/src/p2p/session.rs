//! The PC side of `p2p.offer`: the phone sends its session id and addresses
//! over the existing connection; the PC answers with its own, then (in the
//! background) punches through, falls back to the server's UDP bounce, and
//! serves the tunnel exactly like a relayed connection.

use super::kcp_stream;
use super::punch::{self, Candidates};
use crate::agent::Agent;
use anyhow::{anyhow, Result};
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;

/// One accepted offer, for the worker started by [`start`]. (The op only
/// queues it: serving the tunnel handles requests, which can reach the op
/// again, and keeping the two apart keeps that cycle out of the types.)
struct Job {
    sock: tokio::net::UdpSocket,
    sid: u64,
    theirs: Candidates,
    refl: Option<SocketAddr>,
    room: String,
}

static JOBS: std::sync::OnceLock<tokio::sync::mpsc::UnboundedSender<Job>> = std::sync::OnceLock::new();

/// Starts the worker that connects accepted offers. Called once at startup.
pub fn start(agent: Arc<Agent>) {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Job>();
    if JOBS.set(tx).is_err() {
        return;
    }
    tokio::spawn(async move {
        while let Some(j) = rx.recv().await {
            let agent = agent.clone();
            tokio::spawn(async move {
                let sid = j.sid;
                if let Err(e) = connect(agent, j.sock, j.sid, j.theirs, j.refl, j.room).await {
                    tracing::info!("[p2p] {sid:016x}: {e:#}");
                }
            });
        }
    });
}

/// The relay server's UDP port (reflector + bounce).
pub const UDP_PORT: u16 = 47901;

/// The reflector for the configured relay, IPv4 first.
async fn reflector(agent: &Agent) -> Option<SocketAddr> {
    let base = crate::relay::endpoint(&agent.cfg.relay)?;
    let host = crate::relay::pipe_host(&base)?;
    let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), UDP_PORT)).await.ok()?.collect();
    addrs.iter().find(|a| a.is_ipv4()).or(addrs.first()).copied()
}

pub async fn offer(agent: Arc<Agent>, args: &Value) -> Result<Value> {
    let sid = args["sid"].as_str().and_then(|s| u64::from_str_radix(s, 16).ok()).ok_or_else(|| anyhow!("missing sid"))?;
    let theirs: Candidates = serde_json::from_value(args["candidates"].clone())?;
    let sock = punch::bind_dual()?;
    let refl = reflector(&agent).await;
    let ours = match refl {
        Some(r) => punch::gather(&sock, r).await,
        None => punch::gather_local(&sock),
    };
    tracing::info!("[p2p] offer {sid:016x}: phone has {} addresses, PC {}", theirs.addrs.len(), ours.addrs.len());
    let room = agent.state.lock().unwrap().relay_room.clone();
    let jobs = JOBS.get().ok_or_else(|| anyhow!("direct connections are not running"))?;
    jobs.send(Job { sock, sid, theirs, refl, room }).map_err(|_| anyhow!("direct connections stopped"))?;
    Ok(json!({ "candidates": ours }))
}

async fn connect(
    agent: Arc<Agent>,
    sock: tokio::net::UdpSocket,
    sid: u64,
    theirs: Candidates,
    refl: Option<SocketAddr>,
    room: String,
) -> Result<()> {
    let (peer, path) = match punch::punch(&sock, sid, &theirs, punch::PUNCH_TIMEOUT).await {
        Ok(a) => (a, "direct"),
        Err(e) => {
            tracing::info!("[p2p] punch: {e:#}");
            let r = refl.ok_or_else(|| anyhow!("no relay server for the UDP bounce"))?;
            (punch::bounce(&sock, r, &room, sid, "pc").await?, "via server (UDP)")
        }
    };
    tracing::info!("[p2p] {sid:016x}: {path} ({})", if path == "direct" { "punched" } else { "bounced" });
    let dest = punch::dest(&sock, peer);
    let stream = kcp_stream::spawn(Arc::new(sock), dest, sid);
    crate::server::handle_relayed(agent, stream).await?;
    tracing::info!("[p2p] {sid:016x}: tunnel closed");
    Ok(())
}
