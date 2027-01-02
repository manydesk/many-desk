// Test hook (only in builds with --features test-hooks): `manydesk --pathlab host|viewer <dir>`
// runs one end of an MDP connection with no window — real STUN, the real TURN relay —
// with the offer and answer passed through files in <dir>. The network lab
// (scripts/netlab) runs the two ends behind different NATs and firewalls and reads
// the one JSON line each prints: did they connect, over which path, how fast.
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use super::{Media, Peer, Session};

pub fn main(args: &[String]) -> i32 {
    let host = args.first().map(String::as_str) == Some("host");
    let dir = PathBuf::from(args.get(1).cloned().unwrap_or_else(|| ".".into()));
    let out = crate::rt::handle().block_on(run(host, &dir));
    let ok = out["ok"].as_bool().unwrap_or(false);
    println!("{out}");
    if ok {
        0
    } else {
        1
    }
}

async fn read_json(p: &Path, until: Instant) -> Option<Value> {
    loop {
        if let Some(v) = std::fs::read_to_string(p).ok().and_then(|s| serde_json::from_str(&s).ok()) {
            return Some(v);
        }
        if Instant::now() > until {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn write_json(p: &Path, v: &Value) {
    let tmp = p.with_extension("tmp");
    let _ = std::fs::write(&tmp, v.to_string());
    let _ = std::fs::rename(&tmp, p);
}

/// The TURN server, its credentials kept in <dir>/../creds.json (one fetch a day, not
/// one per run). LAB_NOTURN=1: this end goes without.
async fn turn_server(dir: &Path) -> Option<super::turn::Server> {
    if std::env::var_os("LAB_NOTURN").is_some() {
        return None;
    }
    let mut cfg = crate::store::Store::default().turn;
    let cache = dir.parent().unwrap_or(dir).join("creds.json");
    cfg.cf_cache = std::fs::read_to_string(&cache).ok().and_then(|s| serde_json::from_str(&s).ok());
    if cfg.cf_cache.as_ref().is_none_or(|c| c.expires < crate::rv::now_ms() + 3_600_000) {
        match crate::turncfg::manydesk().await {
            Ok(c) => {
                let _ = std::fs::write(&cache, serde_json::to_string(&c).unwrap_or_default());
                cfg.cf_cache = Some(c);
            }
            Err(e) => eprintln!("[lab] TURN credentials: {e:?}"),
        }
    }
    match crate::turncfg::server(cfg).await {
        Ok(s) => s,
        Err(e) => {
            eprintln!("[lab] TURN: {e}");
            None
        }
    }
}

async fn run(host: bool, dir: &Path) -> Value {
    let _ = crate::mdp::tls::ring().install_default();
    let role = if host { "host" } else { "viewer" };
    let t0 = Instant::now();
    let stun = crate::store::Store::default().stun;
    let turn = turn_server(dir).await;
    let has_turn = turn.is_some();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    let events = Arc::new(move |v: Value| {
        let _ = tx.send(v);
    });
    let got = Arc::new(AtomicU64::new(0));
    let g = got.clone();
    let media = Arc::new(move |m: Media| {
        if let Media::File(d) = m {
            g.fetch_add(d.data.len() as u64, Ordering::Relaxed);
        }
    });
    let fail = |e: &str, extra: Value| {
        let mut v = json!({ "role": role, "ok": false, "error": e, "ms": t0.elapsed().as_millis() as u64 });
        if let (Some(o), Value::Object(x)) = (v.as_object_mut(), extra) {
            o.extend(x);
        }
        v
    };
    let (s, prep) = match Session::prepare(host, crate::mdp::tls::Identity::new().expect("certificate"), stun, turn, events, media).await {
        Ok(x) => x,
        Err(e) => return fail(&e, json!({})),
    };
    let cands = prep["cands"].clone();
    let info = json!({ "cands": cands, "turn": has_turn });
    let prep_ms = t0.elapsed().as_millis() as u64;
    let deadline = Instant::now() + Duration::from_secs(90);
    if host {
        write_json(&dir.join("offer.json"), &prep);
        let Some(answer) = read_json(&dir.join("answer.json"), deadline).await else { return fail("no answer", info) };
        let Ok(peer) = serde_json::from_value::<Peer>(answer) else { return fail("bad answer", info) };
        s.connect(peer);
    } else {
        let Some(offer) = read_json(&dir.join("offer.json"), deadline).await else { return fail("no offer", info) };
        let Ok(peer) = serde_json::from_value::<Peer>(offer) else { return fail("bad offer", info) };
        s.connect(peer);
        write_json(&dir.join("answer.json"), &json!({ "cands": prep["cands"], "fp": prep["fp"], "token": "", "relay": prep["relay"] }));
    }
    let t_connect = Instant::now();
    // the outcome: "open" or "closed"
    // (the other end's first message can come before our "open": kept for later)
    let mut early = vec![];
    let opened = loop {
        match tokio::time::timeout(Duration::from_secs(60), rx.recv()).await {
            Ok(Some(v)) if v["e"] == "open" => break v,
            Ok(Some(v)) if v["e"] == "closed" => return fail(v["reason"].as_str().unwrap_or("closed"), info),
            Ok(Some(v)) => early.push(v),
            _ => return fail("timeout", info),
        }
    };
    let (etx, erx) = tokio::sync::mpsc::unbounded_channel::<Value>();
    for v in early {
        let _ = etx.send(v);
    }
    let mut rx = Merge(erx, rx);
    let open_ms = t_connect.elapsed().as_millis() as u64;
    let mut out = json!({
        "role": role, "ok": true, "path": opened["path"], "relay": opened["relay"], "via": opened["via"], "lan": opened["lan"],
        "prep_ms": prep_ms, "open_ms": open_ms,
    });
    if let (Some(o), Value::Object(x)) = (out.as_object_mut(), info.clone()) {
        o.extend(x);
    }
    let hold: u64 = std::env::var("LAB_HOLD").ok().and_then(|v| v.parse().ok()).unwrap_or(0);
    let until = Instant::now() + Duration::from_secs(40 + hold);
    if host {
        // echo pings; report how much file data came in
        while Instant::now() < until {
            match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                Ok(Some(v)) if v["e"] == "ctl" => {
                    let text = v["text"].as_str().unwrap_or("");
                    if let Some(n) = text.strip_prefix("ping ") {
                        let _ = s.send_text(false, &format!("pong {n}")).await;
                    } else if let Some(n) = text.strip_prefix("done ") {
                        // (the control stream can overtake the file stream: wait for the data)
                        let want: u64 = n.parse().unwrap_or(0);
                        let t = Instant::now();
                        while got.load(Ordering::Relaxed) < want && t.elapsed() < Duration::from_secs(30) {
                            tokio::time::sleep(Duration::from_millis(20)).await;
                        }
                        let _ = s.send_text(false, &format!("got {}", got.load(Ordering::Relaxed))).await;
                    }
                }
                Ok(Some(v)) if v["e"] == "closed" => break,
                Ok(None) => break,
                _ => {}
            }
        }
        out["bytes_in"] = json!(got.load(Ordering::Relaxed));
    } else {
        // round trips over the control stream
        let mut rtts = vec![];
        for n in 0..10 {
            let t = Instant::now();
            if s.send_text(false, &format!("ping {n}")).await.is_err() {
                break;
            }
            loop {
                match tokio::time::timeout(Duration::from_secs(5), rx.recv()).await {
                    Ok(Some(v)) if v["e"] == "ctl" && v["text"] == format!("pong {n}") => {
                        rtts.push(t.elapsed().as_secs_f64() * 1000.0);
                        break;
                    }
                    Ok(Some(_)) => {}
                    _ => break,
                }
            }
        }
        rtts.sort_by(|a, b| a.total_cmp(b));
        out["pings"] = json!(rtts.len());
        out["rtt_ms"] = json!(rtts.get(rtts.len() / 2).map(|r| r.round()));
        // 4 MB over the file stream, timed until the host says it has all of it
        let size: usize = std::env::var("LAB_BYTES").ok().and_then(|v| v.parse().ok()).unwrap_or(4 << 20);
        let chunk = vec![0x5au8; 64 << 10];
        let t = Instant::now();
        let mut sent = 0;
        while sent < size {
            if s.send_file_bytes(&chunk).await.is_err() {
                break;
            }
            sent += chunk.len();
        }
        let _ = s.send_text(false, &format!("done {sent}")).await;
        let mut host_got = 0u64;
        while Instant::now() < until {
            match tokio::time::timeout(Duration::from_secs(30), rx.recv()).await {
                Ok(Some(v)) if v["e"] == "ctl" && v["text"].as_str().is_some_and(|t| t.starts_with("got ")) => {
                    host_got = v["text"].as_str().unwrap()[4..].parse().unwrap_or(0);
                    break;
                }
                Ok(Some(_)) => {}
                _ => break,
            }
        }
        let secs = t.elapsed().as_secs_f64();
        out["bytes"] = json!(host_got);
        out["mbps"] = json!(((host_got as f64 * 8.0 / secs / 1e6) * 10.0).round() / 10.0);
        out["ok"] = json!(out["pings"] == 10 && host_got >= sent as u64);
        // LAB_HOLD=<secs>: keep the session up that long, a ping every 2 s (permissions,
        // channels and NAT mappings must be renewed past 5 minutes)
        if hold > 0 {
            let (mut sent_n, mut back) = (0u32, 0u32);
            let end = Instant::now() + Duration::from_secs(hold);
            let mut n = 1000u32;
            while Instant::now() < end {
                n += 1;
                sent_n += 1;
                if s.send_text(false, &format!("ping {n}")).await.is_ok() {
                    let t = Instant::now();
                    while t.elapsed() < Duration::from_secs(2) {
                        match tokio::time::timeout(Duration::from_secs(2), rx.recv()).await {
                            Ok(Some(v)) if v["e"] == "ctl" && v["text"] == format!("pong {n}") => {
                                back += 1;
                                break;
                            }
                            Ok(Some(v)) if v["e"] == "closed" => break,
                            Ok(Some(_)) => {}
                            _ => break,
                        }
                    }
                }
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            out["hold"] = json!({ "secs": hold, "pings": sent_n, "pongs": back });
            out["ok"] = json!(out["ok"] == true && back + 1 >= sent_n);
        }
        s.close();
        tokio::time::sleep(Duration::from_millis(300)).await;
    }
    out["stats"] = s.stats();
    out
}

/// Events kept from before "open" first, then the rest.
struct Merge(tokio::sync::mpsc::UnboundedReceiver<Value>, tokio::sync::mpsc::UnboundedReceiver<Value>);

impl Merge {
    async fn recv(&mut self) -> Option<Value> {
        match self.0.try_recv() {
            Ok(v) => Some(v),
            Err(_) => self.1.recv().await,
        }
    }
}
