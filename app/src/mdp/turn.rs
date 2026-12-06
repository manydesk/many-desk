// TURN relay for MDP (RFC 5766/8656), used only when hole punching finds no direct path.
// The relayed address is one more candidate for the peer. We reach the TURN server over
// the session's own UDP socket (the one that punches and later carries QUIC) — or, on a
// network that lets no UDP out, over a TCP or TLS connection of its own (TLS on 443 looks
// like any web traffic). The relayed side is UDP either way: the peer cannot tell.
//
//   setup:    Allocate (long-term credentials) → relayed address
//   punching: CreatePermission for the peer's addresses; punches through Send indications,
//             replies arrive as Data indications
//   session:  ChannelBind → ChannelData (4-byte header; over a stream padded to 4 bytes)
//             both ways; Refresh + ChannelBind again every 4 minutes. RelaySocket gives
//             QUIC a plain UDP view of all this.
use std::fmt;
use std::io::{self, IoSliceMut};
use std::net::{IpAddr, SocketAddr};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use hmac::{Hmac, KeyInit, Mac};
use md5::{Digest, Md5};
use quinn::udp::{RecvMeta, Transmit};
use quinn::{AsyncUdpSocket, UdpPoller};
use sha1::Sha1;
use tokio::io::{AsyncReadExt, AsyncWriteExt, ReadBuf};
use tokio::net::UdpSocket;
use tokio::sync::mpsc;

const MAGIC: u32 = 0x2112_a442;
const ALLOCATE: u16 = 0x0003;
const REFRESH: u16 = 0x0004;
const SEND_IND: u16 = 0x0016;
const DATA_IND: u16 = 0x0017;
const CREATE_PERMISSION: u16 = 0x0008;
const CHANNEL_BIND: u16 = 0x0009;
const SUCCESS: u16 = 0x0100;
const ERROR: u16 = 0x0110;

const A_USERNAME: u16 = 0x0006;
const A_INTEGRITY: u16 = 0x0008;
const A_ERROR_CODE: u16 = 0x0009;
const A_CHANNEL_NUMBER: u16 = 0x000c;
const A_LIFETIME: u16 = 0x000d;
const A_PEER: u16 = 0x0012;
const A_DATA: u16 = 0x0013;
const A_REALM: u16 = 0x0014;
const A_NONCE: u16 = 0x0015;
const A_RELAYED: u16 = 0x0016;
const A_TRANSPORT: u16 = 0x0019;
const A_MAPPED: u16 = 0x0020;

/// The channel used for the one peer of a session.
const CHANNEL: u16 = 0x4000;

/// An address a public TURN server relays to: not private, CGNAT (100.64/10),
/// link-local, loopback or otherwise reserved.
fn routable(ip: IpAddr) -> bool {
    let IpAddr::V4(v) = ip else { return false };
    let o = v.octets();
    let reserved = o[0] == 0 || o[0] >= 224 || (o[0] == 100 && (o[1] & 0xc0) == 64) || (o[0] == 198 && (o[1] & 0xfe) == 18) || (o[0] == 192 && o[1] == 0 && o[2] == 0);
    !(super::net::is_private(ip) || reserved)
}

const NO_ANSWER: &str = "TURN server did not answer";

/// A TURN server with static (long-term) credentials, as configured or fetched.
#[derive(Clone, Debug)]
pub struct Server {
    pub url: String,
    pub username: String,
    pub credential: String,
    /// further UDP addresses of the same server, tried in turn when `url` does not answer
    /// (a network that blocks UDP 3478 may let 443 or 53 through)
    pub more: Vec<String>,
    /// its TCP (`turn:…?transport=tcp`) and TLS (`turns:`) addresses, best first: for a
    /// network that lets no UDP out at all
    pub streams: Vec<String>,
}

// ---- STUN messages ----

struct Msg {
    buf: Vec<u8>,
}

impl Msg {
    fn new(kind: u16, txid: &[u8; 12]) -> Msg {
        let mut buf = Vec::with_capacity(128);
        buf.extend_from_slice(&kind.to_be_bytes());
        buf.extend_from_slice(&0u16.to_be_bytes());
        buf.extend_from_slice(&MAGIC.to_be_bytes());
        buf.extend_from_slice(txid);
        Msg { buf }
    }

    fn attr(&mut self, t: u16, v: &[u8]) -> &mut Self {
        self.buf.extend_from_slice(&t.to_be_bytes());
        self.buf.extend_from_slice(&(v.len() as u16).to_be_bytes());
        self.buf.extend_from_slice(v);
        while self.buf.len() % 4 != 0 {
            self.buf.push(0);
        }
        let len = (self.buf.len() - 20) as u16;
        self.buf[2..4].copy_from_slice(&len.to_be_bytes());
        self
    }

    fn addr(&mut self, t: u16, a: SocketAddr) -> &mut Self {
        let v = xor_addr(a);
        self.attr(t, &v)
    }

    /// USERNAME, REALM, NONCE and MESSAGE-INTEGRITY (HMAC-SHA1 with MD5(user:realm:pass)).
    fn auth(&mut self, a: &Auth) -> Vec<u8> {
        self.attr(A_USERNAME, a.user.as_bytes()).attr(A_REALM, a.realm.as_bytes()).attr(A_NONCE, &a.nonce);
        // The length must already count the integrity attribute (4 + 20 bytes).
        let len = (self.buf.len() - 20 + 24) as u16;
        self.buf[2..4].copy_from_slice(&len.to_be_bytes());
        let mut mac = <Hmac<Sha1>>::new_from_slice(&a.key).expect("hmac key");
        mac.update(&self.buf);
        let sig = mac.finalize().into_bytes();
        self.attr(A_INTEGRITY, &sig);
        self.buf.clone()
    }
}

fn xor_addr(a: SocketAddr) -> Vec<u8> {
    let mut v = vec![0, 1];
    v.extend_from_slice(&(a.port() ^ (MAGIC >> 16) as u16).to_be_bytes());
    match a.ip() {
        IpAddr::V4(ip) => {
            let m = MAGIC.to_be_bytes();
            v.extend(ip.octets().iter().zip(m).map(|(b, k)| b ^ k));
        }
        IpAddr::V6(_) => {} // IPv4 only (candidates are IPv4)
    }
    v
}

fn parse_xor_addr(v: &[u8]) -> Option<SocketAddr> {
    if v.len() < 8 || v[1] != 1 {
        return None;
    }
    let port = u16::from_be_bytes([v[2], v[3]]) ^ (MAGIC >> 16) as u16;
    let m = MAGIC.to_be_bytes();
    let ip = [v[4] ^ m[0], v[5] ^ m[1], v[6] ^ m[2], v[7] ^ m[3]];
    Some(SocketAddr::new(IpAddr::from(ip), port))
}

struct Parsed<'a> {
    kind: u16,
    txid: [u8; 12],
    attrs: Vec<(u16, &'a [u8])>,
}

impl<'a> Parsed<'a> {
    fn get(&self, t: u16) -> Option<&'a [u8]> {
        self.attrs.iter().find(|a| a.0 == t).map(|a| a.1)
    }
    fn error(&self) -> Option<u16> {
        self.get(A_ERROR_CODE).filter(|v| v.len() >= 4).map(|v| v[2] as u16 * 100 + v[3] as u16)
    }
}

fn parse(b: &[u8]) -> Option<Parsed<'_>> {
    if b.len() < 20 || b[0] & 0xc0 != 0 || u32::from_be_bytes(b[4..8].try_into().ok()?) != MAGIC {
        return None;
    }
    let len = u16::from_be_bytes([b[2], b[3]]) as usize;
    let body = b.get(20..20 + len)?;
    let mut attrs = vec![];
    let mut i = 0;
    while i + 4 <= body.len() {
        let t = u16::from_be_bytes([body[i], body[i + 1]]);
        let l = u16::from_be_bytes([body[i + 2], body[i + 3]]) as usize;
        let v = body.get(i + 4..i + 4 + l)?;
        attrs.push((t, v));
        i += 4 + ((l + 3) & !3);
    }
    Some(Parsed { kind: u16::from_be_bytes([b[0], b[1]]), txid: b[8..20].try_into().ok()?, attrs })
}

/// A packet from the TURN server that carries peer data: (peer, payload range).
fn unwrap(b: &[u8], channel_peer: Option<SocketAddr>) -> Option<(SocketAddr, std::ops::Range<usize>)> {
    if b.len() >= 4 && (0x40..0x80).contains(&b[0]) {
        let len = u16::from_be_bytes([b[2], b[3]]) as usize;
        return channel_peer.filter(|_| 4 + len <= b.len()).map(|p| (p, 4..4 + len));
    }
    let p = parse(b)?;
    if p.kind != DATA_IND {
        return None;
    }
    let peer = parse_xor_addr(p.get(A_PEER)?)?;
    let data = p.get(A_DATA)?;
    let start = data.as_ptr() as usize - b.as_ptr() as usize;
    Some((peer, start..start + data.len()))
}

#[derive(Clone)]
struct Auth {
    user: String,
    realm: String,
    nonce: Vec<u8>,
    key: Vec<u8>,
}

// ---- the allocation ----

pub struct Relay {
    pub server: SocketAddr,
    /// our address on the TURN server (a candidate for the peer)
    pub relayed: SocketAddr,
    auth: Mutex<Auth>,
    /// the connection to the server when it is not the session's UDP socket
    stream: Option<Arc<Stream>>,
}

impl fmt::Debug for Relay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Relay({} via {} over {})", self.relayed, self.server, self.transport().name())
    }
}

/// How long one UDP address of the server gets to answer an Allocate.
const UDP_WAIT: Duration = Duration::from_secs(2);
/// Silence on UDP for this long and the TCP/TLS addresses start trying too.
const STREAM_AFTER: Duration = Duration::from_secs(1);
/// How long one TCP/TLS address gets: connect, handshake and Allocate.
const STREAM_WAIT: Duration = Duration::from_secs(5);

/// How a TURN url is reached.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Transport {
    Udp,
    Tcp,
    Tls,
}

impl Transport {
    pub fn name(self) -> &'static str {
        match self {
            Transport::Udp => "udp",
            Transport::Tcp => "tcp",
            Transport::Tls => "tls",
        }
    }
}

/// `turn:host[:port][?transport=udp|tcp]` or `turns:host[:port]`: (transport, host, port).
pub fn parse_url(url: &str) -> Result<(Transport, String, u16), String> {
    let (scheme, rest) = url.trim().split_once(':').ok_or("bad TURN url")?;
    let (hostport, query) = rest.split_once('?').unwrap_or((rest, ""));
    let tcp = query.contains("transport=tcp");
    let t = match scheme {
        "turn" if tcp => Transport::Tcp,
        "turn" => Transport::Udp,
        "turns" => Transport::Tls,
        _ => return Err("bad TURN url".into()),
    };
    let (host, port) = match hostport.rsplit_once(':') {
        Some((h, p)) if p.parse::<u16>().is_ok() => (h.to_string(), p.parse().unwrap()),
        _ => (hostport.to_string(), if t == Transport::Tls { 5349 } else { 3478 }),
    };
    if host.is_empty() {
        return Err("bad TURN url".into());
    }
    Ok((t, host, port))
}

async fn resolve(url: &str) -> Result<SocketAddr, String> {
    let (_, host, port) = parse_url(url)?;
    let mut addrs = tokio::net::lookup_host(format!("{host}:{port}")).await.map_err(|e| e.to_string())?;
    addrs.find(|a| a.is_ipv4()).ok_or_else(|| "no IPv4 address".into())
}

// ---- a TCP or TLS connection to the server ----

/// Our end of a stream to the TURN server: whole frames (STUN messages, ChannelData) go
/// out through `tx` and come in through `rx`, a reader and a writer task doing the rest.
/// The connection closes when the last sender is gone.
pub struct Stream {
    tx: mpsc::UnboundedSender<Vec<u8>>,
    rx: tokio::sync::Mutex<mpsc::UnboundedReceiver<Vec<u8>>>,
    pub transport: Transport,
    /// reached through an HTTP proxy
    pub proxied: bool,
}

impl fmt::Debug for Stream {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Stream({})", self.transport.name())
    }
}

/// How long a frame starting with these 4 bytes is, padding included: a STUN message
/// (20-byte header + body) or ChannelData (4-byte header + data, padded to 4 on a stream).
fn frame_len(head: [u8; 4]) -> usize {
    let len = u16::from_be_bytes([head[2], head[3]]) as usize;
    if (0x40..0x80).contains(&head[0]) {
        (4 + len + 3) & !3
    } else {
        20 + len
    }
}

/// ChannelData for the stream: padded to a multiple of 4 bytes (RFC 8656 §12.5).
fn pad4(mut b: Vec<u8>) -> Vec<u8> {
    while b.len() % 4 != 0 {
        b.push(0);
    }
    b
}

impl Stream {
    /// Connects to `url` (a TCP or TLS one) within `wait`.
    pub async fn connect(url: &str, wait: Duration) -> Result<Arc<Stream>, String> {
        let (transport, host, port) = parse_url(url)?;
        if transport == Transport::Udp {
            return Err("not a stream".into());
        }
        // through the proxy if there is one; IPv6 too (an IPv6-only network gets here)
        let (tcp, proxied) = crate::proxy::connect(&host, port, wait).await.map_err(|e| if e.kind() == std::io::ErrorKind::TimedOut { NO_ANSWER.to_string() } else { e.to_string() })?;
        let _ = tcp.set_nodelay(true);
        match transport {
            Transport::Tcp => Ok(Self::run(tcp, transport, proxied)),
            Transport::Tls => {
                let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
                let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
                    .with_safe_default_protocol_versions()
                    .map_err(|e| e.to_string())?
                    .with_root_certificates(roots)
                    .with_no_client_auth();
                let name = rustls::pki_types::ServerName::try_from(host).map_err(|e| e.to_string())?;
                let tls = tokio::time::timeout(wait, tokio_rustls::TlsConnector::from(Arc::new(cfg)).connect(name, tcp))
                    .await
                    .map_err(|_| NO_ANSWER.to_string())?
                    .map_err(|e| format!("TLS: {e}"))?;
                Ok(Self::run(tls, transport, proxied))
            }
            Transport::Udp => Err("not a stream".into()),
        }
    }

    fn run<S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + 'static>(io: S, transport: Transport, proxied: bool) -> Arc<Stream> {
        let (mut rd, mut wr) = tokio::io::split(io);
        let (tx, mut out) = mpsc::unbounded_channel::<Vec<u8>>();
        let (inc, rx) = mpsc::unbounded_channel::<Vec<u8>>();
        crate::rt::spawn(async move {
            while let Some(b) = out.recv().await {
                if wr.write_all(&b).await.is_err() {
                    break;
                }
            }
            // nobody sends any more: close, and the server closes its side (the reader ends)
            let _ = wr.shutdown().await;
        });
        crate::rt::spawn(async move {
            let mut head = [0u8; 4];
            loop {
                if rd.read_exact(&mut head).await.is_err() {
                    break;
                }
                let n = frame_len(head);
                let mut b = vec![0u8; n];
                b[..4].copy_from_slice(&head);
                if n > 4 && rd.read_exact(&mut b[4..]).await.is_err() {
                    break;
                }
                if inc.send(b).is_err() {
                    break;
                }
            }
        });
        Arc::new(Stream { tx, rx: tokio::sync::Mutex::new(rx), transport, proxied })
    }

    pub fn send(&self, b: Vec<u8>) {
        let _ = self.tx.send(b);
    }

    /// The next frame from the server, until `until`.
    pub async fn next(&self, until: tokio::time::Instant) -> Option<Vec<u8>> {
        let mut rx = self.rx.lock().await;
        tokio::time::timeout_at(until, rx.recv()).await.ok().flatten()
    }
}

/// Where requests to the server go: the session's UDP socket, or a stream.
enum Io<'a> {
    Udp(&'a UdpSocket, SocketAddr),
    Stream(&'a Stream),
}

impl Io<'_> {
    async fn send(&self, b: &[u8]) -> Result<(), String> {
        match self {
            Io::Udp(sock, server) => sock.send_to(b, *server).await.map(|_| ()).map_err(|e| e.to_string()),
            Io::Stream(st) => {
                st.send(b.to_vec());
                Ok(())
            }
        }
    }

    /// A packet from the server into `buf`, until `until`; other senders are skipped.
    async fn recv(&self, buf: &mut [u8], until: tokio::time::Instant) -> Option<usize> {
        match self {
            Io::Udp(sock, server) => loop {
                let (n, from) = tokio::time::timeout_at(until, sock.recv_from(buf)).await.ok()?.ok()?;
                if from == *server {
                    return Some(n);
                }
            },
            Io::Stream(st) => {
                let f = st.next(until).await?;
                let n = f.len().min(buf.len());
                buf[..n].copy_from_slice(&f[..n]);
                Some(n)
            }
        }
    }
}

/// Sends `req` (built by `make` with the current auth) and waits for its answer,
/// retrying once with fresh realm/nonce on 401/438. Other packets are ignored.
async fn transact<'b>(
    io: &Io<'_>,
    auth: &mut Option<Auth>,
    creds: (&str, &str),
    make: impl Fn(&[u8; 12], Option<&Auth>) -> Vec<u8>,
    buf: &'b mut [u8],
) -> Result<usize, String> {
    for _ in 0..3 {
        let txid: [u8; 12] = rand::random();
        let req = make(&txid, auth.as_ref());
        let mut answer = None;
        // (a stream delivers or fails by itself: no resending there, one longer wait)
        let waits: &[u64] = if matches!(io, Io::Stream(_)) { &[3000] } else { &[500, 1000, 1500] };
        'retry: for wait in waits {
            io.send(&req).await?;
            let until = tokio::time::Instant::now() + Duration::from_millis(*wait);
            loop {
                let Some(n) = io.recv(buf, until).await else { continue 'retry };
                if parse(&buf[..n]).is_some_and(|p| p.txid == txid) {
                    answer = Some(n);
                    break 'retry;
                }
            }
        }
        let n = answer.ok_or(NO_ANSWER)?;
        let p = parse(&buf[..n]).unwrap();
        if p.kind & 0x0110 == SUCCESS {
            return Ok(n);
        }
        match p.error() {
            Some(401) | Some(438) => {
                let realm = p.get(A_REALM).map(|r| String::from_utf8_lossy(r).to_string()).or_else(|| auth.as_ref().map(|a| a.realm.clone())).unwrap_or_default();
                let nonce = p.get(A_NONCE).ok_or("TURN: no nonce")?.to_vec();
                if p.error() == Some(401) && auth.as_ref().is_some_and(|a| a.nonce == nonce && a.realm == realm) {
                    return Err("TURN: wrong username or password".into());
                }
                let key = Md5::digest(format!("{}:{}:{}", creds.0, realm, creds.1).as_bytes()).to_vec();
                *auth = Some(Auth { user: creds.0.to_string(), realm, nonce, key });
            }
            Some(code) => return Err(format!("TURN error {code}")),
            None => {
                if std::env::var_os("MANYDESK_TURN_DEBUG").is_some() {
                    eprintln!("[turn] bad answer: kind {:#06x} {:02x?}", p.kind, &buf[..n.min(64)]);
                }
                return Err("TURN: bad answer".into());
            }
        }
    }
    Err("TURN: authentication failed".into())
}

impl Relay {
    /// Allocates a relayed address on `server` (its `url`) from this socket.
    pub async fn allocate(sock: &UdpSocket, server: &Server) -> Result<Relay, String> {
        let addr = resolve(&server.url).await?;
        Self::allocate_on(&Io::Udp(sock, addr), addr, None, server).await
    }

    /// Allocates over a TCP or TLS connection of its own to `server.url`.
    pub async fn allocate_stream(server: &Server) -> Result<Relay, String> {
        let st = Stream::connect(&server.url, STREAM_WAIT).await?;
        // (only a UDP relay compares packets' sender with it; on an IPv6-only network the
        // stream got there over IPv6 and there is no IPv4 address to find)
        let addr = resolve(&server.url).await.unwrap_or_else(|_| SocketAddr::from(([0, 0, 0, 0], 0)));
        Self::allocate_on(&Io::Stream(&st), addr, Some(st.clone()), server).await
    }

    async fn allocate_on(io: &Io<'_>, addr: SocketAddr, stream: Option<Arc<Stream>>, server: &Server) -> Result<Relay, String> {
        let mut auth = None;
        let mut buf = vec![0u8; 1500];
        let creds = (server.username.as_str(), server.credential.as_str());
        let n = transact(
            io,
            &mut auth,
            creds,
            |txid, a| {
                let mut m = Msg::new(ALLOCATE, txid);
                m.attr(A_TRANSPORT, &[17, 0, 0, 0]).attr(A_LIFETIME, &600u32.to_be_bytes());
                match a {
                    Some(a) => m.auth(a),
                    None => m.buf.clone(),
                }
            },
            &mut buf,
        )
        .await?;
        let p = parse(&buf[..n]).ok_or("TURN: bad answer")?;
        let relayed = p.get(A_RELAYED).and_then(parse_xor_addr).ok_or("TURN: no relayed address")?;
        let _mapped = p.get(A_MAPPED).and_then(parse_xor_addr);
        Ok(Relay { server: addr, relayed, auth: Mutex::new(auth.ok_or("TURN: no auth")?), stream })
    }

    /// How we reach the server.
    pub fn transport(&self) -> Transport {
        self.stream.as_ref().map_or(Transport::Udp, |s| s.transport)
    }

    /// How the server is reached, for the stats: "udp", "tcp", "tls", "tls+proxy"…
    pub fn via(&self) -> &'static str {
        match (self.transport(), self.stream.as_ref().is_some_and(|s| s.proxied)) {
            (Transport::Tcp, true) => "tcp+proxy",
            (Transport::Tls, true) => "tls+proxy",
            (t, _) => t.name(),
        }
    }

    /// The stream to the server, if it is not the session's UDP socket.
    pub fn stream(&self) -> Option<&Arc<Stream>> {
        self.stream.as_ref()
    }

    /// Sends `data` to `peer` through the relay (a Send indication).
    pub async fn send_to_peer(&self, sock: &UdpSocket, peer: SocketAddr, data: &[u8]) {
        let m = self.wrap(peer, data);
        match &self.stream {
            Some(st) => st.send(m),
            None => {
                let _ = sock.send_to(&m, self.server).await;
            }
        }
    }

    /// Allocates through the first of the server's addresses that answers. UDP first
    /// (`url`, then `more`, 2 s each): it shares the session's socket, the best path. After
    /// 1 s of UDP silence the TCP/TLS addresses (`streams`) start too, one after another —
    /// a network that lets no UDP out still reaches TLS on 443 — and the first relay
    /// wins (UDP still gets its first 2 s if TCP/TLS answered sooner). Only silence moves on; an answer that refuses (credentials, 437) is the
    /// result. Returns the address used; Err("") when none answered at all.
    /// `new_port_on_437`: a UDP answer 437 (this port still has an allocation there) ends
    /// it at once, so the caller can try again from another port instead of settling for
    /// TCP/TLS.
    pub async fn allocate_any(sock: &UdpSocket, server: &Server, new_port_on_437: bool) -> Result<(String, Relay), String> {
        let udp = async {
            for url in std::iter::once(&server.url).chain(&server.more).filter(|u| !u.is_empty()) {
                let one = Server { url: url.clone(), more: vec![], streams: vec![], ..server.clone() };
                match tokio::time::timeout(UDP_WAIT, Relay::allocate(sock, &one)).await {
                    Ok(Ok(r)) => return Ok((url.clone(), r)),
                    Ok(Err(e)) if e == NO_ANSWER => eprintln!("[turn] no answer from {url}"),
                    Ok(Err(e)) => return Err(e),
                    Err(_) => eprintln!("[turn] no answer from {url}"),
                }
            }
            Err(String::new())
        };
        let streams = async {
            tokio::time::sleep(STREAM_AFTER).await;
            for url in &server.streams {
                let one = Server { url: url.clone(), more: vec![], streams: vec![], ..server.clone() };
                match tokio::time::timeout(STREAM_WAIT, Relay::allocate_stream(&one)).await {
                    Ok(Ok(r)) => return Ok((url.clone(), r)),
                    // the server refused (credentials, 437): that is the answer
                    Ok(Err(e)) if e.starts_with("TURN") => return Err(e),
                    // could not reach it (blocked, reset, TLS cut by a filter): the next one
                    Ok(Err(e)) => eprintln!("[turn] {url}: {e}"),
                    Err(_) => eprintln!("[turn] no answer from {url}"),
                }
            }
            Err(String::new())
        };
        let t0 = std::time::Instant::now();
        tokio::pin!(udp, streams);
        // the first relay wins; one side's failure waits for the other's answer
        let (mut udp_done, mut streams_done) = (None, None);
        loop {
            tokio::select! {
                r = &mut udp, if udp_done.is_none() => match r {
                    Ok(x) => return Ok(x),
                    Err(e) if new_port_on_437 && e.ends_with(" 437") => return Err(e),
                    Err(e) => udp_done = Some(e),
                },
                r = &mut streams, if streams_done.is_none() => match r {
                    Ok(x) if udp_done.is_some() => return Ok(x),
                    Ok(x) => {
                        // UDP is still on its first address: it gets the rest of its time,
                        // since QUIC over a stream stalls on every loss (a network without
                        // UDP pays at most a second for this)
                        let left = UDP_WAIT.saturating_sub(t0.elapsed());
                        match tokio::time::timeout(left, &mut udp).await {
                            Ok(Ok(u)) => {
                                x.1.release(sock).await;
                                return Ok(u);
                            }
                            Ok(Err(e)) if new_port_on_437 && e.ends_with(" 437") => {
                                x.1.release(sock).await;
                                return Err(e);
                            }
                            _ => return Ok(x),
                        }
                    }
                    Err(e) => streams_done = Some(e),
                },
            }
            if let (Some(a), Some(b)) = (&udp_done, &streams_done) {
                // a refusal says more than silence
                return Err(if a.is_empty() { b.clone() } else { a.clone() });
            }
        }
    }

    async fn request(&self, sock: &UdpSocket, kind: u16, attrs: &[(u16, Vec<u8>)]) -> Result<(), String> {
        let mut auth = Some(self.auth.lock().unwrap().clone());
        let a = auth.as_ref().unwrap();
        let creds = (a.user.clone(), String::new());
        // The key is already derived; transact only needs the password for a new realm,
        // which does not change for the same server, so the derived key is reused.
        let key = a.key.clone();
        let mut buf = vec![0u8; 1500];
        let io = match &self.stream {
            Some(st) => Io::Stream(st),
            None => Io::Udp(sock, self.server),
        };
        let r = transact(
            &io,
            &mut auth,
            (&creds.0, &creds.1),
            |txid, a| {
                let mut m = Msg::new(kind, txid);
                for (t, v) in attrs {
                    m.attr(*t, v);
                }
                let mut a = a.cloned().unwrap();
                a.key = key.clone();
                m.auth(&a)
            },
            &mut buf,
        )
        .await;
        if let Some(mut a) = auth {
            a.key = key;
            *self.auth.lock().unwrap() = a;
        }
        r.map(|_| ())
    }

    /// Lets these peers' packets through the relay (IP only; ports do not matter).
    /// One request per address: a server refuses some (Cloudflare answers 403 for private,
    /// CGNAT 100.64/10, link-local and loopback ones), and one refused address fails the
    /// whole request, so a phone's CGNAT address used to leave the relay with no
    /// permission at all. Globally routable addresses go first. Ok when any was allowed.
    pub async fn permit(&self, sock: &UdpSocket, peers: &[SocketAddr]) -> Result<(), String> {
        let mut ips: Vec<SocketAddr> = vec![];
        for p in peers.iter().filter(|p| p.is_ipv4()) {
            if !ips.iter().any(|q| q.ip() == p.ip()) {
                ips.push(*p);
            }
        }
        ips.sort_by_key(|p| !routable(p.ip()));
        let mut last = Ok(());
        let mut any = false;
        for p in &ips {
            match self.request(sock, CREATE_PERMISSION, &[(A_PEER, xor_addr(*p))]).await {
                Ok(()) => any = true,
                Err(e) => last = Err(format!("{}: {e}", p.ip())),
            }
        }
        if any || ips.is_empty() {
            Ok(())
        } else {
            last
        }
    }

    /// Binds the session's channel to the chosen peer (also renews its permission).
    pub async fn bind(&self, sock: &UdpSocket, peer: SocketAddr) -> Result<(), String> {
        self.request(sock, CHANNEL_BIND, &[(A_CHANNEL_NUMBER, vec![(CHANNEL >> 8) as u8, CHANNEL as u8, 0, 0]), (A_PEER, xor_addr(peer))]).await
    }

    /// A Send indication: `data` for `peer` through the relay.
    pub fn wrap(&self, peer: SocketAddr, data: &[u8]) -> Vec<u8> {
        let mut m = Msg::new(SEND_IND, &rand::random());
        m.addr(A_PEER, peer).attr(A_DATA, data);
        m.buf
    }

    /// Peer data inside a packet from the TURN server (Data indication).
    pub fn unwrap(b: &[u8]) -> Option<(SocketAddr, std::ops::Range<usize>)> {
        unwrap(b, None)
    }
    /// A Refresh and a ChannelBind for `peer` with the current nonce (answers are read by
    /// RelaySocket; a stale nonce is picked up from the 438 answer). Also returns the
    /// ChannelBind's transaction, to know when the channel is in place.
    fn keepalive(&self, peer: SocketAddr) -> (Vec<Vec<u8>>, [u8; 12]) {
        let a = self.auth.lock().unwrap().clone();
        let mut r = Msg::new(REFRESH, &rand::random());
        r.attr(A_LIFETIME, &600u32.to_be_bytes());
        let txid: [u8; 12] = rand::random();
        let mut b = Msg::new(CHANNEL_BIND, &txid);
        b.attr(A_CHANNEL_NUMBER, &[(CHANNEL >> 8) as u8, CHANNEL as u8, 0, 0]).addr(A_PEER, peer);
        (vec![r.auth(&a), b.auth(&a)], txid)
    }

    /// Gives the allocation back (a Refresh with lifetime 0), when it is not used.
    pub async fn release(&self, sock: &UdpSocket) {
        match &self.stream {
            Some(st) => st.send(self.release_msg()),
            None => {
                let _ = sock.send_to(&self.release_msg(), self.server).await;
            }
        }
    }

    fn release_msg(&self) -> Vec<u8> {
        let a = self.auth.lock().unwrap().clone();
        let mut r = Msg::new(REFRESH, &rand::random());
        r.attr(A_LIFETIME, &0u32.to_be_bytes());
        r.auth(&a)
    }

    /// An answer from the server (not peer data).
    fn on_answer(&self, b: &[u8]) -> Answer {
        let Some(p) = parse(b) else { return Answer::Other };
        if p.kind == CHANNEL_BIND | SUCCESS {
            return Answer::Bound(p.txid);
        }
        if p.kind & 0x0110 == ERROR && p.error() == Some(438) {
            if let Some(n) = p.get(A_NONCE) {
                self.auth.lock().unwrap().nonce = n.to_vec();
                return Answer::StaleNonce;
            }
        }
        Answer::Other
    }
}

enum Answer {
    /// a ChannelBind went through (its transaction)
    Bound([u8; 12]),
    /// the nonce changed: send the keepalive again with the new one
    StaleNonce,
    Other,
}

// ---- QUIC over the relay ----

/// QUIC's socket when this end has a TURN allocation. The viewer uses it for the path it
/// chose through its own relay; the host from the start, because the viewer chooses: its
/// packets may come straight from it, through the host's relay, or from the viewer's relay
/// — each answered the way it came (whatever came through the relay goes back through it,
/// as ChannelData once the channel is bound, as Send indications until then). Until the
/// connection is up, hole punches are still answered here (an ack can get lost). Once the
/// host sees which way the viewer went, an allocation not used is given back.
pub struct RelaySocket {
    io: Arc<UdpSocket>,
    relay: Arc<Relay>,
    /// the peer on our channel, once the server confirmed it
    channel: Mutex<Option<SocketAddr>>,
    /// a ChannelBind on its way: its transaction and peer
    binding: Mutex<Option<([u8; 12], SocketAddr)>>,
    /// addresses heard from, and whether their last QUIC packet came through the relay
    ways: Mutex<Vec<(SocketAddr, bool)>>,
    /// the allocation was given back: everything goes straight
    released: AtomicBool,
    /// hole punches of this session are answered (until the connection is up)
    punch: Mutex<Option<[u8; 16]>>,
}

impl RelaySocket {
    /// The viewer's path through its own relay to `peer` (the channel already bound).
    pub fn new(io: UdpSocket, relay: Relay, peer: SocketAddr) -> Arc<RelaySocket> {
        Self::start(io, relay, Some(peer), None)
    }

    /// The host's: any way in, hole punches with `token` answered.
    pub fn serve(io: UdpSocket, relay: Relay, token: [u8; 16]) -> Arc<RelaySocket> {
        Self::start(io, relay, None, Some(token))
    }

    fn start(io: UdpSocket, relay: Relay, peer: Option<SocketAddr>, punch: Option<[u8; 16]>) -> Arc<RelaySocket> {
        let s = Arc::new(RelaySocket {
            io: Arc::new(io),
            relay: Arc::new(relay),
            channel: Mutex::new(peer),
            binding: Mutex::new(None),
            ways: Mutex::new(peer.map(|p| vec![(p, true)]).unwrap_or_default()),
            released: AtomicBool::new(false),
            punch: Mutex::new(punch),
        });
        // Allocation, permission and channel last 10 / 5 / 10 minutes: renew every 4.
        let weak = Arc::downgrade(&s);
        crate::rt::spawn(async move {
            loop {
                tokio::time::sleep(Duration::from_secs(240)).await;
                let Some(s) = weak.upgrade() else { break };
                if s.released.load(Ordering::Relaxed) {
                    break;
                }
                s.renew();
            }
        });
        s
    }

    /// Refresh, and ChannelBind for the peer on (or on its way to) our channel.
    fn renew(&self) {
        let peer = *self.channel.lock().unwrap();
        let Some(peer) = peer.or_else(|| self.binding.lock().unwrap().map(|b| b.1)) else { return };
        let (msgs, txid) = self.relay.keepalive(peer);
        if self.channel.lock().unwrap().is_none() {
            *self.binding.lock().unwrap() = Some((txid, peer));
        }
        for m in msgs {
            let _ = self.to_server(m);
        }
    }

    /// Whether what goes to `addr` goes through the relay (its last packet came that way).
    pub fn through_relay(&self, addr: SocketAddr) -> bool {
        !self.released.load(Ordering::Relaxed) && self.ways.lock().unwrap().contains(&(addr, true))
    }

    /// Host, once connected: the viewer came through our relay (a channel for it, cheaper
    /// than Send indications), or another way (the allocation is given back).
    pub fn settle(&self, peer: SocketAddr) {
        *self.punch.lock().unwrap() = None;
        if self.through_relay(peer) {
            *self.binding.lock().unwrap() = Some(([0; 12], peer));
            self.renew();
        } else if !self.released.swap(true, Ordering::SeqCst) {
            let _ = self.to_server(self.relay.release_msg());
        }
    }

    /// How the relay is reached ("udp", "tls+proxy", …).
    pub fn via(&self) -> &'static str {
        self.relay.via()
    }

    /// Sends a request or ChannelData to the server, however it is reached.
    fn to_server(&self, b: Vec<u8>) -> io::Result<()> {
        match &self.relay.stream {
            Some(st) => {
                st.send(pad4(b));
                Ok(())
            }
            None => self.io.try_send_to(&b, self.relay.server).map(|_| ()),
        }
    }

    fn send_one(&self, dest: SocketAddr, data: &[u8]) -> io::Result<()> {
        if !self.through_relay(dest) {
            return self.io.try_send_to(data, dest).map(|_| ());
        }
        if *self.channel.lock().unwrap() == Some(dest) {
            let mut b = Vec::with_capacity(data.len() + 7);
            b.extend_from_slice(&CHANNEL.to_be_bytes());
            b.extend_from_slice(&(data.len() as u16).to_be_bytes());
            b.extend_from_slice(data);
            return self.to_server(b);
        }
        self.to_server(self.relay.wrap(dest, data))
    }

    /// A packet from the server that is not peer data.
    fn server_answer(&self, b: &[u8]) {
        match self.relay.on_answer(b) {
            Answer::Bound(txid) => {
                let mut binding = self.binding.lock().unwrap();
                if let Some((t, peer)) = *binding {
                    if t == txid {
                        *self.channel.lock().unwrap() = Some(peer);
                        *binding = None;
                    }
                }
            }
            Answer::StaleNonce => self.renew(),
            Answer::Other => {}
        }
    }

    /// Unwraps a packet from the server: (peer, payload range), or None for an answer.
    fn unwrap_server(&self, b: &[u8]) -> Option<(SocketAddr, std::ops::Range<usize>)> {
        let peer = (*self.channel.lock().unwrap()).or_else(|| self.binding.lock().unwrap().map(|b| b.1));
        let r = unwrap(b, peer);
        if r.is_none() {
            self.server_answer(b);
        }
        r
    }

    /// A packet from `from` (`relayed`: through our relay): Some(len) for QUIC; hole
    /// punches are answered (the way they came) and kept away from QUIC.
    fn arrived(&self, from: SocketAddr, relayed: bool, b: &[u8]) -> bool {
        if super::net::is_mdp(b) {
            let token = *self.punch.lock().unwrap();
            if let Some(ack) = token.and_then(|t| super::net::answer(b, &t)) {
                if relayed {
                    let _ = self.to_server(self.relay.wrap(from, &ack));
                } else {
                    let _ = self.io.try_send_to(&ack, from);
                }
            }
            return false;
        }
        let mut ways = self.ways.lock().unwrap();
        if let Some(w) = ways.iter_mut().find(|w| w.0 == from) {
            w.1 = relayed;
        } else if ways.len() < 64 {
            ways.push((from, relayed));
        }
        true
    }
}

impl fmt::Debug for RelaySocket {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "RelaySocket({:?})", self.relay)
    }
}

impl Drop for RelaySocket {
    fn drop(&mut self) {
        // Free the allocation right away instead of letting it time out.
        if !self.released.load(Ordering::Relaxed) {
            let _ = self.to_server(self.relay.release_msg());
        }
    }
}

#[derive(Debug)]
struct Poller(Arc<RelaySocket>);

impl UdpPoller for Poller {
    fn poll_writable(self: Pin<&mut Self>, cx: &mut Context) -> Poll<io::Result<()>> {
        // (a stream takes everything: its queue goes out as the connection allows; the
        // UDP socket is still there for direct paths)
        self.0.io.poll_send_ready(cx)
    }
}

impl AsyncUdpSocket for RelaySocket {
    fn create_io_poller(self: Arc<Self>) -> Pin<Box<dyn UdpPoller>> {
        Box::pin(Poller(self))
    }

    fn try_send(&self, t: &Transmit) -> io::Result<()> {
        match t.segment_size {
            Some(seg) if seg < t.contents.len() => {
                for chunk in t.contents.chunks(seg) {
                    self.send_one(t.destination, chunk)?;
                }
                Ok(())
            }
            _ => self.send_one(t.destination, t.contents),
        }
    }

    fn poll_recv(&self, cx: &mut Context, bufs: &mut [IoSliceMut<'_>], meta: &mut [RecvMeta]) -> Poll<io::Result<usize>> {
        // a relay reached over TCP/TLS: its frames first, then the UDP socket (direct paths)
        if let Some(st) = &self.relay.stream {
            match self.poll_recv_stream(st, cx, bufs, meta) {
                Poll::Pending => {}
                done => return done,
            }
        }
        loop {
            let mut rb = ReadBuf::new(&mut bufs[0]);
            let from = match self.io.poll_recv_from(cx, &mut rb) {
                Poll::Ready(Ok(a)) => a,
                Poll::Ready(Err(e)) => return Poll::Ready(Err(e)),
                Poll::Pending => return Poll::Pending,
            };
            let n = rb.filled().len();
            let (addr, len, relayed) = if from == self.relay.server && self.relay.stream.is_none() {
                match self.unwrap_server(&bufs[0][..n]) {
                    Some((peer, r)) => {
                        let len = r.len();
                        bufs[0].copy_within(r, 0);
                        (peer, len, true)
                    }
                    None => continue,
                }
            } else {
                (from, n, false)
            };
            if !self.arrived(addr, relayed, &bufs[0][..len]) {
                continue;
            }
            meta[0] = RecvMeta { addr, len, stride: len, ecn: None, dst_ip: None };
            return Poll::Ready(Ok(1));
        }
    }

    fn local_addr(&self) -> io::Result<SocketAddr> {
        self.io.local_addr()
    }
}

impl RelaySocket {
    /// From the stream to the server (a relay over TCP/TLS): peer data, unwrapped.
    fn poll_recv_stream(&self, st: &Stream, cx: &mut Context, bufs: &mut [IoSliceMut<'_>], meta: &mut [RecvMeta]) -> Poll<io::Result<usize>> {
        let Ok(mut rx) = st.rx.try_lock() else {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        };
        loop {
            let f = match rx.poll_recv(cx) {
                Poll::Ready(Some(f)) => f,
                Poll::Ready(None) if self.released.load(Ordering::Relaxed) => return Poll::Pending,
                Poll::Ready(None) => return Poll::Ready(Err(io::Error::new(io::ErrorKind::BrokenPipe, "TURN connection closed"))),
                Poll::Pending => return Poll::Pending,
            };
            let Some((peer, r)) = self.unwrap_server(&f) else { continue };
            let len = r.len().min(bufs[0].len());
            if !self.arrived(peer, true, &f[r.start..r.start + len]) {
                continue;
            }
            bufs[0][..len].copy_from_slice(&f[r.start..r.start + len]);
            meta[0] = RecvMeta { addr: peer, len, stride: len, ecn: None, dst_ip: None };
            return Poll::Ready(Ok(1));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn urls_say_how_to_reach_the_server() {
        assert_eq!(parse_url("turn:t.example:3478?transport=udp").unwrap(), (Transport::Udp, "t.example".into(), 3478));
        assert_eq!(parse_url("turn:t.example:80?transport=tcp").unwrap(), (Transport::Tcp, "t.example".into(), 80));
        assert_eq!(parse_url("turns:t.example:443?transport=tcp").unwrap(), (Transport::Tls, "t.example".into(), 443));
        assert_eq!(parse_url("turns:t.example").unwrap(), (Transport::Tls, "t.example".into(), 5349));
        assert_eq!(parse_url("turn:t.example").unwrap(), (Transport::Udp, "t.example".into(), 3478));
        assert!(parse_url("stun:t.example").is_err());
    }

    #[test]
    fn stream_frames_have_their_length() {
        // STUN: 20-byte header + body; ChannelData: 4 + data, padded to 4 on a stream
        assert_eq!(frame_len([0x01, 0x01, 0x00, 0x18]), 20 + 24);
        assert_eq!(frame_len([0x40, 0x00, 0x00, 0x05]), 12);
        assert_eq!(frame_len([0x40, 0x00, 0x00, 0x08]), 12);
        assert_eq!(pad4(vec![1, 2, 3, 4, 5]).len(), 8);
        assert_eq!(pad4(vec![1, 2, 3, 4]).len(), 4);
        // padded ChannelData still unwraps to just its data
        let cd = pad4(vec![0x40, 0x00, 0x00, 0x03, 7, 8, 9]);
        let peer: SocketAddr = "203.0.113.5:4000".parse().unwrap();
        assert_eq!(unwrap(&cd, Some(peer)), Some((peer, 4..7)));
    }

    /// Network: one Cloudflare relay lets another Cloudflare relay's address in (both
    /// sides relayed: a network without UDP on one end, a symmetric NAT on the other).
    #[test]
    #[ignore = "network"]
    fn a_relay_permits_another_relay() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _ = rustls::crypto::ring::default_provider().install_default();
        rt.block_on(async {
            let server = crate::turncfg::server(crate::store::Store::default().turn).await.unwrap().unwrap();
            let sock = UdpSocket::bind("0.0.0.0:0").await.unwrap();
            let (_, a) = Relay::allocate_any(&sock, &server, false).await.unwrap();
            let tls = server.streams.iter().find(|u| u.contains(":443")).unwrap().clone();
            let b = Relay::allocate_stream(&Server { url: tls, more: vec![], streams: vec![], ..server.clone() }).await.unwrap();
            let ab = a.permit(&sock, &[b.relayed]).await;
            let ba = b.permit(&sock, &[a.relayed]).await;
            eprintln!("UDP relay {} lets {} in: {ab:?}; TLS relay lets the other in: {ba:?}", a.relayed, b.relayed);
            assert!(ab.is_ok() && ba.is_ok());
        });
    }

    /// Network: the ManyDesk relay's credentials allocate over TLS on 443 and TCP on 80
    /// (what a network without UDP gets).
    #[test]
    #[ignore = "network"]
    fn turn_allocates_over_tls_and_tcp() {
        let rt = tokio::runtime::Runtime::new().unwrap();
        let _ = rustls::crypto::ring::default_provider().install_default();
        rt.block_on(async {
            let cfg = crate::store::Store::default().turn;
            let server = crate::turncfg::server(cfg).await.unwrap().unwrap();
            for want in ["turns:", "turn:"] {
                let url = server.streams.iter().find(|u| u.starts_with(want) && (u.contains(":443") || u.contains(":80"))).expect("a stream url").clone();
                let one = Server { url: url.clone(), more: vec![], streams: vec![], ..server.clone() };
                let r = Relay::allocate_stream(&one).await.unwrap_or_else(|e| panic!("{url}: {e}"));
                eprintln!("{url} → {r:?}");
                assert!(r.relayed.port() > 0);
                // a permission works over the stream too
                let sock = UdpSocket::bind("0.0.0.0:0").await.unwrap();
                r.permit(&sock, &["8.8.8.8:4000".parse().unwrap()]).await.unwrap_or_else(|e| panic!("{url}: permission: {e}"));
                r.release(&sock).await;
            }
        });
    }

    /// MANYDESK_TEST_TURN="turn:host:3478|user|pass" cargo test turn_allocates -- --ignored
    #[test]
    #[ignore]
    fn turn_allocates() {
        let spec = std::env::var("MANYDESK_TEST_TURN").unwrap();
        let p: Vec<&str> = spec.split('|').collect();
        let server = Server { url: p[0].into(), username: p[1].into(), credential: p[2].into(), more: vec![], streams: vec![] };
        let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        rt.block_on(async {
            let sock = UdpSocket::bind("0.0.0.0:0").await.unwrap();
            let r = Relay::allocate(&sock, &server).await.unwrap();
            println!("relayed {}", r.relayed);
            r.permit(&sock, &["8.8.8.8:1".parse().unwrap(), "10.0.0.1:1".parse().unwrap()]).await.unwrap();
            // a phone's CGNAT address next to a public one: the public one is still permitted
            r.permit(&sock, &["100.64.1.2:1".parse().unwrap(), "8.8.4.4:1".parse().unwrap()]).await.unwrap();
            assert!(r.permit(&sock, &["100.64.1.2:1".parse().unwrap()]).await.is_err());
            r.bind(&sock, "8.8.8.8:5000".parse().unwrap()).await.unwrap();
            let bad = Server { credential: "wrong".into(), ..server };
            assert!(Relay::allocate(&sock, &bad).await.is_err());
        });
    }

    #[test]
    fn routable_leaves_out_what_relays_refuse() {
        for a in ["104.30.136.143", "37.61.115.101", "8.8.8.8", "100.63.255.1", "100.128.0.1"] {
            assert!(routable(a.parse().unwrap()), "{a}");
        }
        for a in ["100.64.1.2", "100.127.255.254", "10.0.0.1", "172.20.10.2", "192.168.1.5", "169.254.1.1", "127.0.0.1", "198.18.0.1", "192.0.0.8", "0.1.2.3", "224.0.0.1", "::1"] {
            assert!(!routable(a.parse().unwrap()), "{a}");
        }
    }

    #[test]
    fn xor_address_round_trip() {
        let a: SocketAddr = "203.0.113.7:50123".parse().unwrap();
        assert_eq!(parse_xor_addr(&xor_addr(a)), Some(a));
    }

    #[test]
    fn send_indication_unwraps_like_data() {
        let peer: SocketAddr = "198.51.100.2:4000".parse().unwrap();
        let mut m = Msg::new(DATA_IND, &[7; 12]);
        m.addr(A_PEER, peer).attr(A_DATA, b"hello");
        let (p, r) = unwrap(&m.buf, None).unwrap();
        assert_eq!(p, peer);
        assert_eq!(&m.buf[r], b"hello");
        let cd = [0x40, 0x00, 0, 3, b'a', b'b', b'c'];
        let (p, r) = unwrap(&cd, Some(peer)).unwrap();
        assert_eq!((p, &cd[r]), (peer, &b"abc"[..]));
    }

    #[test]
    fn integrity_matches_rfc5769_shape() {
        // MESSAGE-INTEGRITY is the last attribute and the header length counts it.
        let a = Auth { user: "u".into(), realm: "r".into(), nonce: b"n".to_vec(), key: Md5::digest(b"u:r:p").to_vec() };
        let b = Msg::new(ALLOCATE, &[1; 12]).auth(&a);
        let p = parse(&b).unwrap();
        assert_eq!(p.attrs.last().unwrap().0, A_INTEGRITY);
        assert_eq!(u16::from_be_bytes([b[2], b[3]]) as usize, b.len() - 20);
    }
}
