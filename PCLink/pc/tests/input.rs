//! Taps and keys from a simulated phone to a real agent, whose input goes to
//! a file instead of the desktop.

use pclink::config::Config;
use pclink::proto::{self, Frame};
use serde_json::{json, Value};
use std::time::{Duration, Instant};
use tokio::io::{AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

type Tls = tokio_rustls::client::TlsStream<TcpStream>;

struct Phone {
    r: BufReader<tokio::io::ReadHalf<Tls>>,
    w: tokio::io::WriteHalf<Tls>,
}

impl Phone {
    async fn connect(addr: std::net::SocketAddr, fp: &str, first: Value) -> (Phone, Value) {
        let connector = tokio_rustls::TlsConnector::from(pclink::tls::pinned_client_config(fp));
        let tcp = TcpStream::connect(addr).await.unwrap();
        let name = rustls::pki_types::ServerName::try_from("pclink").unwrap();
        let (r, w) = tokio::io::split(connector.connect(name, tcp).await.unwrap());
        let mut p = Phone { r: BufReader::new(r), w };
        p.send(first).await;
        let reply = p.next().await;
        (p, reply)
    }

    async fn send(&mut self, v: Value) {
        self.w.write_all(&proto::encode_json(&v)).await.unwrap();
        self.w.flush().await.unwrap();
    }

    async fn input(&mut self, args: Value) {
        self.send(json!({"t": "req", "id": 1, "op": "input", "args": args})).await;
    }

    async fn next(&mut self) -> Value {
        match tokio::time::timeout(Duration::from_secs(10), proto::read_frame(&mut self.r)).await.unwrap().unwrap() {
            Some(Frame::Json(v)) => v,
            _ => panic!("no message"),
        }
    }

    async fn event(&mut self, name: &str) -> Value {
        loop {
            let m = self.next().await;
            if m["ev"] == name {
                return m["data"].clone();
            }
        }
    }
}

/// The events done so far, once there are `n`: "+ctrl", "-ctrl"...
async fn done(file: &std::path::Path, n: usize) -> Vec<String> {
    let t = Instant::now();
    loop {
        let all: Vec<String> = std::fs::read_to_string(file)
            .unwrap_or_default()
            .lines()
            .map(|l| {
                let key = l.split('"').nth(1).unwrap_or(l);
                format!("{}{key}", if l.contains("down: true") { "+" } else { "-" })
            })
            .collect();
        if all.len() >= n || t.elapsed() > Duration::from_secs(10) {
            return all;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn held_keys_from_a_phone() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("input.txt");
    std::env::set_var("PCLINK_HOME", home.path());
    std::env::set_var("PCLINK_FAKE_INPUT", &file);
    let cfg = Config { port: 0, api_port: 0, inbox: home.path().join("inbox"), clipboard_sync: false, relay: String::new(), ..Config::default() };
    let running = pclink::run::start_with(cfg, false).await.unwrap();
    let agent = running.agent.clone();
    let fp = agent.identity.fingerprint.clone();
    let addr: std::net::SocketAddr = format!("127.0.0.1:{}", running.phone_addr.port()).parse().unwrap();
    let code = agent.start_pairing()["code"].as_str().unwrap().to_string();
    let (mut phone, paired) = Phone::connect(addr, &fp, json!({"t": "pair", "code": code, "device_id": "p1", "device_name": "Pixel"})).await;
    if cfg!(windows) {
        assert!(paired["features"].as_array().unwrap().contains(&json!("input.hold")), "{paired}");
    }

    // A chord held with fingers, and a number sent twice (the second path).
    phone.input(json!({"kind": "keydown", "key": "ctrl", "n": 1})).await;
    phone.input(json!({"kind": "keydown", "key": "left", "n": 2})).await;
    phone.input(json!({"kind": "keydown", "key": "left", "n": 2})).await;
    phone.input(json!({"kind": "keyup", "key": "left", "n": 3})).await;
    // An old app's keypress, without a number: Ctrl stays down.
    phone.input(json!({"kind": "key", "key": "c", "modifiers": ["ctrl"]})).await;
    phone.input(json!({"kind": "keyup", "key": "ctrl", "n": 4})).await;
    assert_eq!(done(&file, 6).await, ["+ctrl", "+left", "-left", "+c", "-c", "-ctrl"]);

    // A phone that goes quiet, then one whose connection drops.
    std::fs::remove_file(&file).unwrap();
    phone.input(json!({"kind": "keydown", "key": "shift", "n": 5})).await;
    let t = Instant::now();
    assert_eq!(done(&file, 2).await, ["+shift", "-shift"]);
    assert!(t.elapsed() > Duration::from_secs(3), "not before the timeout");
    phone.input(json!({"kind": "keydown", "key": "win", "n": 6})).await;
    assert_eq!(done(&file, 3).await.last().unwrap(), "+win");
    phone.w.shutdown().await.unwrap();
    drop(phone);
    let t = Instant::now();
    assert_eq!(done(&file, 4).await.last().unwrap(), "-win");
    assert!(t.elapsed() < Duration::from_secs(2), "at once, not by timeout");

    // Blocked by a window with more rights: the phone hears why, and when it's over.
    let blocked = home.path().join("input.txt.blocked");
    std::fs::write(&blocked, "Task Manager").unwrap();
    let (mut phone, _) = Phone::connect(addr, &fp, json!({"t": "hello", "device_id": "p1", "token": paired["token"], "device_name": "Pixel"})).await;
    phone.input(json!({"kind": "key", "key": "a", "n": 1})).await;
    let e = phone.event("input.state").await;
    assert_eq!((&e["ok"], &e["reason"], &e["window"]), (&json!(false), &json!("elevated"), &json!("Task Manager")));
    std::fs::remove_file(&blocked).unwrap();
    assert_eq!(phone.event("input.state").await, json!({"ok": true}));
}
