// Getting out of networks that only let traffic through an HTTP proxy, and of IPv6-only ones.
//
// As AnyDesk (Settings → Connection → Proxy): auto-detect (the system's proxy) by default,
// an HTTP proxy of one's own, or none. With a proxy every TCP connection ManyDesk makes —
// the signalling channels (WebSocket), the TURN relay over TLS/TCP, the HTTPS requests —
// goes through it (HTTP CONNECT, Basic auth); one the proxy refuses or never answers is
// then tried directly. UDP (the direct path, TURN over UDP) never passes a proxy: in such
// a network the relay over TLS 443 is the way through.
//
// A direct connection tries every address of the name, IPv6 and IPv4 alike, IPv6 first
// and the next one 250 ms later ("happy eyeballs", RFC 8305): on an IPv6-only network
// (NAT64/DNS64, as many mobile networks and Apple's test network) the IPv6 one gets
// through, and a broken IPv6 costs a quarter second.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Mutex, RwLock};
use std::time::{Duration, Instant};

use base64::Engine;
use serde::{Deserialize, Serialize};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;

/// Settings → Proxy.
#[derive(Serialize, Deserialize, Clone, PartialEq, Debug)]
#[serde(default)]
pub struct ProxyCfg {
    /// "auto" (the system's proxy, if it has one), "manual" or "off"
    pub mode: String,
    pub host: String,
    pub port: u16,
    pub user: String,
    pub pass: String,
}

impl Default for ProxyCfg {
    fn default() -> Self {
        ProxyCfg { mode: "auto".into(), host: String::new(), port: 8080, user: String::new(), pass: String::new() }
    }
}

/// A proxy to go through.
#[derive(Clone, Debug, PartialEq)]
pub struct Proxy {
    pub host: String,
    pub port: u16,
    pub auth: Option<(String, String)>,
    /// names reached directly (the system's exceptions, NO_PROXY)
    pub bypass: Vec<String>,
}

impl Proxy {
    /// "host:port", as shown to the user.
    pub fn addr(&self) -> String {
        hostport(&self.host, self.port)
    }

    /// Whether `host` is reached without the proxy: this computer, the local network, an
    /// exception.
    pub fn bypasses(&self, host: &str) -> bool {
        let h = host.trim_start_matches('[').trim_end_matches(']').to_ascii_lowercase();
        if h == "localhost" {
            return true;
        }
        if let Ok(ip) = h.parse::<IpAddr>() {
            if crate::mdp::net::is_private(ip) {
                return true;
            }
        }
        self.bypass.iter().any(|b| {
            let b = b.trim().to_ascii_lowercase();
            if b == "<local>" {
                return !h.contains('.') && !h.contains(':');
            }
            if b == "*" {
                return true;
            }
            let b = b.trim_start_matches('*');
            if b.starts_with('.') {
                h.ends_with(b) || h == b.trim_start_matches('.')
            } else {
                !b.is_empty() && (h == b || h.ends_with(&format!(".{b}")))
            }
        })
    }
}

fn hostport(host: &str, port: u16) -> String {
    if host.contains(':') && !host.starts_with('[') {
        format!("[{host}]:{port}")
    } else {
        format!("{host}:{port}")
    }
}

static CFG: RwLock<Option<ProxyCfg>> = RwLock::new(None);
/// The system's proxy, looked up at most every half minute.
static SYSTEM: Mutex<Option<(Instant, Option<Proxy>)>> = Mutex::new(None);
const SYSTEM_FOR: Duration = Duration::from_secs(30);

/// The settings to go by from now on (on load and on every save).
pub fn set(c: &ProxyCfg) {
    *CFG.write().unwrap() = Some(c.clone());
    *SYSTEM.lock().unwrap() = None;
}

/// The proxy to use now, if any.
pub fn current() -> Option<Proxy> {
    of(&CFG.read().unwrap().clone().unwrap_or_default())
}

/// The proxy settings `c` mean.
pub fn of(c: &ProxyCfg) -> Option<Proxy> {
    match c.mode.as_str() {
        "off" => None,
        "manual" => {
            let host = c.host.trim();
            let host = host.strip_prefix("http://").unwrap_or(host).trim_end_matches('/');
            if host.is_empty() || c.port == 0 {
                return None;
            }
            let auth = (!c.user.is_empty()).then(|| (c.user.clone(), c.pass.clone()));
            Some(Proxy { host: host.to_string(), port: c.port, auth, bypass: Vec::new() })
        }
        _ => system(),
    }
}

/// The system's own proxy (the environment's, else Windows' or macOS' settings).
pub fn system() -> Option<Proxy> {
    let mut cache = SYSTEM.lock().unwrap();
    if let Some((at, p)) = cache.as_ref() {
        if at.elapsed() < SYSTEM_FOR {
            return p.clone();
        }
    }
    let p = from_env().or_else(platform);
    *cache = Some((Instant::now(), p.clone()));
    p
}

fn from_env() -> Option<Proxy> {
    let var = |names: &[&str]| names.iter().find_map(|n| std::env::var(n).ok().filter(|v| !v.trim().is_empty()));
    let mut p = parse(&var(&["HTTPS_PROXY", "https_proxy", "ALL_PROXY", "all_proxy", "HTTP_PROXY", "http_proxy"])?)?;
    if let Some(no) = var(&["NO_PROXY", "no_proxy"]) {
        p.bypass = no.split(',').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    }
    Some(p)
}

/// "http://user:pass@host:port", "host:port" or "host" (port 80). Not SOCKS.
pub fn parse(s: &str) -> Option<Proxy> {
    let s = s.trim();
    let rest = match s.split_once("://") {
        Some(("http" | "HTTP", r)) => r,
        Some(_) => return None,
        None => s,
    };
    let rest = rest.split('/').next()?;
    let (auth, hp) = match rest.rsplit_once('@') {
        Some((a, hp)) => {
            let (u, p) = a.split_once(':').unwrap_or((a, ""));
            (Some((pct_decode(u), pct_decode(p))), hp)
        }
        None => (None, rest),
    };
    let (host, port) = if let Some(v6) = hp.strip_prefix('[') {
        let (h, after) = v6.split_once(']')?;
        (h.to_string(), after.strip_prefix(':').map_or(Some(80), |p| p.parse().ok())?)
    } else {
        match hp.rsplit_once(':') {
            Some((h, p)) => (h.to_string(), p.parse().ok()?),
            None => (hp.to_string(), 80),
        }
    };
    if host.is_empty() || port == 0 {
        return None;
    }
    Some(Proxy { host, port, auth, bypass: Vec::new() })
}

fn pct_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            if let Ok(v) = u8::from_str_radix(&s[i + 1..i + 3], 16) {
                out.push(v);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Windows: Internet Options → LAN settings → Proxy server (the current user's).
#[cfg(windows)]
fn platform() -> Option<Proxy> {
    use windows_sys::Win32::System::Registry::{RegGetValueW, HKEY_CURRENT_USER, RRF_RT_REG_DWORD, RRF_RT_REG_SZ};
    let wide = |s: &str| s.encode_utf16().chain(std::iter::once(0)).collect::<Vec<u16>>();
    let key = wide(r"Software\Microsoft\Windows\CurrentVersion\Internet Settings");
    let read_sz = |name: &str| -> Option<String> {
        let mut buf = [0u16; 2048];
        let mut len = (buf.len() * 2) as u32;
        let ok = unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), wide(name).as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr() as *mut _, &mut len) };
        if ok != 0 {
            return None;
        }
        let n = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        Some(String::from_utf16_lossy(&buf[..n]))
    };
    let mut on = 0u32;
    let mut len = 4u32;
    let ok = unsafe { RegGetValueW(HKEY_CURRENT_USER, key.as_ptr(), wide("ProxyEnable").as_ptr(), RRF_RT_REG_DWORD, std::ptr::null_mut(), &mut on as *mut u32 as *mut _, &mut len) };
    if ok != 0 || on == 0 {
        return None;
    }
    let mut p = windows_server(&read_sz("ProxyServer")?)?;
    p.bypass = read_sz("ProxyOverride").unwrap_or_default().split(';').map(|s| s.trim().to_string()).filter(|s| !s.is_empty()).collect();
    Some(p)
}

/// "host:port", or "http=h:p;https=h:p;socks=…" (one per protocol): the HTTPS one.
#[cfg_attr(not(windows), allow(dead_code))]
fn windows_server(v: &str) -> Option<Proxy> {
    if !v.contains('=') {
        return parse(v);
    }
    let of = |proto: &str| v.split(';').find_map(|e| e.trim().strip_prefix(proto).and_then(|r| r.strip_prefix('=')).map(str::to_string));
    parse(&of("https").or_else(|| of("http"))?)
}

/// macOS: System Settings → Network → Proxies (`scutil --proxy`).
#[cfg(target_os = "macos")]
fn platform() -> Option<Proxy> {
    let out = std::process::Command::new("/usr/sbin/scutil").arg("--proxy").output().ok()?;
    scutil(&String::from_utf8_lossy(&out.stdout))
}

#[cfg_attr(not(target_os = "macos"), allow(dead_code))]
fn scutil(text: &str) -> Option<Proxy> {
    let mut kv = std::collections::HashMap::new();
    let mut bypass = Vec::new();
    let mut in_exceptions = false;
    for line in text.lines() {
        let Some((k, v)) = line.split_once(" : ") else {
            in_exceptions &= !line.contains('}');
            continue;
        };
        let (k, v) = (k.trim(), v.trim());
        if k == "ExceptionsList" {
            in_exceptions = true;
        } else if in_exceptions && k.chars().all(|c| c.is_ascii_digit()) {
            bypass.push(v.to_string());
        } else {
            kv.insert(k.to_string(), v.to_string());
        }
    }
    let pick = |p: &str| -> Option<Proxy> {
        if kv.get(&format!("{p}Enable")).map(String::as_str) != Some("1") {
            return None;
        }
        let host = kv.get(&format!("{p}Proxy"))?.clone();
        let port = kv.get(&format!("{p}Port")).and_then(|v| v.parse().ok()).unwrap_or(80);
        Some(Proxy { host, port, auth: None, bypass: Vec::new() })
    };
    let mut p = pick("HTTPS").or_else(|| pick("HTTP"))?;
    p.bypass = bypass;
    Some(p)
}

#[cfg(not(any(windows, target_os = "macos")))]
fn platform() -> Option<Proxy> {
    None
}

// ---- connecting ----

/// A TCP connection to `host:port` within `wait` (each way): through the proxy if there is
/// one for it, else — or if the proxy failed — directly. Says whether it went through the
/// proxy.
pub async fn connect(host: &str, port: u16, wait: Duration) -> std::io::Result<(TcpStream, bool)> {
    connect_via(current(), host, port, wait).await
}

async fn connect_via(proxy: Option<Proxy>, host: &str, port: u16, wait: Duration) -> std::io::Result<(TcpStream, bool)> {
    if let Some(p) = proxy.filter(|p| !p.bypasses(host)) {
        match tokio::time::timeout(wait, tunnel(&p, host, port)).await {
            Ok(Ok(s)) => return Ok((s, true)),
            Ok(Err(e)) => eprintln!("[proxy] {} to {}: {e}; directly", p.addr(), hostport(host, port)),
            Err(_) => eprintln!("[proxy] {} to {}: no answer; directly", p.addr(), hostport(host, port)),
        }
    }
    let s = tokio::time::timeout(wait, direct(host, port)).await.map_err(|_| std::io::Error::new(std::io::ErrorKind::TimedOut, "no answer"))??;
    Ok((s, false))
}

/// A connection through `p` to `host:port` (HTTP CONNECT).
pub async fn tunnel(p: &Proxy, host: &str, port: u16) -> std::io::Result<TcpStream> {
    let bad = |m: String| std::io::Error::other(m);
    let mut s = direct(&p.host, p.port).await?;
    let _ = s.set_nodelay(true);
    let to = hostport(host, port);
    let mut req = format!("CONNECT {to} HTTP/1.1\r\nHost: {to}\r\nUser-Agent: ManyDesk/{}\r\nProxy-Connection: Keep-Alive\r\n", env!("CARGO_PKG_VERSION"));
    if let Some((u, pw)) = &p.auth {
        req += &format!("Proxy-Authorization: Basic {}\r\n", base64::engine::general_purpose::STANDARD.encode(format!("{u}:{pw}")));
    }
    req += "\r\n";
    s.write_all(req.as_bytes()).await?;
    // the answer's head, a byte at a time: whatever follows it is the tunnel's
    let mut head = Vec::with_capacity(256);
    let mut b = [0u8; 1];
    while !head.ends_with(b"\r\n\r\n") {
        if s.read(&mut b).await? == 0 {
            return Err(bad("the proxy closed the connection".into()));
        }
        head.push(b[0]);
        if head.len() > 16 * 1024 {
            return Err(bad("the proxy's answer is too long".into()));
        }
    }
    let line = String::from_utf8_lossy(&head);
    let status: u16 = line.split_whitespace().nth(1).and_then(|c| c.parse().ok()).unwrap_or(0);
    match status {
        200..=299 => Ok(s),
        407 => Err(bad("the proxy wants a user name and password (407)".into())),
        0 => Err(bad("not an HTTP proxy".into())),
        c => Err(bad(format!("the proxy refused ({c})"))),
    }
}

/// Every address of `host`, IPv6 and IPv4 taking turns, IPv6 first (RFC 8305 §4).
fn interleave(addrs: Vec<SocketAddr>) -> Vec<SocketAddr> {
    let (mut v6, mut v4): (Vec<_>, Vec<_>) = addrs.into_iter().partition(|a| a.is_ipv6());
    v6.dedup();
    v4.dedup();
    let mut out = Vec::with_capacity(v6.len() + v4.len());
    let (mut a, mut b) = (v6.into_iter(), v4.into_iter());
    loop {
        match (a.next(), b.next()) {
            (None, None) => return out,
            (x, y) => out.extend(x.into_iter().chain(y)),
        }
    }
}

/// A direct connection to `host:port`: the addresses tried in turn, each 250 ms after the
/// one before (or as soon as it failed), the first through wins.
pub async fn direct(host: &str, port: u16) -> std::io::Result<TcpStream> {
    let h = host.trim_start_matches('[').trim_end_matches(']');
    let addrs = interleave(tokio::net::lookup_host((h, port)).await?.collect());
    let mut left = addrs.into_iter();
    let mut tries = tokio::task::JoinSet::new();
    let mut last = std::io::Error::new(std::io::ErrorKind::NotFound, "no address");
    loop {
        if let Some(a) = left.next() {
            tries.spawn(TcpStream::connect(a));
        }
        if tries.is_empty() {
            return Err(last);
        }
        let more = left.len() > 0;
        let done = if more {
            tokio::select! {
                d = tries.join_next() => d,
                _ = tokio::time::sleep(Duration::from_millis(250)) => continue,
            }
        } else {
            tries.join_next().await
        };
        match done {
            Some(Ok(Ok(s))) => return Ok(s), // the rest are dropped (aborted) with `tries`
            Some(Ok(Err(e))) => last = e,
            _ => {}
        }
    }
}

/// An HTTP client builder set to go the same way.
pub fn http(b: reqwest::ClientBuilder) -> reqwest::ClientBuilder {
    http_via(b, current())
}

fn http_via(b: reqwest::ClientBuilder, proxy: Option<Proxy>) -> reqwest::ClientBuilder {
    let b = b.tls_backend_preconfigured(web_tls());
    match proxy {
        Some(p) => {
            let mut px = match reqwest::Proxy::all(format!("http://{}", p.addr())) {
                Ok(px) => px,
                Err(_) => return b.no_proxy(),
            };
            if let Some((u, pw)) = &p.auth {
                px = px.basic_auth(u, pw);
            }
            let bypass = p.bypass.clone();
            if !bypass.is_empty() {
                px = px.no_proxy(reqwest::NoProxy::from_string(&bypass.join(",")));
            }
            b.proxy(px)
        }
        None => b.no_proxy(),
    }
}

/// TLS for HTTPS: ring with the Mozilla roots built in, the same on every platform (reqwest's
/// own default is aws-lc with the system's verifier, which on Android needs the Java side).
fn web_tls() -> rustls::ClientConfig {
    let roots = rustls::RootCertStore { roots: webpki_roots::TLS_SERVER_ROOTS.to_vec() };
    rustls::ClientConfig::builder_with_provider(std::sync::Arc::new(rustls::crypto::ring::default_provider()))
        .with_safe_default_protocol_versions()
        .expect("ring has TLS 1.2 and 1.3")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

/// Settings → Proxy → Test: the ways out with settings `c` (an HTTPS request, and the
/// relay over TLS 443), one line each.
pub async fn test(c: ProxyCfg) -> Result<String, String> {
    let proxy = of(&c);
    let mut lines = vec![format!("Proxy: {}", proxy.as_ref().map_or("—".to_string(), |p| p.addr()))];
    let mut ok = true;
    let t0 = Instant::now();
    let https = async {
        let client = http_via(reqwest::Client::builder().timeout(Duration::from_secs(10)), proxy.clone()).build().map_err(|e| e.to_string())?;
        let res = client.get("https://cloudflare.com/cdn-cgi/trace").send().await.map_err(|e| e.to_string())?;
        let body = res.text().await.map_err(|e| e.to_string())?;
        Ok::<_, String>(body.lines().find_map(|l| l.strip_prefix("ip=")).unwrap_or("?").to_string())
    };
    match https.await {
        Ok(ip) => lines.push(format!("HTTPS: OK, {} ms (IP {ip})", t0.elapsed().as_millis())),
        Err(e) => {
            ok = false;
            lines.push(format!("HTTPS: {e}"));
        }
    }
    let t0 = Instant::now();
    match connect_via(proxy, "turn.cloudflare.com", 443, Duration::from_secs(8)).await {
        Ok((s, via)) => lines.push(format!(
            "TURN TLS 443: OK, {} ms ({}{})",
            t0.elapsed().as_millis(),
            if via { "proxy" } else { "direct" },
            match s.peer_addr() {
                Ok(a) if a.is_ipv6() && !via => ", IPv6",
                _ => "",
            }
        )),
        Err(e) => {
            ok = false;
            lines.push(format!("TURN TLS 443: {e}"));
        }
    }
    let text = lines.join("\n");
    if ok {
        Ok(text)
    } else {
        Err(text)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proxy_addresses_are_read() {
        let p = parse("http://bob:s%40cret@proxy.corp:3128/").unwrap();
        assert_eq!((p.host.as_str(), p.port), ("proxy.corp", 3128));
        assert_eq!(p.auth, Some(("bob".into(), "s@cret".into())));
        assert_eq!(parse("10.0.0.1:8080").unwrap().addr(), "10.0.0.1:8080");
        assert_eq!(parse("[fd00::1]:3128").unwrap().addr(), "[fd00::1]:3128");
        assert_eq!(parse("proxy").unwrap().port, 80);
        assert!(parse("socks5://h:1080").is_none());
        // Windows: one for all, or one per protocol
        assert_eq!(windows_server("p:81").unwrap().addr(), "p:81");
        assert_eq!(windows_server("http=a:1;https=b:2;socks=c:3").unwrap().addr(), "b:2");
        assert_eq!(windows_server("http=a:1").unwrap().addr(), "a:1");
    }

    #[test]
    fn macos_settings_are_read() {
        let text = "<dictionary> {\n  ExceptionsList : <array> {\n    0 : *.local\n    1 : 169.254/16\n  }\n  FTPPassive : 1\n  HTTPEnable : 1\n  HTTPPort : 8080\n  HTTPProxy : web.corp\n  HTTPSEnable : 1\n  HTTPSPort : 3128\n  HTTPSProxy : secure.corp\n}\n";
        let p = scutil(text).unwrap();
        assert_eq!(p.addr(), "secure.corp:3128");
        assert_eq!(p.bypass, vec!["*.local", "169.254/16"]);
        assert!(scutil("<dictionary> {\n  HTTPEnable : 0\n}\n").is_none());
    }

    #[test]
    fn some_names_go_around_the_proxy() {
        let p = Proxy { host: "p".into(), port: 1, auth: None, bypass: vec!["<local>".into(), "*.corp.example".into(), "intranet".into()] };
        assert!(p.bypasses("localhost") && p.bypasses("192.168.1.5") && p.bypasses("printer"));
        assert!(p.bypasses("a.corp.example") && p.bypasses("wiki.intranet"));
        assert!(!p.bypasses("turn.cloudflare.com") && !p.bypasses("8.8.8.8"));
    }

    #[test]
    fn ipv6_goes_first_and_takes_turns() {
        let a: Vec<SocketAddr> = ["1.1.1.1:1", "[::1]:1", "2.2.2.2:1", "3.3.3.3:1", "[::2]:1"].iter().map(|s| s.parse().unwrap()).collect();
        let o: Vec<String> = interleave(a).iter().map(|a| a.to_string()).collect();
        assert_eq!(o, ["[::1]:1", "1.1.1.1:1", "[::2]:1", "2.2.2.2:1", "3.3.3.3:1"]);
    }

    /// A name with an IPv4 address that refuses and an IPv6 one that answers (as an
    /// IPv6-only network): the IPv6 one is reached.
    #[tokio::test]
    async fn the_address_that_answers_wins() {
        let Ok(l) = tokio::net::TcpListener::bind("[::1]:0").await else { return }; // no IPv6 here
        let port = l.local_addr().unwrap().port();
        tokio::spawn(async move { while l.accept().await.is_ok() {} });
        let s = direct("localhost", port).await.unwrap();
        assert!(s.peer_addr().unwrap().is_ipv6());
        // and an IPv6 literal, bracketed as in a URL
        assert!(direct("[::1]", port).await.is_ok());
    }

    /// A proxy here (CONNECT only) gets us to a server here; one that wants a password
    /// says so.
    #[tokio::test]
    async fn connect_goes_through_the_proxy() {
        use tokio::net::TcpListener;
        let server = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let sport = server.local_addr().unwrap().port();
        tokio::spawn(async move {
            let (mut s, _) = server.accept().await.unwrap();
            s.write_all(b"hello").await.unwrap();
        });
        let proxy = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let pport = proxy.local_addr().unwrap().port();
        tokio::spawn(async move {
            loop {
                let (mut c, _) = proxy.accept().await.unwrap();
                tokio::spawn(async move {
                    let mut head = Vec::new();
                    let mut b = [0u8; 1];
                    while !head.ends_with(b"\r\n\r\n") {
                        c.read_exact(&mut b).await.unwrap();
                        head.push(b[0]);
                    }
                    let head = String::from_utf8(head).unwrap();
                    if !head.contains("Proxy-Authorization: Basic Ym9iOnB3") {
                        c.write_all(b"HTTP/1.1 407 Proxy Authentication Required\r\n\r\n").await.unwrap();
                        return;
                    }
                    let to = head.split_whitespace().nth(1).unwrap().to_string();
                    let mut up = TcpStream::connect(to).await.unwrap();
                    c.write_all(b"HTTP/1.1 200 Connection established\r\n\r\n").await.unwrap();
                    let _ = tokio::io::copy_bidirectional(&mut c, &mut up).await;
                });
            }
        });
        let mut p = Proxy { host: "127.0.0.1".into(), port: pport, auth: None, bypass: vec![] };
        let e = tunnel(&p, "127.0.0.1", sport).await.unwrap_err();
        assert!(e.to_string().contains("407"), "{e}");
        p.auth = Some(("bob".into(), "pw".into()));
        let mut s = tunnel(&p, "127.0.0.1", sport).await.unwrap();
        let mut got = [0u8; 5];
        s.read_exact(&mut got).await.unwrap();
        assert_eq!(&got, b"hello");
    }
}
