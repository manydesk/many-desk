// MDP addressing: local + STUN-mapped candidates, then UDP hole punching on the same
// socket that QUIC takes over afterwards.
use std::collections::HashSet;
use std::net::{IpAddr, SocketAddr};
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;

const MAGIC: [u8; 4] = *b"MDP1";
const PUNCH: u8 = 1;
const ACK: u8 = 2;

/// Host candidates for every non-loopback IPv4 interface, plus what STUN reports.
pub async fn gather(sock: &UdpSocket, stun: &[String]) -> Vec<SocketAddr> {
    let port = sock.local_addr().map(|a| a.port()).unwrap_or(0);
    let mut out: Vec<SocketAddr> = if_addrs::get_if_addrs()
        .unwrap_or_default()
        .into_iter()
        .filter(|i| !i.is_loopback())
        .filter_map(|i| match i.ip() {
            IpAddr::V4(v4) if !v4.is_link_local() => Some(SocketAddr::new(IpAddr::V4(v4), port)),
            _ => None,
        })
        .collect();
    for a in stun_mapped(sock, stun).await {
        if !out.contains(&a) {
            out.push(a);
        }
    }
    out
}

async fn resolve(url: &str) -> Option<SocketAddr> {
    let host = url.trim_start_matches("stun:").trim_start_matches("stuns:");
    let host = if host.contains(':') { host.to_string() } else { format!("{host}:3478") };
    tokio::net::lookup_host(host).await.ok()?.find(|a| a.is_ipv4())
}

/// Binding requests to several STUN servers at once; the distinct mapped addresses.
async fn stun_mapped(sock: &UdpSocket, servers: &[String]) -> Vec<SocketAddr> {
    let mut targets = vec![];
    for url in servers.iter().take(8) {
        if let Ok(Some(a)) = tokio::time::timeout(Duration::from_millis(800), resolve(url)).await {
            targets.push(a);
        }
    }
    let mut txids = HashSet::new();
    for t in &targets {
        let id: [u8; 12] = rand::random();
        let mut req = vec![0x00, 0x01, 0x00, 0x00, 0x21, 0x12, 0xa4, 0x42];
        req.extend_from_slice(&id);
        if sock.send_to(&req, t).await.is_ok() {
            txids.insert(id);
        }
    }
    let mut found = vec![];
    let deadline = Instant::now() + Duration::from_millis(1500);
    let mut buf = [0u8; 1500];
    while !txids.is_empty() {
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break;
        }
        let Ok(Ok((n, _))) = tokio::time::timeout(left, sock.recv_from(&mut buf)).await else { break };
        let b = &buf[..n];
        if n < 20 || b[0..2] != [0x01, 0x01] {
            continue;
        }
        let id: [u8; 12] = b[8..20].try_into().unwrap();
        if !txids.remove(&id) {
            continue;
        }
        if let Some(a) = parse_mapped(b) {
            if !found.contains(&a) {
                found.push(a);
            }
        }
        // One answer is enough once a second server agrees or the rest are slow.
        if found.len() >= 2 {
            break;
        }
    }
    found
}

fn parse_mapped(b: &[u8]) -> Option<SocketAddr> {
    let mut i = 20;
    while i + 4 <= b.len() {
        let typ = u16::from_be_bytes([b[i], b[i + 1]]);
        let len = u16::from_be_bytes([b[i + 2], b[i + 3]]) as usize;
        let v = b.get(i + 4..i + 4 + len)?;
        if (typ == 0x0020 || typ == 0x0001) && len >= 8 && v[1] == 0x01 {
            let xor = typ == 0x0020;
            let port = u16::from_be_bytes([v[2], v[3]]) ^ if xor { 0x2112 } else { 0 };
            let mut ip = [v[4], v[5], v[6], v[7]];
            if xor {
                for (k, m) in ip.iter_mut().zip([0x21, 0x12, 0xa4, 0x42]) {
                    *k ^= m;
                }
            }
            return Some(SocketAddr::new(IpAddr::from(ip), port));
        }
        i += 4 + ((len + 3) & !3);
    }
    None
}

fn packet(kind: u8, token: &[u8; 16]) -> Vec<u8> {
    let mut p = MAGIC.to_vec();
    p.push(kind);
    p.extend_from_slice(token);
    p
}

/// One of our hole-punching packets (never QUIC: those start differently).
pub fn is_mdp(b: &[u8]) -> bool {
    b.len() == 21 && b[0..4] == MAGIC
}

/// The ack to send back when `b` is a punch for this session.
pub fn answer(b: &[u8], token: &[u8; 16]) -> Option<Vec<u8>> {
    (is_mdp(b) && b[4] == PUNCH && &b[5..21] == token).then(|| packet(ACK, token))
}

/// How good a working path is (lower is better). Each end sees the same physical path
/// differently: our packets to the peer's TURN relay look direct from here, and what
/// reaches us through our own relay looks relayed. So a path to the peer's relay address
/// is not "direct": both ends would otherwise pick a different relay each, give their own
/// up, and talk into allocations that no longer exist (two NATs, both ends relayed).
/// The viewer decides the path (the host answers on any): a real direct path, the LAN
/// first; then our own relay over UDP (what an older host also picks); then the peer's
/// relay; our relay over TCP/TLS last (QUIC over a stream stalls on every loss). Through
/// both relays (ours to theirs) only when nothing with one relay works: two hops, and on
/// such a path heavy traffic has dropped the session.
fn rank(addr: SocketAddr, relayed: bool, peer_relay: Option<SocketAddr>, own_stream: bool) -> u8 {
    let theirs = Some(addr) == peer_relay;
    match (relayed, theirs, own_stream) {
        (false, false, _) if is_private(addr.ip()) => 0,
        (false, false, _) => 1,
        (true, false, false) => 2,
        (false, true, _) => 3,
        (true, false, true) => 4,
        (true, true, false) => 5,
        (true, true, true) => 6,
    }
}

/// The other end, as far as hole punching goes.
pub struct Them<'a> {
    /// its candidates
    pub cands: &'a [SocketAddr],
    /// which of them is its TURN relay
    pub relay: Option<SocketAddr>,
    /// a version that does not say which candidate is its relay
    pub older: bool,
}

/// Both sides send punches to every candidate of the other, directly and through our
/// TURN relay; whoever hears one answers with an ack to the address it came from, the way
/// it came (which also covers peer-reflexive addresses behind symmetric NATs). Returns
/// the best address proven to work and whether it goes through our relay. A good path
/// ends the search soon; a worse one waits a little in case a better one turns up.
pub async fn punch(sock: &UdpSocket, peer: &Them<'_>, token: &[u8; 16], host: bool, timeout: Duration, relay: Option<&super::turn::Relay>) -> Option<(SocketAddr, bool)> {
    let (peers, peer_relay) = (peer.cands, peer.relay);
    let deadline = Instant::now() + timeout;
    let punch = packet(PUNCH, token);
    // (address, through our relay, its rank, since when it is the best)
    let mut found: Option<(SocketAddr, bool, u8, Instant)> = None;
    // Test hook: MANYDESK_FORCE_RELAY=1 uses only the TURN path (to test it on a LAN).
    let relay_only = relay.is_some() && std::env::var_os("MANYDESK_FORCE_RELAY").is_some();
    // (an older host takes what reaches it through our relay as its direct path, whatever
    // carries our end: we must take the same one)
    let own_stream = relay.is_some_and(|r| r.stream().is_some()) && !peer.older;
    let mut next_send = Instant::now();
    let mut buf = [0u8; 1500];
    // MANYDESK_DEBUG: every address a punch came from, and the way (to tell a path that
    // never answered from one that answered too late)
    let debug = std::env::var_os("MANYDESK_DEBUG").is_some();
    let started = Instant::now();
    let mut heard: Vec<(SocketAddr, bool, u8, u32)> = vec![];
    let report = |heard: &[(SocketAddr, bool, u8, u32)], found: Option<(SocketAddr, bool)>| {
        if debug {
            let ways: Vec<String> = heard.iter().map(|(a, r, k, n)| format!("{a}{} rank {k} ×{n}", if *r { " via our relay" } else { "" })).collect();
            eprintln!("[punch] {} after {} ms: {:?}, heard {ways:?}", if host { "host" } else { "viewer" }, started.elapsed().as_millis(), found);
        }
    };
    if debug {
        eprintln!("[punch] {} to {peers:?}, their relay {peer_relay:?}, older {}, our relay {:?} ({})", if host { "host" } else { "viewer" }, peer.older, relay.map(|r| r.relayed), relay.map_or("none", |r| if r.stream().is_some() { "stream" } else { "udp" }));
    }
    let linger = |rank: u8| match (host, rank) {
        (_, 2..) => Duration::from_millis(1500), // worse paths wait for a better one
        (true, _) => Duration::from_millis(600),
        (false, _) => Duration::from_millis(120),
    };
    loop {
        let now = Instant::now();
        if let Some((a, relayed, rank, at)) = found {
            if now.duration_since(at) >= linger(rank) {
                report(&heard, Some((a, relayed)));
                return Some((a, relayed));
            }
        } else if now >= deadline {
            report(&heard, None);
            return None;
        }
        if now >= next_send {
            for p in peers {
                if !relay_only {
                    let _ = sock.send_to(&punch, p).await;
                }
                if let Some(r) = relay {
                    r.send_to_peer(sock, *p, &punch).await;
                }
            }
            if let Some((a, relayed, _, _)) = found {
                match (relayed, relay) {
                    (true, Some(r)) => r.send_to_peer(sock, a, &punch).await,
                    _ => {
                        let _ = sock.send_to(&punch, a).await;
                    }
                }
            }
            next_send = now + Duration::from_millis(80);
        }
        let wait = next_send.saturating_duration_since(Instant::now()).max(Duration::from_millis(5));
        // a packet: on the UDP socket, or (a relay reached over TCP/TLS) from its stream
        let stream = relay.and_then(|r| r.stream());
        let got = match stream {
            Some(st) => {
                let until = tokio::time::Instant::now() + wait;
                tokio::select! {
                    r = tokio::time::timeout(wait, sock.recv_from(&mut buf)) => match r {
                        Ok(Ok((n, from))) => Some((n, from, None)),
                        _ => None,
                    },
                    f = st.next(until) => f.map(|f| (0, SocketAddr::from(([0, 0, 0, 0], 0)), Some(f))),
                }
            }
            None => match tokio::time::timeout(wait, sock.recv_from(&mut buf)).await {
                Ok(Ok((n, from))) => Some((n, from, None)),
                _ => None,
            },
        };
        let Some((n, mut from, frame)) = got else { continue };
        let mut b: &[u8] = match &frame {
            Some(f) => f,
            None => &buf[..n],
        };
        let mut relayed = false;
        let via_relay = frame.is_some() || relay.is_some_and(|r| r.server == from);
        if via_relay {
            let Some((peer, range)) = super::turn::Relay::unwrap(b) else { continue };
            from = peer;
            b = &b[range];
            relayed = true;
        }
        if !is_mdp(b) || &b[5..21] != token || (relay_only && !relayed) {
            continue;
        }
        // answered the way it came
        if let Some(ack) = answer(b, token) {
            match (relayed, relay) {
                (true, Some(r)) => r.send_to_peer(sock, from, &ack).await,
                _ => {
                    let _ = sock.send_to(&ack, from).await;
                }
            }
        }
        let r = rank(from, relayed, peer_relay, own_stream);
        if debug {
            match heard.iter_mut().find(|(a, w, _, _)| *a == from && *w == relayed) {
                Some(h) => h.3 += 1,
                None => {
                    eprintln!("[punch] heard {from}{} rank {r} at {} ms", if relayed { " via our relay" } else { "" }, started.elapsed().as_millis());
                    heard.push((from, relayed, r, 1));
                }
            }
        }
        let better = match found {
            None => true,
            Some((_, _, best, _)) => r < best,
        };
        if better {
            // a good path after a poor one restarts the clock (it ends sooner anyway)
            let since = match found {
                Some((_, _, best, at)) if best < 2 || r >= 2 => at,
                _ => Instant::now(),
            };
            found = Some((from, relayed, r, since));
        }
    }
}

pub fn is_private(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => v.is_private() || v.is_link_local() || v.is_loopback(),
        IpAddr::V6(v) => v.is_loopback() || (v.segments()[0] & 0xfe00) == 0xfc00,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_peers_relay_is_not_a_direct_path() {
        let lan: SocketAddr = "192.168.1.20:5000".parse().unwrap();
        let public: SocketAddr = "203.0.113.9:40000".parse().unwrap();
        let their_relay: SocketAddr = "104.30.149.139:55913".parse().unwrap();
        let theirs = Some(their_relay);
        // a real direct path (the LAN first), then our own relay, then theirs
        assert!(rank(lan, false, theirs, false) < rank(public, false, theirs, false));
        assert!(rank(public, false, theirs, false) < rank(public, true, theirs, false));
        assert!(rank(public, true, theirs, false) < rank(their_relay, false, theirs, false));
        // our relay over TCP/TLS only when nothing else works
        assert!(rank(their_relay, false, theirs, false) < rank(public, true, theirs, true));
        // through both relays last
        assert!(rank(public, true, theirs, true) < rank(their_relay, true, theirs, false));
        assert!(rank(their_relay, true, theirs, false) < rank(their_relay, true, theirs, true));
        // an older peer does not say which candidate is its relay: as before
        assert_eq!(rank(their_relay, false, None, false), rank(public, false, None, false));
    }

    #[test]
    fn punches_are_answered_and_never_taken_for_quic() {
        let token = [7u8; 16];
        let p = packet(PUNCH, &token);
        assert_eq!(answer(&p, &token), Some(packet(ACK, &token)));
        assert_eq!(answer(&p, &[8u8; 16]), None, "another session's punch");
        assert_eq!(answer(&packet(ACK, &token), &token), None, "an ack is not answered");
        assert!(is_mdp(&p) && is_mdp(&packet(ACK, &token)));
        // a QUIC long header starts with 0b11…, a short one with 0b01…: never "MDP1"
        assert!(!is_mdp(&[0xc0; 21]) && !is_mdp(&[0x40; 21]) && !is_mdp(&[0xc0; 1200]));
    }
}
