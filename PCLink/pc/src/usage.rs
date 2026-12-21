//! Usage against limits, for the phone's usage widget (`usage.report`):
//!
//! - **Mary** (the relay's server): load, memory, disk, this month's
//!   bandwidth against the plan, and this PC's relay traffic. Asked over the
//!   fast relay (`STATS <room>`), which only answers a PC waiting in its room.
//! - **Claude**: the 5-hour and weekly limits, as Claude Code last reported
//!   them to its status line (`~/.claude/pclink-usage.json`, written by
//!   `pclink-statusline.js`; nothing reads Claude's sign-in).
//! - **Codex**: the rate limits and credits in its newest session log.

use anyhow::{bail, Context, Result};
use serde_json::{json, Value};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use tokio::io::AsyncWriteExt;

pub async fn report(agent: Arc<crate::agent::Agent>) -> Result<Value> {
    let mary = match mary(&agent).await {
        Ok(v) => v,
        Err(e) => json!({"error": format!("{e:#}")}),
    };
    let (claude, codex) = tokio::task::spawn_blocking(|| (claude(), codex())).await?;
    Ok(json!({
        "at": crate::util::now_millis(),
        "mary": mary,
        "claude": claude.unwrap_or_else(|e| json!({"error": format!("{e:#}")})),
        "codex": codex.unwrap_or_else(|e| json!({"error": format!("{e:#}")})),
    }))
}

async fn mary(agent: &Arc<crate::agent::Agent>) -> Result<Value> {
    let base = crate::relay::endpoint(&agent.cfg.relay).context("the relay is off")?;
    let host = crate::relay::pipe_host(&base).context("no relay host")?;
    let room = agent.state.lock().unwrap().relay_room.clone();
    let mut s = crate::relay::pipe_connect(&host).await?;
    s.write_all(format!("PCLINK-PIPE 1 STATS {room}\n").as_bytes()).await?;
    let mut out = Vec::new();
    tokio::time::timeout(std::time::Duration::from_secs(10), tokio::io::AsyncReadExt::read_to_end(&mut s, &mut out))
        .await
        .context("server stats timed out")??;
    let text = String::from_utf8_lossy(&out);
    let line = text.trim();
    if let Some(err) = line.strip_prefix("ERR ") {
        bail!("server: {err}");
    }
    serde_json::from_str(line).context("server stats")
}

fn home() -> PathBuf {
    dirs::home_dir().unwrap_or_default()
}

fn claude() -> Result<Value> {
    let path = home().join(".claude").join("pclink-usage.json");
    let text = std::fs::read_to_string(&path).context("no Claude usage yet (it appears after Claude Code next draws its status line)")?;
    let v: Value = serde_json::from_str(&text).context("Claude usage file")?;
    Ok(v)
}

/// Newest file under `dir` (searched a few folders deep) whose name ends in `.jsonl`.
fn newest_jsonl(dir: &Path, depth: u32) -> Option<(PathBuf, std::time::SystemTime)> {
    let mut best: Option<(PathBuf, std::time::SystemTime)> = None;
    for e in std::fs::read_dir(dir).ok()?.flatten() {
        let p = e.path();
        let found = if p.is_dir() {
            if depth == 0 { None } else { newest_jsonl(&p, depth - 1) }
        } else if p.extension().is_some_and(|x| x == "jsonl") {
            e.metadata().ok().and_then(|m| m.modified().ok()).map(|t| (p, t))
        } else {
            None
        };
        if let Some(f) = found {
            if best.as_ref().is_none_or(|b| f.1 > b.1) {
                best = Some(f);
            }
        }
    }
    best
}

fn codex() -> Result<Value> {
    let (path, modified) = newest_jsonl(&home().join(".codex").join("sessions"), 4).context("no Codex sessions")?;
    let text = std::fs::read_to_string(&path)?;
    // The last line that reports rate limits wins.
    for line in text.lines().rev() {
        if !line.contains("\"rate_limits\"") {
            continue;
        }
        let Ok(v) = serde_json::from_str::<Value>(line) else { continue };
        if let Some(r) = find_key(&v, "rate_limits") {
            let at = modified.duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis() as u64).unwrap_or(0);
            return Ok(json!({"at": at, "rate_limits": r}));
        }
    }
    bail!("no Codex limits recorded yet")
}

fn find_key<'a>(v: &'a Value, key: &str) -> Option<&'a Value> {
    match v {
        Value::Object(m) => m.get(key).or_else(|| m.values().find_map(|x| find_key(x, key))),
        Value::Array(a) => a.iter().find_map(|x| find_key(x, key)),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_nested_rate_limits() {
        let v = json!({"payload": {"info": {"rate_limits": {"primary": {"used_percent": 12.0}}}}});
        assert_eq!(find_key(&v, "rate_limits").unwrap()["primary"]["used_percent"], 12.0);
        assert!(find_key(&json!({"a": 1}), "rate_limits").is_none());
    }
}
