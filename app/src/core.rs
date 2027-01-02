// Everything between the network and the UI: the connect-by-ID handshake (both roles),
// sessions, the request queue, presence, chat, files and clipboard. Runs on the UI thread
// (cheap work only); network and media live on the runtime and decoder threads.
// Wire-compatible with the web builds' app.js.
use std::collections::{HashMap, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use crate::audio::{Mic, Player};
use crate::bus::{self, Msg};
use crate::fm::{self, FileManager, Pane, Transfer};

mod actions;
mod clip;
mod display;
mod term;
mod tunnel;
pub use actions::{DrawStroke, Reconnect};
pub use tunnel::Tunnel;
use crate::i18n::{t, tf};
use crate::input::Input;
use crate::mdp::{Media, Peer, Session};
use crate::media::capture::Screen;
use crate::store::{LogEntry, Permissions};
use crate::platform::perms::{self, Perms};
use crate::quality::{Mode, Quality};
use crate::rendezvous::Rendezvous;
use crate::rv::{self, Key};
use crate::store::{self, Store};
use crate::video::Feed;
use crate::media::camera::Camera;

pub const MAX_HOST: usize = 5;
/// Unattended password: at most this many wrong proofs within the window, across sessions.
/// How long the requests of known devices are remembered (a signed one is good for
/// ident::MAX_SKEW_MS either way): anyone who knows our ID can read and repeat them.
const REPLAY_WINDOW: Duration = Duration::from_secs(25 * 60);
const REQUEST_SECS: u64 = 60;
const PRESENCE_EVERY: Duration = Duration::from_secs(45);
/// Phones: the view asked for is at least this many pixels each way.
const PHONE_MIN_VIEW: u32 = 1920;
/// Phones: the picture sizes asked for as the pinch zoom grows (times the stage).
const ZOOM_STEPS: [f32; 5] = [1.0, 1.5, 2.0, 3.0, 4.0];
/// The smallest zoom step that covers zoom `z` (a little under a step still counts).
fn zoom_step(z: f32) -> f32 {
    ZOOM_STEPS.iter().copied().find(|s| *s >= z - 0.05).unwrap_or(ZOOM_STEPS[ZOOM_STEPS.len() - 1])
}

/// A new zoom step is asked for once the fingers have held still this long.
const ZOOM_SETTLE: Duration = Duration::from_millis(300);
const PRESENCE_FRESH: Duration = Duration::from_secs(100);
pub const VIEWER_COLORS: [[u8; 3]; 5] = [[230, 57, 70], [42, 157, 143], [69, 123, 157], [244, 162, 97], [131, 56, 236]];

pub fn platform() -> &'static str {
    if cfg!(target_os = "macos") {
        "darwin"
    } else if cfg!(windows) {
        "win32"
    } else if cfg!(target_os = "android") {
        "android"
    } else if cfg!(target_os = "ios") {
        "ios"
    } else {
        "linux"
    }
}

pub fn os_name(p: &str) -> &'static str {
    match p {
        "darwin" => "macOS",
        "win32" => "Windows",
        "linux" => "Linux",
        "android" => "Android",
        "ios" => "iOS",
        _ => "",
    }
}

pub fn hostname() -> String {
    // a phone's host name is "localhost": its model says more
    #[cfg(target_os = "android")]
    if let Some(m) = crate::android::device_name() {
        return m;
    }
    gethostname::gethostname().to_string_lossy().trim_end_matches(".local").chars().take(60).collect()
}

fn is_hex64(s: &str) -> bool {
    s.len() == 64 && s.chars().all(|c| c.is_ascii_hexdigit())
}

pub struct Toast {
    pub text: String,
    pub error: bool,
    pub until: Instant,
    pub path: Option<PathBuf>,
}

#[derive(Clone)]
pub struct ChatLine {
    pub mine: bool,
    pub text: String,
    /// local time, "HH:MM"
    pub time: String,
}

fn hhmm() -> String {
    chrono::Local::now().format("%H:%M").to_string()
}

#[derive(Default)]
pub struct Chat {
    pub lines: Vec<ChatLine>,
    pub open: bool,
    pub unread: usize,
    pub input: String,
}

impl Chat {
    fn receive(&mut self, text: &str) {
        self.lines.push(ChatLine { mine: false, text: text.chars().take(4000).collect(), time: hhmm() });
        if !self.open {
            self.unread += 1;
        }
    }
}

/// The file now arriving over a session (recv.rs writes it).
struct Incoming {
    id: String,
    /// a file manager batch (no toast per file)
    batch: Option<String>,
}

// ---------------------------------------------------------------- viewer tabs ---

/// What a session is for (AnyDesk: a desktop session, or File Transfer on its own; RustDesk
/// adds a terminal one). The request says it; the host then shows no picture and allows only
/// what that mode needs.
#[derive(PartialEq, Clone, Copy, Default, Debug)]
pub enum SessMode {
    #[default]
    Desktop,
    Files,
    Terminal,
}

impl SessMode {
    pub fn as_str(self) -> &'static str {
        match self {
            SessMode::Desktop => "desktop",
            SessMode::Files => "files",
            SessMode::Terminal => "terminal",
        }
    }

    pub fn parse(s: &str) -> Self {
        match s {
            "files" => SessMode::Files,
            "terminal" => SessMode::Terminal,
            _ => SessMode::Desktop,
        }
    }

    /// What of `p` a session of this mode gets.
    pub fn mask(self, p: Permissions) -> Permissions {
        match self {
            SessMode::Desktop => p,
            SessMode::Files => Permissions { files: p.files, ..Permissions::NONE },
            SessMode::Terminal => Permissions { terminal: p.terminal, ..Permissions::NONE },
        }
    }
}

#[derive(PartialEq, Clone)]
pub enum TabState {
    Requesting,
    Waiting,
    Accepted,
    Live,
    Failed(String),
}

struct ViewerHs {
    topic: String,
    key: Key,
    host_peer: Option<String>,
    deadline: Instant,
    /// the certificate the request committed to (rv::commitment); taken when the offer comes
    identity: Option<crate::mdp::tls::Identity>,
}

pub struct Tab {
    pub key: u32,
    pub peer_id: String,
    pub label: String,
    /// the name the computer gives itself (kept in the recent list; `label` may be the
    /// name given here instead)
    pub remote_name: String,
    /// the tile shows the host's wallpaper (it sent one): no frame of the session instead
    pub wallpaper: bool,
    pub os: String,
    pub state: TabState,
    pub sas: String,
    /// the other side is older and did not take part in the commitment: the code proves little
    pub sas_weak: bool,
    hs: Option<ViewerHs>,
    /// what the host's identity key says (ident.rs), once its offer came; and the key
    pub ident: Option<crate::ident::Check>,
    pub host_idk: Option<String>,
    /// the request, until a rendezvous channel is up to carry it
    outbox: Option<Value>,
    pub sid: Option<u32>,
    pub feed: Option<Arc<Feed>>,
    /// what the host lets us do
    pub remote: Permissions,
    /// the host asks for the unattended-access password
    pub auth: Option<AuthAsk>,
    live_since: Option<Instant>,
    pub remote_mic: bool,
    pub player: Option<Arc<Player>>,
    pub mic: Option<Mic>,
    pub mic_error: bool,
    pub cams: Cams,
    pub chat: Chat,
    pub quality: Mode,
    pub stats: String,
    stats_prev: Option<(u64, Instant)>,
    pub sent_view: (u32, u32),
    /// Phones, as AnyDesk: the whole screen always comes, and the pinch zoom and pans are
    /// the phone's own (instant, never stale). Zoomed in, the picture is asked for this
    /// many times the stage's size (a step: each new size is a keyframe), once the
    /// fingers have held still — and one waiting for that.
    pub view_zoom: f32,
    pub view_zoom_want: Option<(f32, Instant)>,
    incoming: Option<Incoming>,
    /// the remote screen as drawn (None until the first picture)
    pub video: Option<crate::video::View>,
    thumb_saved: bool,
    /// the host's displays and the one shown (switchable from the toolbar)
    pub screens: Vec<RemoteScreen>,
    pub screen: Option<u32>,
    /// the resolutions of the display shown (Actions → Resolution)
    pub modes: Option<display::RemoteModes>,
    /// the remote shell, and whether its window is up (instead of the picture)
    pub term: Option<term::TermView>,
    pub term_open: bool,
    /// desktop, or a file transfer / terminal session without the picture
    pub mode: SessMode,
    /// how the remote picture sits in the stage, and the scroll offset (points) in 1:1
    pub view: ViewMode,
    pub pan: egui::Vec2,
    /// the file manager (both disks side by side)
    pub fm: FileManager,
    /// the host's screen is blacked out for the people there
    pub privacy: bool,
    pub lock_on_end: bool,
    /// the remote computer restarts: reconnect when it is back
    pub reconnect: Option<Reconnect>,
    /// keyboard: send characters (layout of this computer) instead of physical keys
    pub kbd_text: bool,
    /// why no picture arrives (from the host), shown on the connecting card
    pub no_picture: Option<String>,
    /// a Windows host: whether its input reaches windows run as administrator (None: not
    /// a Windows host, or an older one), and a Request elevation waiting for the answer
    pub elev: Option<bool>,
    pub elev_wait: bool,
    /// the host shows its secure desktop (UAC prompt, lock screen): the picture stops
    pub secure: bool,
    /// the host's pointer when it is sent apart from the picture: where (0..1 on the
    /// display; None while it is elsewhere) and its look (`shape_gen` counts changes)
    pub pointer: Option<(f32, f32)>,
    pub pointer_shape: Option<RemoteCursor>,
    pub pointer_gen: u32,
}

/// A session's cameras (AnyDesk's video call): ours while it is on, and the other side's
/// picture while theirs is.
#[derive(Default)]
pub struct Cams {
    pub mine: Option<Camera>,
    /// the other side's camera is on
    pub remote: bool,
    /// its decoder, shared with the session's media callback
    pub feed: Arc<Mutex<Option<Arc<Feed>>>>,
    pub texture: Option<egui::TextureHandle>,
}

impl Cams {
    /// The other side's camera went off (or the session ended).
    fn remote_off(&mut self) {
        self.remote = false;
        if let Some(f) = self.feed.lock().unwrap().take() {
            f.stop();
        }
        self.texture = None;
    }
}

/// The host's pointer image; size and hot spot in the host display's pixels.
pub struct RemoteCursor {
    pub image: egui::ColorImage,
    pub size: egui::Vec2,
    pub hot: egui::Vec2,
}

#[derive(Clone, Copy, PartialEq)]
pub enum ViewMode {
    /// the whole screen, aspect kept (letterboxed)
    Fit,
    /// one remote pixel per local pixel, scrolled
    Actual,
    /// fills the stage, aspect ignored
    Stretch,
}

impl ViewMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ViewMode::Fit => "fit",
            ViewMode::Actual => "actual",
            ViewMode::Stretch => "stretch",
        }
    }
}

/// Viewer: the host's password prompt (unattended access).
#[derive(Default)]
pub struct AuthAsk {
    pub nonce: String,
    pub salt: String,
    pub totp: bool,
    pub password: String,
    pub code: String,
    pub remember: bool,
    /// ask the host to trust this device (TOTP: no code next time)
    pub trust: bool,
    /// the host trusts this device already: the code is not asked
    pub trusted: Option<String>,
    pub error: String,
    /// a proof is on its way (deriving the key takes a moment)
    pub busy: bool,
    /// the remembered key was tried already
    tried_saved: bool,
}

/// Host: a session that waits for the unattended-access password.
pub struct AuthWait {
    nonce: String,
    tries: u8,
    since: Instant,
}

/// One of the host's displays, as the viewer knows it.
#[derive(Clone)]
pub struct RemoteScreen {
    pub id: u32,
    pub name: String,
    pub width: u32,
    pub height: u32,
}

// ------------------------------------------------------------------ host side ---

/// What the viewer's and the host's identity keys sign (ident.rs).
const REQ_CTX: &str = "manydesk-req-v1";
const OFFER_CTX: &str = "manydesk-offer-v1";
/// The request again, with the viewer's commitment to its certificate (rv::commitment):
/// "vc" and its signature "vsig". Apart from REQ_CTX, which older hosts check.
const COMMIT_CTX: &str = "manydesk-req-v2";

#[derive(Clone)]
pub struct Request {
    reply: String,
    key: Key,
    peer: String,
    pub name: String,
    pub os: String,
    pub from: String,
    native: bool,
    /// the viewer can show and send a camera picture
    pub cam: bool,
    /// what the viewer asked for
    pub mode: SessMode,
    /// unattended access: the session already started for this request (waiting for
    /// either the password or the Accept button)
    host_key: Option<u32>,
    pub at: Instant,
    /// the viewer's identity key, when it signed the request (ident.rs); None from
    /// ManyDesk before 0.26
    pub idk: Option<String>,
    /// the viewer's commitment to its certificate, signed by `idk`; None from ManyDesk
    /// before 0.31.7. With it, only the holder of `idk` can use this request.
    commit: Option<String>,
}

impl Host {
    /// How long this viewer has been in (zero before).
    pub fn live_for(&self) -> Duration {
        self.live_since.map(|t| t.elapsed()).unwrap_or_default()
    }
}

#[derive(PartialEq)]
pub enum HostState {
    Starting,
    Offered,
    Live,
}

pub struct Host {
    /// the viewer's receive rate (bits/s) and when it said so
    rx_rate: Option<(f64, Instant)>,
    pub key: u32,
    pub req: Request,
    pub perms: Permissions,
    /// Some while the viewer has not proven the password yet (unattended access)
    pub auth: Option<AuthWait>,
    pub unattended: bool,
    live_since: Option<Instant>,
    pub color: [u8; 3],
    hs_topic: Option<String>,
    hs_deadline: Instant,
    pub sid: Option<u32>,
    pub state: HostState,
    pub sas: String,
    /// the viewer is older and committed to nothing: the code proves little
    pub sas_weak: bool,
    pub chat: Chat,
    quality: Quality,
    src: (u32, u32),
    /// the part of the display a zoomed phone shows (roi.rs); None: all of it
    region: Option<[f64; 4]>,
    last_tick: Instant,
    pub stats: String,
    stats_prev: Option<(u64, Instant)>,
    incoming: Option<Incoming>,
    pub remote_mic: bool,
    pub player: Option<Arc<Player>>,
    pub mic: Option<Mic>,
    pub cams: Cams,
    /// where this viewer last pointed on the shared screen (for the host overlay)
    pub pointer: Option<Pointer>,
    /// the display this viewer is shown
    pub screen: Option<Screen>,
    /// downloads the viewer is taking from the file manager, by batch (set to stop one)
    fm_cancel: HashMap<String, Arc<AtomicBool>>,
    /// shells the viewer opened (Actions → Terminal), by its id
    terms: HashMap<u32, term::HostTerm>,
    pub privacy: bool,
    lock_on_end: bool,
    /// the viewer's whiteboard strokes on this screen
    pub strokes: Vec<DrawStroke>,
    /// "no picture" was reported for this session (capture never produced a frame)
    no_picture_sent: bool,
    /// what this viewer was last told about the secure desktop
    secure_sent: bool,
}

/// A viewer's pointer on the host's screen, in monitor points.
#[derive(Clone, Copy)]
pub struct Pointer {
    pub x: f32,
    pub y: f32,
    /// "move", "down", "scroll" or "key": what the label says the viewer is doing
    pub kind: &'static str,
    pub at: Instant,
    pub click: Option<Instant>,
}

// ------------------------------------------------------------------------ core ---

type Registry = Arc<Mutex<HashMap<u32, Arc<Session>>>>;

pub struct Core {
    pub store: Store,
    pub rv: Arc<Rendezvous>,
    pub rv_status: (usize, usize),
    my_topic: String,
    pub name: String,
    sessions: Registry,
    next: u32,
    pub tabs: Vec<Tab>,
    pub active: Option<u32>,
    pub hosts: Vec<Host>,
    pub pending: Option<Request>,
    pub queue: VecDeque<Request>,
    presence: HashMap<String, (Instant, bool)>,
    presence_topic: String,
    presence_key: Key,
    last_poll: Option<Instant>,
    pong_log: HashMap<String, Instant>,
    pong_window: (Instant, u32),
    pub perms: Perms,
    perms_checked: Instant,
    pub toasts: Vec<Toast>,
    pub input: std::sync::Arc<Input>,
    /// a Request elevation is waiting for the person here to answer UAC
    elevating: bool,
    pub screens: Vec<Screen>,
    pub screen: Option<u32>,
    clip_last: String,
    pub capture_tab: Option<u32>,
    /// privacy mode active on this computer (some viewer asked for it)
    pub privacy_on: bool,
    /// switch sides: our offer (token, tab, when), and the tab to close once reversed
    switch_offer: Option<(String, u32, Instant)>,
    switch_close_tab: Option<u32>,
    /// failed unattended password proofs (when), across sessions: the 3 tries of one
    /// session must not reset by simply asking again
    auth_fails: crate::auth::Limiter,
    /// reply topics of known devices' requests and when they came (REPLAY_WINDOW)
    known_reqs: VecDeque<(String, Instant)>,
    /// by session: who writes the files it receives (recv.rs), and the batches that failed
    writers: HashMap<u32, crate::recv::Writer>,
    rx_failed: HashMap<(u32, String), String>,
    /// While the session view is drawn, closes wait here: the view holds the tab's index,
    /// and removing the tab under it panicked (index out of bounds) on Disconnect.
    hold_close: Option<Vec<u32>>,
    /// viewer: TCP tunnels into the sessions
    pub tunnels: Vec<Tunnel>,
    next_tunnel: u32,
    /// viewer: the key derived for a tab's password prompt, kept until the host says ok
    auth_keys: HashMap<u32, String>,
    /// direct IP: the address asked who it is, and since when
    ip_wait: Option<(std::net::IpAddr, String, SessMode, Instant)>,
    /// host: displays whose resolution a viewer changed, and their mode before
    mode_orig: HashMap<u32, crate::platform::display::Mode>,
    /// host: the virtual display a viewer added (gone with the last session)
    vdisplay: Option<crate::platform::vdisplay::VDisplay>,
    /// the LAN was last asked who is there
    lan_scan: Instant,
}

impl Core {
    pub fn new() -> Self {
        let store = Store::load();
        crate::i18n::set(&store.lang);
        let rv = Rendezvous::new(bus::emitter());
        rv.start();
        let my_topic = rv::topic_for_id(&store.my_id);
        rv.subscribe(&my_topic, true);
        let (presence_key, _) = rv::new_session_key();
        let presence_topic = rv::random_topic();
        rv.subscribe(&presence_topic, false);
        // The ID keys are slow to derive (PBKDF2): warm them up off the UI thread.
        let ids: Vec<String> = std::iter::once(store.my_id.clone()).chain(store.recent.iter().map(|r| r.id.clone())).collect();
        crate::rt::spawn_blocking(move || {
            for id in ids {
                rv::key_for_id(&id);
            }
        });
        clip::start_watch();
        crate::lan::start(rv.clone(), &store.my_id, &hostname(), platform(), store.lan_visible);
        let mut core = Core {
            store,
            rv,
            rv_status: (0, 0),
            my_topic,
            name: hostname(),
            sessions: Default::default(),
            next: 0,
            tabs: Vec::new(),
            active: None,
            hosts: Vec::new(),
            pending: None,
            queue: VecDeque::new(),
            presence: HashMap::new(),
            presence_topic,
            presence_key,
            last_poll: None,
            pong_log: HashMap::new(),
            pong_window: (Instant::now(), 0),
            perms: perms::status(),
            perms_checked: Instant::now(),
            toasts: Vec::new(),
            input: std::sync::Arc::new(Input::new()),
            elevating: false,
            screens: Vec::new(),
            screen: None,
            clip_last: String::new(),
            capture_tab: None,
            privacy_on: false,
            switch_offer: None,
            switch_close_tab: None,
            auth_fails: Default::default(),
            known_reqs: VecDeque::new(),
            writers: HashMap::new(),
            rx_failed: HashMap::new(),
            hold_close: None,
            tunnels: Vec::new(),
            next_tunnel: 0,
            auth_keys: HashMap::new(),
            ip_wait: None,
            mode_orig: HashMap::new(),
            vdisplay: None,
            lan_scan: Instant::now(),
        };
        // Test hook: MANYDESK_NOTHUMBS=1 skips the display pictures (two instances on one Mac
        // would otherwise hold ScreenCaptureKit up for each other).
        core.refresh_screens(std::env::var_os("MANYDESK_NOTHUMBS").is_none());
        core
    }

    fn next_id(&mut self) -> u32 {
        self.next += 1;
        self.next
    }

    pub fn toast(&mut self, text: impl Into<String>, error: bool) {
        self.toasts.push(Toast { text: text.into(), error, until: Instant::now() + Duration::from_secs(if error { 12 } else { 5 }), path: None });
    }

    fn send(&self, topic: &str, key: &Key, mut obj: Value) {
        obj["ts"] = json!(rv::now_ms());
        let content = rv::seal(key, &obj);
        let (rv, topic) = (self.rv.clone(), topic.to_string());
        crate::rt::spawn(async move {
            rv.publish(&topic, &content).await;
        });
    }

    fn session(&self, sid: Option<u32>) -> Option<Arc<Session>> {
        self.sessions.lock().unwrap().get(&sid?).cloned()
    }

    fn ctl(&self, sid: Option<u32>, msg: Value) {
        if let Some(s) = self.session(sid) {
            let text = msg.to_string();
            crate::rt::spawn(async move {
                let _ = s.send_text(false, &text).await;
            });
        }
    }

    /// `thumbs`: also take a picture of every display (for the Share page's picker). Only
    /// when no session is starting: on macOS the capture goes through ScreenCaptureKit and
    /// holds it up — a stream started meanwhile misses its timeout and falls back to the
    /// slow software path.
    pub fn refresh_screens(&mut self, thumbs: bool) {
        // The list is cheap; the thumbnails come later from a thread.
        let old = std::mem::take(&mut self.screens);
        self.screens = crate::media::capture::screens(false);
        for s in &mut self.screens {
            s.thumb = old.iter().find(|o| o.id == s.id).map(|o| o.thumb.clone()).unwrap_or_default();
        }
        static BUSY: AtomicBool = AtomicBool::new(false);
        if thumbs && !BUSY.swap(true, Ordering::SeqCst) {
            std::thread::spawn(|| {
                let t0 = Instant::now();
                let list = crate::media::capture::screens(true);
                crate::perf::add("thumbs", t0.elapsed());
                if std::env::var_os("MANYDESK_PERF").is_some() {
                    eprintln!("[perf] screen thumbnails took {:?}", t0.elapsed());
                }
                BUSY.store(false, Ordering::SeqCst);
                bus::emit("screens:thumbs", json!(list));
            });
        }
        if self.screen.is_none_or(|id| !self.screens.iter().any(|s| s.id == id)) {
            self.screen = self.screens.first().map(|s| s.id);
        }
    }

    /// "online" | "busy" | "offline" | "checking" (right after a ping round).
    pub fn presence_of(&self, id: &str) -> &'static str {
        if let Some((at, busy)) = self.presence.get(id) {
            if at.elapsed() < PRESENCE_FRESH {
                return if *busy { "busy" } else { "online" };
            }
        }
        if self.last_poll.is_some_and(|t| t.elapsed() < Duration::from_secs(7)) {
            "checking"
        } else {
            "offline"
        }
    }

    pub fn tab(&mut self, key: u32) -> Option<&mut Tab> {
        self.tabs.iter_mut().find(|t| t.key == key)
    }

    // ---------------------------------------------------------- per frame ---

    pub fn tick(&mut self, rx: &std::sync::mpsc::Receiver<Msg>) {
        while let Ok(m) = rx.try_recv() {
            match m {
                Msg::Event(name, v) => self.on_event(name, v),
                Msg::File(sid, data) => self.on_file_bytes(sid, data),
                Msg::Received(sid, d) => self.on_received(sid, d),
            }
        }
        let now = Instant::now();
        // a session is on, on either side: the computer and its display stay awake
        // (platform::hold_display). The viewer's too: one who only watches touches nothing,
        // and its idle timer put it to sleep in the middle of the session.
        crate::platform::hold_display(self.hosts.iter().any(|h| h.live_since.is_some()) || self.tabs.iter().any(|t| t.state == TabState::Live));
        // Requests wait for the first rendezvous channel (e.g. right after start), or go
        // over the LAN alone to a computer that is there.
        for i in 0..self.tabs.len() {
            if self.rv_status.0 > 0 || crate::lan::knows(&self.tabs[i].peer_id) {
                if let Some(req) = self.tabs[i].outbox.take() {
                    let id = self.tabs[i].peer_id.clone();
                    self.send(&rv::topic_for_id(&id), &rv::key_for_id(&id), req);
                    self.tabs[i].state = TabState::Waiting;
                    if let Some(hs) = self.tabs[i].hs.as_mut() {
                        hs.deadline = now + Duration::from_secs(75);
                    }
                }
            }
        }
        self.tick_reconnect();
        self.update_clip_active();
        if self.lan_scan.elapsed() > Duration::from_secs(15) {
            self.lan_scan = now;
            crate::lan::scan();
        }
        if self.ip_wait.as_ref().is_some_and(|(_, _, _, at)| at.elapsed() > Duration::from_secs(4)) {
            let (ip, _, _, _) = self.ip_wait.take().unwrap();
            self.toast(tf("lan.noAnswer", &[("ip", &ip.to_string())]), true);
        }
        // Viewer handshakes that got no answer.
        for i in 0..self.tabs.len() {
            if self.tabs[i].hs.as_ref().is_some_and(|h| h.host_peer.is_none() && now > h.deadline) {
                self.end_handshake(i);
                self.tabs[i].state = TabState::Failed(t("req.timeout"));
            }
        }
        // Hosts whose offer was never answered.
        let stale: Vec<u32> = self.hosts.iter().filter(|h| h.state != HostState::Live && now > h.hs_deadline).map(|h| h.key).collect();
        for k in stale {
            let name = self.hosts.iter().find(|h| h.key == k).map(|h| h.req.name.clone()).unwrap_or_default();
            self.toast(format!("{name}: {}", t("err.noAnswer")), true);
            self.close_host(k, false);
        }
        // The request prompt times out (counts as Decline).
        if self.pending.as_ref().is_some_and(|r| r.at.elapsed() > Duration::from_secs(REQUEST_SECS)) {
            if self.pending.as_ref().is_some_and(|r| r.host_key.is_some()) {
                self.pending = None; // the session keeps waiting for the password
                self.show_next();
            } else {
                self.decide(false, Permissions::NONE);
            }
        }
        // Unattended sessions that never got the password.
        let unproven: Vec<u32> = self.hosts.iter().filter(|h| h.auth.as_ref().is_some_and(|a| a.since.elapsed() > Duration::from_secs(180))).map(|h| h.key).collect();
        for k in unproven {
            self.close_host(k, true);
        }
        if self.last_poll.is_none_or(|t| t.elapsed() > PRESENCE_EVERY) && self.rv_status.0 > 0 {
            self.poll_presence();
        }
        if self.perms_checked.elapsed() > Duration::from_secs(3) {
            self.perms = perms::status();
            self.perms_checked = now;
        }
        // a session is over: its writer ends (and deletes a file that came only in part)
        if !self.writers.is_empty() || !self.rx_failed.is_empty() {
            let open = self.sessions.lock().unwrap();
            self.writers.retain(|sid, _| open.contains_key(sid));
            self.rx_failed.retain(|(sid, _), _| open.contains_key(sid));
        }
        self.update_stats();
        self.toasts.retain(|t| t.until > now);
    }

    fn on_event(&mut self, name: &str, v: Value) {
        match name {
            "rv:status" => self.rv_status = (v["connected"].as_u64().unwrap_or(0) as usize, v["total"].as_u64().unwrap_or(0) as usize),
            "rv:message" => self.on_rv(v),
            "mdp" => {
                if std::env::var_os("MANYDESK_DEBUG").is_some() && v["ev"]["e"] != "ctl" {
                    eprintln!("[mdp] {v}");
                }
                self.on_mdp(v["sid"].as_u64().unwrap_or(0) as u32, &v["ev"])
            }
            "viewer:ready" => self.on_viewer_ready(v),
            "host:offered" => self.on_host_offered(v),
            "clip" => self.on_local_clipboard(v["text"].as_str().unwrap_or(""), v["html"].as_str()),
            "screens:thumbs" => {
                for t in serde_json::from_value::<Vec<Screen>>(v).unwrap_or_default() {
                    if let Some(s) = self.screens.iter_mut().find(|s| s.id == t.id) {
                        s.thumb = t.thumb;
                    }
                }
            }
            "viewer:authkey" => {
                if let (Some(tab), Some(k)) = (v["tab"].as_u64(), v["k"].as_str()) {
                    self.auth_keys.insert(tab as u32, k.to_string());
                }
            }
            "test:fm" => self.test_fm(v["tab"].as_u64().unwrap_or(0) as u32, v["step"].as_u64().unwrap_or(0)),
            "test:type" => {
                let key = v["tab"].as_u64().unwrap_or(0) as u32;
                if v["step"] == "run" {
                    self.send_combo(key, &["MetaLeft", "KeyR"]);
                } else {
                    for c in v["line"].as_str().unwrap_or("").chars() {
                        let Some((code, shift)) = us_key(c) else { continue };
                        if shift {
                            self.send_combo(key, &["ShiftLeft", code]);
                        } else {
                            self.send_combo(key, &[code]);
                        }
                    }
                    self.send_combo(key, &["Enter"]);
                    eprintln!("[testtype] typed {} chars", v["line"].as_str().unwrap_or("").len());
                }
            }
            "test:tun" => {
                let (key, spec) = (v["tab"].as_u64().unwrap_or(0) as u32, v["spec"].as_str().unwrap_or("").to_string());
                let (h, p) = spec.split_once(':').unwrap_or(("127.0.0.1", "0"));
                match self.tunnel_open(key, "17777", h, p) {
                    Ok(()) => eprintln!("[testtun] opened 127.0.0.1:17777 -> {spec}"),
                    Err(e) => eprintln!("[testtun] FAILED: {e}"),
                }
            }
            "test:screen" => {
                let key = v["tab"].as_u64().unwrap_or(0) as u32;
                if self.tabs.iter().any(|t| t.key == key && t.screens.len() > 1 && t.screen == t.screens.first().map(|s| s.id)) {
                    eprintln!("[test] switching display");
                    self.switch_screen(key, None, 1);
                }
            }
            "host:screen" => {
                let Some(i) = self.hosts.iter().position(|h| Some(h.key as u64) == v["host"].as_u64()) else { return };
                if let Ok(screen) = serde_json::from_value::<Screen>(v["screen"].clone()) {
                    self.hosts[i].src = (screen.width, screen.height);
                    self.hosts[i].pointer = None;
                    self.hosts[i].screen = Some(screen);
                    self.apply_quality(i);
                }
                self.send_screens(i);
            }
            // Android: the system installer did not put an update in
            "update:failed" => {
                if !v["cancelled"].as_bool().unwrap_or(false) {
                    let e = v["e"].as_str().unwrap_or("").to_string();
                    self.toast(tf("upd.failed", &[("e", &e)]), true);
                }
            }
            "turn:cache" => {
                self.store.turn.cf_cache = serde_json::from_value(v).ok();
                self.store.save();
            }
            "fm:progress" | "fm:done" => self.on_fm_upload(name, &v),
            "privacy:check" => self.privacy_check(),
            "elev:done" => self.elevation_done(&v),
            "clip:files" | "clip:image" => self.on_local_clip(name, &v),
            "lan:peer" => self.on_lan_peer(&v),
            "clip:paste" => self.clip_paste_now(v["sid"].as_u64().unwrap_or(0) as u32),
            "toast" => self.toast(v["text"].as_str().unwrap_or(""), v["error"].as_bool().unwrap_or(false)),
            "camera:error" => self.on_camera_error(&v),
            _ => {}
        }
    }

    fn on_rv(&mut self, m: Value) {
        let topic = m["topic"].as_str().unwrap_or("").to_string();
        let content = m["content"].as_str().unwrap_or("");
        let pubkey = m["pubkey"].as_str().unwrap_or("").to_string();
        if std::env::var_os("MANYDESK_DEBUG").is_some() {
            let host_topics: Vec<_> = self.hosts.iter().map(|h| h.hs_topic.clone().unwrap_or_default()[..8.min(h.hs_topic.as_ref().map_or(0, |t| t.len()))].to_string()).collect();
            eprintln!("[rv] topic {} (mine {}, hosts {:?})", &topic[..8.min(topic.len())], topic == self.my_topic, host_topics);
        }
        if topic == self.my_topic {
            let key = rv::key_for_id(&self.store.my_id);
            if let Some(msg) = rv::open(&key, content) {
                self.on_my_topic(msg, pubkey);
            }
        } else if topic == self.presence_topic {
            // the key that opens it says which computer answered (not what the answer claims)
            let ids: Vec<String> = self.store.recent.iter().map(|r| r.id.clone()).collect();
            if let Some((id, msg)) = ids.into_iter().find_map(|id| rv::open(&rv::derive_key(&self.presence_key, &id).0, content).map(|m| (id, m))) {
                self.on_pong(&id, msg);
            }
        } else if let Some(i) = self.hosts.iter().position(|h| h.hs_topic.as_deref() == Some(&topic)) {
            if pubkey != self.hosts[i].req.peer {
                return; // only the requester that was accepted may answer
            }
            if let Some(msg) = rv::open(&self.hosts[i].req.key.clone(), content) {
                self.on_answer(i, msg);
            }
        } else if let Some(i) = self.tabs.iter().position(|t| t.hs.as_ref().is_some_and(|h| h.topic == topic)) {
            let hs = self.tabs[i].hs.as_ref().unwrap();
            if hs.host_peer.as_ref().is_some_and(|p| *p != pubkey) {
                return;
            }
            if let Some(msg) = rv::open(&hs.key.clone(), content) {
                self.on_reply(i, msg, pubkey);
            }
        }
    }

    // ------------------------------------------------- viewer: connect by ID ---

    pub fn connect(&mut self, id: &str) {
        self.connect_mode(id, SessMode::Desktop)
    }

    /// A session of `mode` with `id` (an ID or, on the LAN, an IP address).
    pub fn connect_mode(&mut self, id: &str, mode: SessMode) {
        // direct IP (as RustDesk): ask that address who it is, then connect to that ID
        if let Some(ip) = parse_ip(id) {
            if let Some(p) = crate::lan::peers().into_iter().find(|p| p.ip == ip) {
                return self.connect_mode(&p.id, mode);
            }
            let q = rv::random_topic()[..12].to_string();
            crate::lan::query(ip, &q);
            self.ip_wait = Some((ip, q, mode, Instant::now()));
            return self.toast(tf("lan.asking", &[("ip", &ip.to_string())]), false);
        }
        let id = rv::normalize_id(id);
        if id.len() != 9 {
            return self.toast(t("err.badId"), true);
        }
        if id == self.store.my_id {
            return self.toast(t("err.selfId"), true);
        }
        // one session per computer and mode (a file transfer can run beside the desktop)
        if let Some(t) = self.tabs.iter().find(|t| t.peer_id == id && t.mode == mode && !matches!(t.state, TabState::Failed(_))) {
            self.active = Some(t.key);
            return;
        }
        // our certificate for this session: the request commits to it before we see the host's
        let identity = match crate::mdp::tls::Identity::new() {
            Ok(i) => i,
            Err(e) => return self.toast(tf("conn.failed", &[("e", &e)]), true),
        };
        let commit = rv::commitment(&identity.fp);
        let key = self.next_id();
        let recent = self.store.recent.iter().find(|r| r.id == id);
        let label = recent.map(|r| r.label()).unwrap_or_else(|| rv::format_id(&id));
        let remote_name = recent.map(|r| r.name.clone()).unwrap_or_default();
        let (session_key, raw) = rv::new_session_key();
        let topic = rv::random_topic();
        self.rv.subscribe(&topic, false);
        // signed with our identity key (ident.rs): the host knows it is us, not someone
        // using our ID ("sts": send() sets "ts" again as it goes)
        let ts = rv::now_ms();
        let sig = crate::ident::sign(REQ_CTX, &[&id, &topic, &raw, &self.store.my_id, mode.as_str(), &ts.to_string()]);
        let vsig = crate::ident::sign(COMMIT_CTX, &[&id, &topic, &raw, &self.store.my_id, mode.as_str(), &ts.to_string(), &commit]);
        let req = json!({
            "t": "req", "reply": topic, "k": raw, "name": self.name, "os": platform(), "from": self.store.my_id, "caps": ["mdp1", "cam1"], "mode": mode.as_str(),
            "idk": crate::ident::public(), "sts": ts, "sig": sig, "vc": commit, "vsig": vsig,
        });
        self.tabs.push(Tab {
            outbox: Some(req),
            key,
            peer_id: id,
            label,
            remote_name,
            wallpaper: false,
            os: String::new(),
            state: TabState::Requesting,
            sas: String::new(),
            sas_weak: false,
            ident: None,
            host_idk: None,
            hs: Some(ViewerHs { topic, key: session_key, host_peer: None, deadline: Instant::now() + Duration::from_secs(75), identity: Some(identity) }),
            sid: None,
            feed: None,
            remote: Permissions::NONE,
            auth: None,
            live_since: None,
            remote_mic: false,
            player: None,
            mic: None,
            mic_error: false,
            cams: Cams::default(),
            chat: Chat::default(),
            quality: Mode::Auto,
            stats: String::new(),
            stats_prev: None,
            sent_view: (0, 0),
            view_zoom: 1.0,
            view_zoom_want: None,
            incoming: None,
            video: None,
            screens: Vec::new(),
            screen: None,
            modes: None,
            term: None,
            term_open: false,
            mode,
            thumb_saved: false,
            // Test hook: MANYDESK_VIEW=actual starts in 1:1 (unscaled picture).
            view: if std::env::var("MANYDESK_VIEW").as_deref() == Ok("actual") { ViewMode::Actual } else { ViewMode::Fit },
            pan: egui::Vec2::ZERO,
            fm: FileManager::default(),
            privacy: false,
            lock_on_end: false,
            reconnect: None,
            kbd_text: false,
            no_picture: None,
            elev: None,
            elev_wait: false,
            secure: false,
            pointer: None,
            pointer_shape: None,
            pointer_gen: 0,
        });
        self.active = Some(key);
    }

    /// The computer behind this ID got a new identity key and the person says it is
    /// still theirs (set up again): forget the old key and connect again.
    pub fn forget_identity(&mut self, key: u32) {
        let Some(tab) = self.tabs.iter().find(|t| t.key == key) else { return };
        let (id, mode) = (tab.peer_id.clone(), tab.mode);
        if self.store.known_hosts.remove(&id).is_some() {
            self.store.save();
        }
        self.close_tab(key);
        self.connect_mode(&id, mode);
    }

    fn end_handshake(&mut self, i: usize) {
        if let Some(hs) = self.tabs[i].hs.take() {
            self.rv.unsubscribe(&hs.topic);
        }
    }

    fn on_reply(&mut self, i: usize, msg: Value, pubkey: String) {
        match msg["t"].as_str() {
            Some("reject") => {
                self.end_handshake(i);
                let reason = match msg["reason"].as_str() {
                    Some("acl") => format!(" ({})", t("err.acl")),
                    Some("signin") => format!(" ({})", t("err.signin")),
                    Some("clock") => format!(" ({})", t("err.clock")),
                    Some("outdated") => format!(" ({})", t("err.outdatedHost")),
                    Some(r) => format!(" ({})", r.chars().take(120).collect::<String>()),
                    None => String::new(),
                };
                self.tabs[i].state = TabState::Failed(t("req.rejected") + &reason);
            }
            Some("busy") => {
                self.end_handshake(i);
                self.tabs[i].state = TabState::Failed(t("req.busy"));
            }
            Some("offer") if self.tabs[i].hs.as_ref().is_some_and(|h| h.host_peer.is_none()) => {
                let reply = msg["reply"].as_str().unwrap_or("").to_string();
                let code = msg["code"].as_str().unwrap_or("");
                if !is_hex64(&reply) {
                    return;
                }
                // Is it that computer? Its identity key signs this certificate for our
                // request (ident.rs); a key other than the one we know is someone else.
                let offer = rv::decode_code(code).filter(|o| o.get("mdp").is_some());
                let fp = offer.as_ref().and_then(|o| o["mdp"]["fp"].as_str()).unwrap_or("").to_string();
                let my_topic = self.tabs[i].hs.as_ref().map(|h| h.topic.clone()).unwrap_or_default();
                let peer_id = self.tabs[i].peer_id.clone();
                let got = match msg["idk"].as_str() {
                    None => Ok(None),
                    Some(k) if crate::ident::is_key(k) && crate::ident::verify(k, OFFER_CTX, &[&peer_id, &my_topic, &reply, &fp], msg["sig"].as_str().unwrap_or("")) => Ok(Some(k.to_ascii_lowercase())),
                    Some(_) => Err(()),
                };
                let pinned = self.store.known_hosts.get(&peer_id).cloned().unwrap_or_default();
                let check = crate::ident::check(&pinned, got.as_ref().map(|k| k.as_deref()).map_err(|_| ()));
                if std::env::var_os("MANYDESK_DEBUG").is_some() {
                    eprintln!("[ident] {peer_id}: {check:?} (key {:?}, pinned {:?})", got.as_ref().ok().and_then(|k| k.as_deref()).map(crate::ident::code), (!pinned.is_empty()).then(|| crate::ident::code(&pinned)));
                }
                if check == crate::ident::Check::Mismatch {
                    // Not the one we know: someone answering for that ID, or the computer
                    // was set up again. Nothing more goes to it; the person decides.
                    self.end_handshake(i);
                    let tab = &mut self.tabs[i];
                    tab.ident = Some(check);
                    tab.host_idk = got.ok().flatten();
                    tab.state = TabState::Failed(t("err.identity"));
                    return;
                }
                let renamed = self.store.recent.iter().any(|r| r.id == self.tabs[i].peer_id && !r.alias.is_empty());
                let tab = &mut self.tabs[i];
                tab.ident = Some(check);
                tab.host_idk = got.ok().flatten();
                if let Some(hs) = tab.hs.as_mut() {
                    hs.host_peer = Some(pubkey);
                }
                let name: String = msg["name"].as_str().unwrap_or("").chars().take(60).collect();
                if !name.is_empty() {
                    if !renamed {
                        tab.label = name.clone();
                    }
                    tab.remote_name = name;
                }
                tab.os = msg["os"].as_str().unwrap_or("").to_string();
                let Some(offer) = offer else {
                    // An older version on the other side (WebRTC only).
                    tab.state = TabState::Failed(t("err.oldPeer"));
                    self.end_handshake(i);
                    return;
                };
                let Ok(peer) = serde_json::from_value::<Peer>(offer["mdp"].clone()) else { return };
                tab.state = TabState::Accepted;
                let hs = tab.hs.as_mut().unwrap();
                let hs_key = hs.key;
                let Some(identity) = hs.identity.take() else { return };
                // "cm": the host holds us to the commitment in our request
                let committed = msg["cm"].as_bool().unwrap_or(false);
                self.start_viewer(i, peer, reply, hs_key, identity, committed);
            }
            _ => {}
        }
    }

    fn start_viewer(&mut self, i: usize, peer: Peer, reply: String, hs_key: Key, identity: crate::mdp::tls::Identity, committed: bool) {
        let sid = self.next_id();
        let tab_key = self.tabs[i].key;
        let reg = self.sessions.clone();
        let reg2 = reg.clone();
        let feed = Arc::new(Feed::start(move || {
            if let Some(s) = reg2.lock().unwrap().get(&sid) {
                s.request_keyframe();
            }
        }));
        self.tabs[i].feed = Some(feed.clone());
        self.tabs[i].sid = Some(sid);
        let player = Arc::new(Player::start());
        self.tabs[i].player = Some(player.clone());
        let cam = self.tabs[i].cams.feed.clone();
        let stun = self.store.stun.clone();
        let turn_cfg = self.store.turn.clone();
        let rv = self.rv.clone();
        crate::rt::spawn(async move {
            let turn = relay_server(turn_cfg).await;
            let events = Arc::new(move |ev: Value| bus::emit("mdp", json!({ "sid": sid, "ev": ev })));
            let f = feed.clone();
            let media = Arc::new(move |m: Media| match m {
                Media::Video { key, data, .. } => {
                    f.push(key, data);
                }
                Media::File(d) => bus::file(sid, d),
                Media::Audio(p) => player.push(p),
                Media::Camera { key, data } => {
                    if let Some(f) = cam.lock().unwrap().clone() {
                        f.push(key, data);
                    }
                }
            });
            let (s, prep) = match Session::prepare(false, identity, stun, turn, events, media).await {
                Ok(x) => x,
                Err(e) => return bus::emit("viewer:ready", json!({ "tab": tab_key, "error": e })),
            };
            reg.lock().unwrap().insert(sid, s.clone());
            let sas = if committed { rv::security_code_v2(&peer.fp, s.fingerprint()) } else { rv::security_code(&peer.fp, s.fingerprint()) };
            s.connect(peer);
            let answer = rv::encode_code(&json!({ "v": 1, "t": "answer", "mdp": { "cands": prep["cands"], "fp": prep["fp"], "token": "", "relay": prep["relay"] } }));
            let mut obj = json!({ "t": "answer", "code": answer, "ts": rv::now_ms() });
            obj["ts"] = json!(rv::now_ms());
            rv.publish(&reply, &rv::seal(&hs_key, &obj)).await;
            bus::emit("viewer:ready", json!({ "tab": tab_key, "sas": sas, "weak": !committed }));
        });
    }

    fn on_viewer_ready(&mut self, v: Value) {
        let key = v["tab"].as_u64().unwrap_or(0) as u32;
        let Some(i) = self.tabs.iter().position(|t| t.key == key) else { return };
        if let Some(e) = v["error"].as_str() {
            self.tabs[i].state = TabState::Failed(tf("conn.failed", &[("e", e)]));
            return;
        }
        self.tabs[i].sas = v["sas"].as_str().unwrap_or("").to_string();
        self.tabs[i].sas_weak = v["weak"].as_bool().unwrap_or(false);
        if std::env::var_os("MANYDESK_DEBUG").is_some() {
            eprintln!("[sas] viewer {} (weak {})", self.tabs[i].sas, self.tabs[i].sas_weak);
        }
        // Keep the handshake topic: the host may still reject or time out.
        if let Some(hs) = self.tabs[i].hs.as_mut() {
            hs.deadline = Instant::now() + Duration::from_secs(45);
        }
    }

    /// Holds tab closes until `release_close` (see `hold_close`).
    pub fn hold_close(&mut self) {
        self.hold_close.get_or_insert_with(Vec::new);
    }

    /// Ends the hold and closes the tabs asked for meanwhile.
    pub fn release_close(&mut self) {
        for key in self.hold_close.take().unwrap_or_default() {
            self.close_tab(key);
        }
    }

    pub fn close_tab(&mut self, key: u32) {
        if let Some(held) = &mut self.hold_close {
            if !held.contains(&key) {
                held.push(key);
            }
            return;
        }
        let Some(i) = self.tabs.iter().position(|t| t.key == key) else { return };
        let tab = &self.tabs[i];
        if let Some(hs) = &tab.hs {
            if hs.host_peer.is_none() {
                self.send(&rv::topic_for_id(&tab.peer_id), &rv::key_for_id(&tab.peer_id), json!({ "t": "cancel", "reply": hs.topic }));
            }
        }
        self.end_handshake(i);
        self.log_tab(i);
        let mut tab = self.tabs.remove(i);
        tab.cams.remote_off();
        self.tunnels.retain(|t| t.tab != key);
        for c in tab.fm.cancels.values() {
            c.store(true, Ordering::Relaxed);
        }
        if let Some(f) = &tab.feed {
            f.stop();
        }
        if let Some(s) = self.sessions.lock().unwrap().remove(&tab.sid.unwrap_or(0)) {
            let text = json!({ "t": "bye" }).to_string();
            crate::rt::spawn(async move {
                let _ = s.send_text(false, &text).await;
                s.close();
            });
        }
        if self.capture_tab == Some(key) {
            self.set_capture(None);
        }
        if self.active == Some(key) {
            self.active = self.tabs.last().map(|t| t.key);
        }
    }

    /// The viewer stage size in device pixels: the host encodes no more than that.
    pub fn send_view(&mut self, key: u32, w: u32, h: u32) {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.key == key) else { return };
        if tab.state != TabState::Live || w == 0 || h == 0 {
            return;
        }
        // Phones: at least this many pixels each way (never more than the host has — it
        // does not scale up), so a wide screen on an upright phone keeps 1920 across too. A
        // phone's own few pixels, magnified by the pinch zoom, made text unreadable; this
        // much keeps a light zoom sharp before the region for it arrives.
        let (w, h) = if cfg!(mobile) { (w.max(PHONE_MIN_VIEW), h.max(PHONE_MIN_VIEW)) } else { (w, h) };
        // (hosts take up to 16384; the zoom steps stay well inside)
        let (w, h) = (w.min(8192), h.min(8192));
        let (pw, ph) = tab.sent_view;
        if pw.abs_diff(w) < 16 && ph.abs_diff(h) < 16 {
            return;
        }
        tab.sent_view = (w, h);
        if std::env::var_os("MANYDESK_PERF").is_some() {
            eprintln!("[view] stage {w}x{h} sent");
        }
        let sid = tab.sid;
        self.ctl(sid, json!({ "t": "view", "w": w, "h": h }));
    }

    /// Phones: the pinch zoom is `z` now. Once it has held a moment, the picture is asked
    /// for at the zoom step that covers it (more pixels to magnify; the host never sends
    /// more than it has). Returns the step in effect.
    pub fn zoom_view(&mut self, key: u32, z: f32) -> f32 {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.key == key) else { return 1.0 };
        let step = zoom_step(z);
        if step == tab.view_zoom {
            tab.view_zoom_want = None;
            return step;
        }
        match tab.view_zoom_want {
            Some((w, at)) if w == step && at.elapsed() >= ZOOM_SETTLE => {
                tab.view_zoom = step;
                tab.view_zoom_want = None;
            }
            Some((w, _)) if w == step => {}
            _ => {
                tab.view_zoom_want = Some((step, Instant::now()));
                crate::bus::wake_after(ZOOM_SETTLE + Duration::from_millis(30));
            }
        }
        tab.view_zoom
    }

    /// Viewer: a finished session goes into the connection log (once).
    fn log_tab(&mut self, i: usize) {
        let tab = &mut self.tabs[i];
        if let Some(t0) = tab.live_since.take() {
            let e = LogEntry { ts: rv::now_ms(), dir: "out".into(), id: tab.peer_id.clone(), name: tab.label.clone(), secs: t0.elapsed().as_secs(), unattended: false };
            self.store.log(e);
        }
    }

    /// Viewer: a remembered key for this computer answers the password prompt by itself
    /// (with TOTP only the code is asked for).
    fn try_saved_auth(&mut self, key: u32) {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.key == key) else { return };
        let r = self.store.recent.iter().find(|r| r.id == tab.peer_id);
        let (saved, trust) = (r.and_then(|r| r.auth.clone()), r.and_then(|r| r.trust.clone()));
        let Some(a) = tab.auth.as_mut() else { return };
        if a.totp {
            a.trusted = trust;
        }
        if let Some((salt, k)) = saved.filter(|(salt, _)| *salt == a.salt && !a.tried_saved) {
            a.tried_saved = true;
            let _ = salt;
            self.auth_keys.insert(key, k);
            if !a.totp || a.trusted.is_some() {
                self.send_auth(key);
            }
        }
    }

    /// Viewer: answers the password prompt (the key is derived off the UI thread).
    pub fn send_auth(&mut self, key: u32) {
        let Some(s) = self.session(self.tabs.iter().find(|t| t.key == key).and_then(|t| t.sid)) else { return };
        let Some(tab) = self.tabs.iter_mut().find(|t| t.key == key) else { return };
        let Some(a) = tab.auth.as_mut() else { return };
        let code = if a.totp && a.trusted.is_none() {
            match a.code.trim().parse::<u32>() {
                Ok(c) if a.code.trim().len() == 6 => Some(c),
                _ => {
                    a.error = t("auth.needCode");
                    return;
                }
            }
        } else {
            None
        };
        a.busy = true;
        a.error.clear();
        let (nonce, salt, password) = (a.nonce.clone(), a.salt.clone(), std::mem::take(&mut a.password));
        let (trusted, trust) = (a.trusted.clone(), a.totp && a.trusted.is_none() && a.trust);
        let saved = if password.is_empty() { self.auth_keys.get(&key).cloned() } else { None };
        crate::rt::spawn(async move {
            let k = match saved {
                Some(k) => k,
                None => hex::encode(crate::rt::spawn_blocking(move || crate::auth::derive(&password, &salt)).await.unwrap_or_default()),
            };
            let proof = crate::auth::proof(&hex::decode(&k).unwrap_or_default(), &nonce, &s.peer_fingerprint(), s.fingerprint(), code);
            let tt = trusted.map(|tok| crate::auth::trust_proof(&tok, &nonce, &s.peer_fingerprint(), s.fingerprint()));
            let _ = s.send_text(false, &json!({ "t": "auth", "proof": proof, "tt": tt, "trust": trust }).to_string()).await;
            bus::emit("viewer:authkey", json!({ "tab": key, "k": k }));
        });
    }

    /// Viewer: show another of the host's displays (`step` ±1 cycles, as Ctrl+Alt+Shift+←/→).
    pub fn switch_screen(&mut self, key: u32, id: Option<u32>, step: i32) {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.key == key) else { return };
        if tab.screens.len() < 2 {
            return;
        }
        let id = id.unwrap_or_else(|| {
            let n = tab.screens.len() as i32;
            let cur = tab.screens.iter().position(|s| Some(s.id) == tab.screen).unwrap_or(0) as i32;
            tab.screens[((cur + step).rem_euclid(n)) as usize].id
        });
        if tab.screen == Some(id) {
            return;
        }
        tab.screen = Some(id);
        let sid = tab.sid;
        self.ctl(sid, json!({ "t": "screen", "id": id }));
    }

    pub fn set_quality(&mut self, key: u32, mode: Mode) {
        let Some(tab) = self.tabs.iter_mut().find(|t| t.key == key) else { return };
        tab.quality = mode;
        let sid = tab.sid;
        self.ctl(sid, json!({ "t": "quality", "mode": mode.as_str() }));
    }

    /// Viewer input (only for the tab that has the capture).
    pub fn input(&mut self, key: u32, msg: Value) {
        let Some(tab) = self.tabs.iter().find(|t| t.key == key) else { return };
        if tab.state == TabState::Live && tab.remote.control && tab.auth.is_none() {
            self.ctl(tab.sid, msg);
        }
    }

    /// Several input messages, sent one after the other by one task, so they arrive in this
    /// order (a key press before its release, the clipboard before the paste).
    pub fn input_many(&mut self, key: u32, msgs: Vec<Value>) {
        if msgs.is_empty() {
            return;
        }
        let Some(tab) = self.tabs.iter().find(|t| t.key == key) else { return };
        if tab.state != TabState::Live || !tab.remote.control || tab.auth.is_some() {
            return;
        }
        let Some(s) = self.session(tab.sid) else { return };
        let texts: Vec<String> = msgs.iter().map(|m| m.to_string()).collect();
        crate::rt::spawn(async move {
            for t in texts {
                let _ = s.send_text(false, &t).await;
            }
        });
    }

    /// Cmd/Ctrl+V into session `key`: this side's text goes over first (when the clipboard
    /// is shared: copied before the session or a moment ago, it may not be there yet), then
    /// the V of the shortcut.
    pub fn paste(&mut self, key: u32, text: Option<&str>, out: &mut Vec<Value>) {
        let shared = self.tabs.iter().find(|t| t.key == key).is_some_and(|t| t.remote.clipboard);
        if let Some(text) = text.filter(|t| shared && !t.is_empty() && t.len() <= 1 << 20) {
            self.clip_last = text.to_string();
            out.push(json!({ "t": "clip", "text": text, "html": clip::local_html() }));
        }
        out.push(json!({ "t": "key", "code": "KeyV", "d": true }));
    }

    pub fn set_capture(&mut self, key: Option<u32>) {
        if let (Some(old), true) = (self.capture_tab, key != self.capture_tab) {
            if let Some(t) = self.tabs.iter().find(|t| t.key == old) {
                self.ctl(t.sid, json!({ "t": "release" }));
            }
        }
        self.capture_tab = key;
    }

    pub fn send_chat(&mut self, viewer: Option<u32>, host: Option<u32>) {
        let (sid, text) = if let Some(k) = viewer {
            let Some(t) = self.tabs.iter_mut().find(|t| t.key == k) else { return };
            let text = std::mem::take(&mut t.chat.input).trim().to_string();
            if text.is_empty() {
                return;
            }
            t.chat.lines.push(ChatLine { mine: true, text: text.clone(), time: hhmm() });
            (t.sid, text)
        } else if let Some(k) = host {
            let Some(h) = self.hosts.iter_mut().find(|h| h.key == k) else { return };
            let text = std::mem::take(&mut h.chat.input).trim().to_string();
            if text.is_empty() {
                return;
            }
            h.chat.lines.push(ChatLine { mine: true, text: text.clone(), time: hhmm() });
            (h.sid, text)
        } else {
            return;
        };
        self.ctl(sid, json!({ "t": "chat", "text": text, "ts": rv::now_ms() }));
    }

    /// Microphone on/off for a viewer tab or a host session.
    pub fn set_mic(&mut self, viewer: Option<u32>, host: Option<u32>, on: bool) {
        let sid = if let Some(k) = viewer {
            self.tabs.iter().find(|t| t.key == k).and_then(|t| t.sid)
        } else {
            self.hosts.iter().find(|h| Some(h.key) == host).and_then(|h| h.sid)
        };
        let mic = if on {
            let reg = self.sessions.clone();
            match Mic::start(move |pkt| {
                if let Some(s) = sid.and_then(|id| reg.lock().unwrap().get(&id).cloned()) {
                    s.send_audio(&pkt);
                }
            }) {
                Ok(m) => Some(m),
                Err(e) => {
                    self.toast(tf("mic.failed", &[("e", &e)]), true);
                    None
                }
            }
        } else {
            None
        };
        let live = mic.is_some();
        if let Some(t) = viewer.and_then(|k| self.tabs.iter_mut().find(|t| t.key == k)) {
            t.mic = mic;
        } else if let Some(h) = host.and_then(|k| self.hosts.iter_mut().find(|h| h.key == k)) {
            h.mic = mic;
        }
        self.ctl(sid, json!({ "t": "mic", "on": live }));
    }

    /// Camera on/off for a viewer tab or a host session (AnyDesk's "video" in the session
    /// bar): the picture goes to the other side, which shows it in a floating window.
    pub fn set_camera(&mut self, viewer: Option<u32>, host: Option<u32>, on: bool) {
        let (sid, allowed) = if let Some(k) = viewer {
            self.tabs.iter().find(|t| t.key == k).map(|t| (t.sid, t.remote.camera)).unwrap_or((None, false))
        } else {
            self.hosts.iter().find(|h| Some(h.key) == host).map(|h| (h.sid, h.req.cam && h.auth.is_none())).unwrap_or((None, false))
        };
        if on && !allowed {
            self.toast(t(if viewer.is_some() { "cam.notAllowed" } else { "cam.oldPeer" }), true);
            return;
        }
        let cam = match self.session(sid).filter(|_| on) {
            Some(s) => {
                let s2 = s.clone();
                let sid = sid.unwrap_or(0);
                Some(Camera::start(s.camera_keyframe(), move |f| s2.send_camera(f), move |e| bus::emit("camera:error", json!({ "sid": sid, "e": e }))))
            }
            None => None,
        };
        let live = cam.is_some();
        if let Some(t) = viewer.and_then(|k| self.tabs.iter_mut().find(|t| t.key == k)) {
            t.cams.mine = cam;
        } else if let Some(h) = host.and_then(|k| self.hosts.iter_mut().find(|h| h.key == k)) {
            h.cams.mine = cam;
        }
        self.ctl(sid, json!({ "t": "cam", "on": live }));
    }

    /// Our camera could not run: off again, and why.
    fn on_camera_error(&mut self, v: &Value) {
        let sid = v["sid"].as_u64().map(|s| s as u32);
        let e = v["e"].as_str().unwrap_or("");
        if let Some(t) = self.tabs.iter_mut().find(|t| t.sid == sid) {
            t.cams.mine = None;
        } else if let Some(h) = self.hosts.iter_mut().find(|h| h.sid == sid) {
            h.cams.mine = None;
        } else {
            return;
        }
        self.ctl(sid, json!({ "t": "cam", "on": false }));
        let msg = match e {
            "denied" => t(if cfg!(target_os = "macos") { "cam.deniedMac" } else { "cam.denied" }),
            "nocamera" => t("cam.none"),
            e => tf("cam.failed", &[("e", e)]),
        };
        self.toast(msg, true);
    }

    /// The other side turned its camera on or off: a decoder for it while it is on.
    fn remote_camera(&mut self, sid: Option<u32>, cams: &mut Cams, on: bool) {
        if !on {
            return cams.remote_off();
        }
        cams.remote = true;
        let mut slot = cams.feed.lock().unwrap();
        if slot.is_none() {
            let reg = self.sessions.clone();
            *slot = Some(Arc::new(Feed::start_camera(move || {
                if let Some(s) = sid.and_then(|id| reg.lock().unwrap().get(&id).cloned()) {
                    s.request_camera_keyframe();
                }
            })));
        }
    }

    /// Background tabs: remote audio muted and microphone paused, so a conversation
    /// only ever happens with the session on screen.
    pub fn apply_isolation(&mut self) {
        let active = self.active;
        let mut notify = Vec::new();
        for t in &mut self.tabs {
            let visible = active == Some(t.key);
            if let Some(p) = &t.player {
                p.muted.store(!visible, std::sync::atomic::Ordering::Relaxed);
            }
            if let Some(m) = &t.mic {
                if m.enabled.swap(visible, std::sync::atomic::Ordering::Relaxed) != visible {
                    notify.push((t.sid, visible));
                }
            }
        }
        for (sid, on) in notify {
            self.ctl(sid, json!({ "t": "mic", "on": on }));
        }
    }

    // ------------------------------------------------- host: requests ---

    fn on_my_topic(&mut self, msg: Value, pubkey: String) {
        match msg["t"].as_str() {
            Some("ping") => self.answer_ping(&msg),
            Some("cancel") => {
                // only the requester itself (the key that signed its request) may cancel it:
                // anyone who knows our ID can read the request and its reply topic
                let reply = msg["reply"].as_str().unwrap_or("");
                self.queue.retain(|r| r.reply != reply || r.peer != pubkey);
                if self.pending.as_ref().is_some_and(|r| r.reply == reply && r.peer == pubkey) {
                    self.pending = None;
                    self.show_next();
                }
            }
            Some("req") => {
                let reply = msg["reply"].as_str().unwrap_or("").to_string();
                let Some(key) = msg["k"].as_str().and_then(rv::import_session_key) else { return };
                if !is_hex64(&reply) || self.pending.as_ref().is_some_and(|r| r.reply == reply) || self.queue.iter().any(|r| r.reply == reply) {
                    return;
                }
                let native = msg["caps"].as_array().is_some_and(|c| c.iter().any(|x| x == "mdp1"));
                let cam = msg["caps"].as_array().is_some_and(|c| c.iter().any(|x| x == "cam1"));
                let from = msg["from"].as_str().filter(|f| f.len() == 9 && f.chars().all(|c| c.is_ascii_digit())).unwrap_or("").to_string();
                // The identity key that signed it (ident.rs). A signature that does not
                // check out is someone else's request in that viewer's name: dropped.
                let idk = match msg["idk"].as_str() {
                    None => None,
                    Some(k) => {
                        let ts = msg["sts"].as_i64().unwrap_or(0);
                        let parts = [self.store.my_id.as_str(), reply.as_str(), msg["k"].as_str().unwrap_or(""), msg["from"].as_str().unwrap_or(""), msg["mode"].as_str().unwrap_or(""), &ts.to_string()];
                        if !crate::ident::is_key(k) || !crate::ident::verify(k, REQ_CTX, &parts, msg["sig"].as_str().unwrap_or("")) {
                            if std::env::var_os("MANYDESK_DEBUG").is_some() {
                                eprintln!("[ident] bad request signature from {from}: {parts:?}");
                            }
                            return;
                        }
                        if !crate::ident::fresh(ts) {
                            self.send(&reply, &key, json!({ "t": "reject", "reason": "clock" }));
                            return;
                        }
                        Some(k.to_ascii_lowercase())
                    }
                };
                // The certificate it will connect with, signed too: then a copy of this
                // request is of no use to anyone but the holder of that key.
                let commit = match (&idk, msg["vc"].as_str()) {
                    (Some(k), Some(vc)) => {
                        let ts = msg["sts"].as_i64().unwrap_or(0).to_string();
                        let parts = [self.store.my_id.as_str(), reply.as_str(), msg["k"].as_str().unwrap_or(""), msg["from"].as_str().unwrap_or(""), msg["mode"].as_str().unwrap_or(""), &ts, vc];
                        if !is_hex64(vc) || !crate::ident::verify(k, COMMIT_CTX, &parts, msg["vsig"].as_str().unwrap_or("")) {
                            return;
                        }
                        Some(vc.to_string())
                    }
                    _ => None,
                };
                let known = commit.is_some() && idk.as_deref().is_some_and(|k| self.store.unattended.knows(k));
                if known {
                    self.known_reqs.retain(|(_, at)| at.elapsed() < REPLAY_WINDOW);
                    if self.known_reqs.iter().any(|(r, _)| *r == reply) {
                        return;
                    }
                    self.known_reqs.push_back((reply.clone(), Instant::now()));
                }
                if !self.make_room(known) {
                    self.send(&reply, &key, json!({ "t": "busy" }));
                    return;
                }
                if std::env::var_os("MANYDESK_DEBUG").is_some() {
                    eprintln!("[ident] request from {from}: {:?}", idk.as_deref().map(crate::ident::code));
                }
                // Switch sides: the computer we offered ours to connects back; no prompt.
                // It is held to the identity key we know it by.
                let known_ok = self.store.known_hosts.get(&from).is_none_or(|k| idk.as_deref() == Some(k.as_str()));
                if native && known_ok && self.is_switch_request(&msg) {
                    let req = Request { reply, key, peer: pubkey, name: msg["name"].as_str().map(|n| n.chars().take(60).collect()).unwrap_or_else(|| t("host.unknown")), os: os_name(msg["os"].as_str().unwrap_or("")).to_string(), from, native, cam, mode: SessMode::Desktop, host_key: None, at: Instant::now(), idk, commit };
                    self.start_host(req, Permissions { restart: false, privacy: false, tunnel: false, ..Permissions::default() }, false);
                    return;
                }
                // Access control list: only listed IDs get as far as the prompt.
                // An ID that got in before is held to the key it had then (ident.rs).
                let key_ok = self.store.acl_keys.get(&from).is_none_or(|k| idk.as_deref() == Some(k.as_str()));
                if self.store.acl_enabled && (!self.store.acl.iter().any(|a| rv::normalize_id(a) == from) || !key_ok) {
                    self.send(&reply, &key, json!({ "t": "reject", "reason": "acl" }));
                    return;
                }
                // This version is no longer supported: nobody gets in until it updates.
                if crate::platform::update::required() {
                    self.send(&reply, &key, json!({ "t": "reject", "reason": "outdated" }));
                    return;
                }
                let req = Request {
                    reply,
                    key,
                    peer: pubkey,
                    name: msg["name"].as_str().map(|n| n.chars().take(60).collect()).unwrap_or_else(|| t("host.unknown")),
                    os: os_name(msg["os"].as_str().unwrap_or("")).to_string(),
                    from,
                    native,
                    cam,
                    mode: SessMode::parse(msg["mode"].as_str().unwrap_or("")),
                    at: Instant::now(),
                    host_key: None,
                    idk,
                    commit,
                };
                let locked = self.auth_locked(&req);
                // Sign-in screen: nobody there may let anyone in, only the owner's unattended
                // password can (the session waits for it, with no prompt).
                if crate::signin() {
                    let un = &self.store.unattended;
                    if native && un.enabled && !un.key.is_empty() && !locked {
                        self.start_host(req, Permissions::NONE, true);
                    } else {
                        let (reply, key) = (req.reply.clone(), req.key);
                        self.send(&reply, &key, json!({ "t": "reject", "reason": "signin" }));
                    }
                    return;
                }
                self.queue.push_back(req);
                // Unattended access: start the session right away; it waits for the password
                // while the prompt still lets someone at this computer accept.
                let un = &self.store.unattended;
                if native && un.enabled && !un.key.is_empty() && !locked {
                    let req = self.queue.back().unwrap().clone();
                    let hk = self.start_host(req, Permissions::NONE, true);
                    self.queue.back_mut().unwrap().host_key = Some(hk);
                }
                self.show_next();
            }
            _ => {}
        }
    }

    /// Whose wrong passwords count with this request's: a device that got in before has a
    /// count of its own, everyone else shares one (auth::Limiter).
    fn known_key(&self, req: &Request) -> Option<String> {
        req.commit.as_ref()?;
        req.idk.clone().filter(|k| self.store.unattended.knows(k))
    }

    /// Too many wrong unattended passwords lately: no more sessions wait for a password for
    /// a while; requests still reach the Accept prompt.
    fn auth_locked(&mut self, req: &Request) -> bool {
        let who = self.known_key(req);
        self.auth_fails.locked(who.as_deref())
    }

    /// Whether one more request fits (MAX_HOST). When not, a known device takes the place
    /// of a stranger who only waits: requests nobody answers must not keep the owner out.
    fn make_room(&mut self, known: bool) -> bool {
        // (a request whose session already waits for the password counts once, as that)
        let waiting = self.queue.iter().chain(self.pending.as_ref()).filter(|r| r.host_key.is_none()).count();
        if self.hosts.len() + waiting < MAX_HOST {
            return true;
        }
        if !known {
            return false;
        }
        if let Some(i) = self.queue.iter().position(|r| r.host_key.is_none() && self.known_key(r).is_none()) {
            if let Some(r) = self.queue.remove(i) {
                self.send(&r.reply, &r.key, json!({ "t": "busy" }));
            }
            return true;
        }
        if let Some(k) = self.hosts.iter().find(|h| h.auth.is_some() && self.known_key(&h.req).is_none()).map(|h| h.key) {
            self.queue.retain(|r| r.host_key != Some(k));
            if self.pending.as_ref().is_some_and(|r| r.host_key == Some(k)) {
                self.pending = None;
            }
            self.close_host(k, true);
            self.show_next();
            return true;
        }
        if self.pending.as_ref().is_some_and(|r| r.host_key.is_none() && self.known_key(r).is_none()) {
            if let Some(r) = self.pending.take() {
                self.send(&r.reply, &r.key, json!({ "t": "busy" }));
            }
            self.show_next();
            return true;
        }
        false
    }

    fn show_next(&mut self) {
        if self.pending.is_none() {
            if let Some(mut r) = self.queue.pop_front() {
                r.at = Instant::now();
                self.pending = Some(r);
                bus::wake();
            }
        }
    }

    /// The Accept / Decline prompt.
    pub fn decide(&mut self, accept: bool, perms: Permissions) {
        let Some(req) = self.pending.take() else { return };
        if let Some(hk) = req.host_key {
            // Unattended access: the session is already up and waits for the password.
            if accept {
                self.authorize(hk, perms, false);
            } else if self.hosts.iter().any(|h| h.key == hk && h.auth.is_some()) {
                self.ctl(self.hosts.iter().find(|h| h.key == hk).and_then(|h| h.sid), json!({ "t": "reject" }));
                self.close_host(hk, true);
            }
            self.show_next();
            return;
        }
        if !accept {
            self.send(&req.reply, &req.key, json!({ "t": "reject" }));
        } else if !req.native {
            self.send(&req.reply, &req.key, json!({ "t": "reject", "reason": t("err.oldPeerHost") }));
            self.toast(format!("{}: {}", req.name, t("err.oldPeer")), true);
        } else {
            self.start_host(req, perms, false);
        }
        self.show_next();
    }

    /// `hold`: unattended access — no picture or input until the password is proven.
    /// Returns the host key.
    fn start_host(&mut self, req: Request, perms: Permissions, hold: bool) -> u32 {
        let mode = req.mode;
        let perms = mode.mask(perms);
        if !self.perms.screen && mode == SessMode::Desktop {
            perms::request(true);
        }
        let key = self.next_id();
        let sid = self.next_id();
        let used: Vec<[u8; 3]> = self.hosts.iter().map(|h| h.color).collect();
        let color = VIEWER_COLORS.iter().find(|c| !used.contains(c)).copied().unwrap_or(VIEWER_COLORS[key as usize % 5]);
        let shown = self.screens.iter().find(|s| Some(s.id) == self.screen).or_else(|| self.screens.first()).cloned();
        let screen = shown.as_ref().map(|s| s.id);
        let stun = self.store.stun.clone();
        let turn_cfg = self.store.turn.clone();
        let (reg, rv, name) = (self.sessions.clone(), self.rv.clone(), self.name.clone());
        let my_id = self.store.my_id.clone();
        let r = req.clone();
        let player = Arc::new(Player::start());
        let pl = player.clone();
        let cams = Cams::default();
        let cam = cams.feed.clone();
        crate::rt::spawn(async move {
            let events = Arc::new(move |ev: Value| {
                // Android: remote control is played where it arrives (see android::early_input)
                #[cfg(target_os = "android")]
                if crate::android::early_input(sid, &ev) {
                    return;
                }
                bus::emit("mdp", json!({ "sid": sid, "ev": ev }))
            });
            let media = Arc::new(move |m: Media| match m {
                Media::File(d) => bus::file(sid, d),
                Media::Audio(p) => pl.push(p),
                Media::Video { .. } => {}
                Media::Camera { key, data } => {
                    if let Some(f) = cam.lock().unwrap().clone() {
                        f.push(key, data);
                    }
                }
            });
            let reject = |e: String| {
                let obj = json!({ "t": "reject", "reason": e, "ts": rv::now_ms() });
                (r.reply.clone(), rv::seal(&r.key, &obj))
            };
            let prepared = match crate::mdp::tls::Identity::new() {
                Ok(identity) => Session::prepare(true, identity, stun, relay_server(turn_cfg).await, events, media).await,
                Err(e) => Err(e),
            };
            let (s, prep) = match prepared {
                Ok(x) => x,
                Err(e) => {
                    let (topic, content) = reject(e.clone());
                    rv.publish(&topic, &content).await;
                    return bus::emit("host:offered", json!({ "host": key, "error": e }));
                }
            };
            let (w, h) = s.add_video(screen).await;
            // no picture for a file transfer or terminal session
            if hold || mode != SessMode::Desktop {
                s.hold_video();
            }
            reg.lock().unwrap().insert(sid, s.clone());
            let code = rv::encode_code(&json!({ "v": 1, "t": "offer", "mdp": prep }));
            let topic = rv::random_topic();
            rv.subscribe(&topic, false);
            // Register the answer topic before sending: the viewer can answer before the
            // relays have even acknowledged the offer.
            bus::emit("host:offered", json!({ "host": key, "sid": sid, "topic": topic, "w": w, "h": h }));
            // signed: this ID's identity key vouches for this certificate (ident.rs), so a
            // viewer that knows the key cannot be answered by anyone else
            let sig = crate::ident::sign(OFFER_CTX, &[&my_id, &r.reply, &topic, prep["fp"].as_str().unwrap_or("")]);
            let obj = json!({ "t": "offer", "code": code, "reply": topic, "name": name, "os": platform(), "ts": rv::now_ms(), "idk": crate::ident::public(), "sig": sig, "cm": r.commit.is_some() });
            rv.publish(&r.reply, &rv::seal(&r.key, &obj)).await;
        });
        self.hosts.push(Host {
            rx_rate: None,
            key,
            req,
            perms: if hold { Permissions::NONE } else { perms },
            auth: hold.then(|| AuthWait { nonce: hex::encode(rand::random::<[u8; 16]>()), tries: 0, since: Instant::now() }),
            unattended: false,
            live_since: None,
            color,
            hs_topic: None,
            hs_deadline: Instant::now() + Duration::from_secs(60),
            sid: None,
            state: HostState::Starting,
            sas: String::new(),
            sas_weak: false,
            chat: Chat::default(),
            quality: Quality::new(),
            src: (0, 0),
            last_tick: Instant::now(),
            stats: String::new(),
            stats_prev: None,
            incoming: None,
            remote_mic: false,
            player: Some(player),
            mic: None,
            cams,
            pointer: None,
            screen: shown,
            fm_cancel: HashMap::new(),
            terms: HashMap::new(),
            privacy: false,
            lock_on_end: false,
            strokes: Vec::new(),
            no_picture_sent: false,
            secure_sent: false,
            region: None,
        });
        key
    }

    fn on_host_offered(&mut self, v: Value) {
        if std::env::var_os("MANYDESK_DEBUG").is_some() {
            eprintln!("[host] offered {v}");
        }
        let key = v["host"].as_u64().unwrap_or(0) as u32;
        let Some(h) = self.hosts.iter_mut().find(|h| h.key == key) else { return };
        if let Some(e) = v["error"].as_str() {
            let name = h.req.name.clone();
            self.toast(tf("host.failed", &[("who", &name), ("e", e)]), true);
            self.close_host(key, false);
            return;
        }
        h.sid = v["sid"].as_u64().map(|s| s as u32);
        h.hs_topic = v["topic"].as_str().map(String::from);
        h.src = (v["w"].as_u64().unwrap_or(1920) as u32, v["h"].as_u64().unwrap_or(1080) as u32);
        h.state = HostState::Offered;
    }

    fn on_answer(&mut self, i: usize, msg: Value) {
        if msg["t"] != "answer" {
            return;
        }
        let code = msg["code"].as_str().unwrap_or("");
        if let Some(topic) = self.hosts[i].hs_topic.take() {
            self.rv.unsubscribe(&topic);
        }
        let Some(peer) = rv::decode_code(code).and_then(|a| serde_json::from_value::<Peer>(a["mdp"].clone()).ok()) else {
            let key = self.hosts[i].key;
            self.toast(t("err.badAnswer"), true);
            return self.close_host(key, false);
        };
        let Some(s) = self.session(self.hosts[i].sid) else { return };
        match &self.hosts[i].req.commit {
            // not the certificate its request committed to: someone in between
            Some(c) if *c != rv::commitment(&peer.fp) => {
                let key = self.hosts[i].key;
                self.toast(t("err.badAnswer"), true);
                return self.close_host(key, false);
            }
            Some(_) => self.hosts[i].sas = rv::security_code_v2(s.fingerprint(), &peer.fp),
            None => {
                self.hosts[i].sas = rv::security_code(s.fingerprint(), &peer.fp);
                self.hosts[i].sas_weak = true;
            }
        }
        if std::env::var_os("MANYDESK_DEBUG").is_some() {
            eprintln!("[sas] host {} (weak {})", self.hosts[i].sas, self.hosts[i].sas_weak);
        }
        s.connect(peer);
    }

    pub fn close_host(&mut self, key: u32, send_bye: bool) {
        let Some(i) = self.hosts.iter().position(|h| h.key == key) else { return };
        let mut h = self.hosts.remove(i);
        h.cams.mine = None;
        h.cams.remote_off();
        for c in h.fm_cancel.values() {
            c.store(true, Ordering::Relaxed);
        }
        self.on_host_closed(&h);
        self.restore_modes();
        if let Some(t0) = h.live_since {
            self.store.log(LogEntry { ts: rv::now_ms(), dir: "in".into(), id: h.req.from.clone(), name: h.req.name.clone(), secs: t0.elapsed().as_secs(), unattended: h.unattended });
        }
        if let Some(t) = h.hs_topic {
            self.rv.unsubscribe(&t);
        }
        if let Some(s) = self.sessions.lock().unwrap().remove(&h.sid.unwrap_or(0)) {
            let text = json!({ "t": "bye" }).to_string();
            crate::rt::spawn(async move {
                if send_bye {
                    let _ = s.send_text(false, &text).await;
                }
                s.close();
            });
        }
        self.update_host_input();
    }

    pub fn set_host_perms(&mut self, key: u32, perms: Permissions) {
        let Some(i) = self.hosts.iter().position(|h| h.key == key && h.auth.is_none()) else { return };
        let perms = if crate::signin() { Permissions { control: perms.control, ..Permissions::NONE } } else { perms };
        self.hosts[i].perms = self.hosts[i].req.mode.mask(perms);
        // Terminal taken back: the shells already open end too (dropping one kills it)
        if !self.hosts[i].perms.terminal {
            self.hosts[i].terms.clear();
        }
        self.send_perms(i);
        self.update_host_input();
    }

    fn send_perms(&mut self, i: usize) {
        let (sid, p) = (self.hosts[i].sid, self.hosts[i].perms);
        if let Some(s) = self.session(sid) {
            s.allow_tunnels(p.tunnel);
            s.allow_camera(p.camera);
            s.allow_audio();
        }
        if !p.camera {
            self.hosts[i].cams.remote_off();
        }
        // Windows: whether the input reaches administrators' windows (Request elevation)
        let elev = if cfg!(windows) { json!(self.input.elevated()) } else { Value::Null };
        // "roi": it codes the region a zoomed phone shows (roi.rs)
        self.ctl(sid, json!({ "t": "perm", "control": p.control, "clipboard": p.clipboard, "p": p, "os": platform(), "elev": elev, "roi": true }));
    }

    /// Lets a waiting unattended session in: by password (`by_password`) or because
    /// someone here pressed Accept.
    fn authorize(&mut self, key: u32, perms: Permissions, by_password: bool) {
        let Some(i) = self.hosts.iter().position(|h| h.key == key) else { return };
        if self.hosts[i].auth.take().is_none() {
            return;
        }
        let mode = self.hosts[i].req.mode;
        // sign-in screen: input only (the person at the screen could do no more)
        let perms = if crate::signin() { Permissions { control: perms.control, ..Permissions::NONE } } else { perms };
        self.hosts[i].perms = mode.mask(perms);
        self.hosts[i].unattended = by_password;
        // The prompt for this request is no longer needed.
        self.queue.retain(|r| r.host_key != Some(key));
        if self.pending.as_ref().is_some_and(|r| r.host_key == Some(key)) {
            self.pending = None;
            self.show_next();
        }
        let sid = self.hosts[i].sid;
        self.ctl(sid, json!({ "t": "authok" }));
        if let Some(s) = self.session(sid).filter(|_| mode == SessMode::Desktop) {
            s.release_video();
        }
        if self.hosts[i].state == HostState::Live {
            self.host_live(i);
        }
    }

    /// The viewer is in: permissions, displays, quality, input.
    fn host_live(&mut self, i: usize) {
        self.hosts[i].live_since = Some(Instant::now());
        // An ID on the access list is held to the key it first got in with (ident.rs).
        let (from, idk) = (self.hosts[i].req.from.clone(), self.hosts[i].req.idk.clone());
        if let Some(k) = idk.filter(|_| self.store.acl.iter().any(|a| rv::normalize_id(a) == from) && !self.store.acl_keys.contains_key(&from)) {
            self.store.acl_keys.insert(from, k);
            self.store.save();
        }
        self.switch_live();
        // Accept may have come before the session existed (then authorize() could not
        // reach it): release the picture now. Harmless when it is already flowing.
        if let Some(s) = self.session(self.hosts[i].sid).filter(|_| self.hosts[i].req.mode == SessMode::Desktop) {
            s.release_video();
        }
        self.send_perms(i);
        self.send_screens(i);
        self.send_wallpaper(i);
        self.apply_quality(i);
        self.update_host_input();
        let name = self.hosts[i].req.name.clone();
        let key = if self.hosts[i].unattended { "host.joinedPw" } else { "host.joined" };
        self.toast(tf(key, &[("who", &name)]), false);
        // Test hook: MANYDESK_TESTMIC=1 turns the host microphone on when a viewer joins.
        if std::env::var_os("MANYDESK_TESTMIC").is_some() {
            let key = self.hosts[i].key;
            self.set_mic(None, Some(key), true);
            eprintln!("[test] host mic on: {}", self.hosts.iter().any(|h| h.mic.is_some()));
        }
        // Test hook: MANYDESK_TESTCAM=1 turns the host camera on when a viewer joins.
        if std::env::var_os("MANYDESK_TESTCAM").is_some() {
            let key = self.hosts[i].key;
            self.set_camera(None, Some(key), true);
            eprintln!("[test] host camera on: {}", self.hosts.iter().any(|h| h.cams.mine.is_some()));
        }
    }

    fn update_host_input(&mut self) {
        #[cfg(target_os = "android")]
        {
            let sids: Vec<u32> = self.hosts.iter().filter(|h| h.state == HostState::Live && h.perms.control && h.auth.is_none()).filter_map(|h| h.sid).collect();
            if !sids.is_empty() && !crate::android::input_ready() {
                self.toast(t("perm.axAndroid"), true);
            }
            crate::android::set_control(sids);
        }
        if self.privacy_on || self.hosts.iter().any(|h| h.state == HostState::Live && h.perms.control) {
            self.input.start();
        } else {
            self.input.stop();
        }
    }

    fn apply_quality(&mut self, i: usize) {
        let h = &mut self.hosts[i];
        // a phone's region is the source: it is coded at the size the phone shows
        let r = h.region.unwrap_or(crate::media::roi::FULL);
        let src = (((h.src.0 as f64 * r[2]) as u32).max(16), ((h.src.1 as f64 * r[3]) as u32).max(16));
        if let Some((scale, fps, br)) = h.quality.params(src) {
            if let Some(s) = self.sessions.lock().unwrap().get(&h.sid.unwrap_or(0)) {
                s.video_params(scale, fps, br);
            }
        }
    }

    // ------------------------------------------------- session events ---

    fn on_mdp(&mut self, sid: u32, ev: &Value) {
        let e = ev["e"].as_str().unwrap_or("");
        if let Some(i) = self.tabs.iter().position(|t| t.sid == Some(sid)) {
            match e {
                "open" => {
                    let tab = &mut self.tabs[i];
                    tab.state = TabState::Live;
                    tab.live_since = Some(Instant::now());
                    let (id, name, os) = (tab.peer_id.clone(), tab.remote_name.clone(), tab.os.clone());
                    let idk = tab.host_idk.clone();
                    self.end_handshake(i);
                    self.store.remember(&id, &name, &os);
                    // first connection: from now on this ID is held to this key (ident.rs)
                    if let Some(k) = idk {
                        self.store.pin_host(&id, &k);
                    }
                    self.presence.insert(id, (Instant::now(), false));
                    // We draw the host's pointer ourselves when it can send it apart (sharper,
                    // and a pointer move costs no video frame). Older hosts ignore this.
                    self.ctl(self.tabs[i].sid, json!({ "t": "cursor" }));
                    // Test hook: MANYDESK_TESTFM=1 runs the file manager through its paces.
                    if std::env::var_os("MANYDESK_TESTFM").is_some() {
                        test_fm_later(self.tabs[i].key, 0, 3);
                    }
                    // Test hook: MANYDESK_TESTTYPE=<line> (Windows host): Win+R, types the line
                    // with physical keys (US layout, works on any host version), Enter.
                    if let Ok(line) = std::env::var("MANYDESK_TESTTYPE") {
                        let key = self.tabs[i].key;
                        crate::rt::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(5)).await;
                            bus::emit("test:type", json!({ "tab": key, "step": "run" }));
                            tokio::time::sleep(Duration::from_secs(2)).await;
                            bus::emit("test:type", json!({ "tab": key, "step": "type", "line": line }));
                        });
                    }
                    // Test hook: MANYDESK_TESTINPUT='[{"t":"down","b":0,"x":0.5,"y":0.5},{"wait":100},…]':
                    // these input events, 4 s after the session opened ("wait" = a pause in ms).
                    if let Some(list) = std::env::var("MANYDESK_TESTINPUT").ok().and_then(|v| serde_json::from_str::<Vec<Value>>(&v).ok()) {
                        let sid = self.tabs[i].sid;
                        let reg = self.sessions.clone();
                        crate::rt::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(4)).await;
                            let Some(s) = sid.and_then(|id| reg.lock().unwrap().get(&id).cloned()) else { return };
                            for m in list {
                                match m["wait"].as_u64() {
                                    Some(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
                                    None => {
                                        let _ = s.send_text(false, &m.to_string()).await;
                                    }
                                }
                            }
                            eprintln!("[testinput] sent");
                        });
                    }
                    // Test hook: MANYDESK_TESTSTRESS=<secs>: 60 pointer moves a second (a small
                    // circle mid-screen, no clicks) and every 500 ms a probe the host's UI thread
                    // answers ("[probe] host answered in N ms") — host responsiveness under input.
                    if let Some(secs) = std::env::var("MANYDESK_TESTSTRESS").ok().and_then(|v| v.parse::<u64>().ok()) {
                        let sid = self.tabs[i].sid;
                        let reg = self.sessions.clone();
                        crate::rt::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(3)).await;
                            let Some(s) = sid.and_then(|id| reg.lock().unwrap().get(&id).cloned()) else { return };
                            let t0 = Instant::now();
                            let mut n = 0u64;
                            while t0.elapsed() < Duration::from_secs(secs) {
                                let a = n as f64 * 0.1;
                                let _ = s.send_text(false, &json!({ "t": "move", "x": 0.5 + 0.05 * a.cos(), "y": 0.5 + 0.05 * a.sin() }).to_string()).await;
                                if n % 30 == 0 {
                                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
                                    let _ = s.send_text(false, &json!({ "t": "fls", "rid": format!("probe-{now}"), "path": "" }).to_string()).await;
                                }
                                n += 1;
                                tokio::time::sleep(Duration::from_millis(16)).await;
                            }
                            eprintln!("[stress] sent {n} moves");
                        });
                    }
                    // Test hook: MANYDESK_TESTTUN=host:port opens a tunnel 127.0.0.1:0->that.
                    if let Ok(spec) = std::env::var("MANYDESK_TESTTUN") {
                        let key = self.tabs[i].key;
                        crate::rt::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(3)).await;
                            bus::emit("test:tun", json!({ "tab": key, "spec": spec }));
                        });
                    }
                    // Test hook: MANYDESK_TESTINPUT=1 moves the remote pointer once control is granted.
                    if std::env::var_os("MANYDESK_TESTINPUT").is_some() {
                        let sid = self.tabs[i].sid;
                        let reg = self.sessions.clone();
                        crate::rt::spawn(async move {
                            tokio::time::sleep(Duration::from_secs(3)).await;
                            let Some(s) = sid.and_then(|id| reg.lock().unwrap().get(&id).cloned()) else { return };
                            for (x, y) in [(0.25, 0.25), (0.5, 0.5), (0.75, 0.3), (0.4, 0.6), (0.6, 0.4)] {
                                let _ = s.send_text(false, &json!({ "t": "move", "x": x, "y": y }).to_string()).await;
                                eprintln!("[test] moved to {x},{y}");
                                tokio::time::sleep(Duration::from_secs(2)).await;
                            }
                            let _ = s.send_text(false, &json!({ "t": "scroll", "dx": 0, "dy": 0 }).to_string()).await;
                        });
                    }
                }
                "ctl" => {
                    if let Ok(m) = serde_json::from_str::<Value>(ev["text"].as_str().unwrap_or("")) {
                        self.viewer_ctl(i, m);
                    }
                }
                "file" => self.file_text(sid, ev["text"].as_str().unwrap_or("")),
                "closed" => {
                    let reason = reason_text(ev["reason"].as_str().unwrap_or(""));
                    let tab = &mut self.tabs[i];
                    let was_live = tab.state == TabState::Live;
                    tab.state = TabState::Failed(reason.clone());
                    tab.cams.mine = None;
                    tab.cams.remote_off();
                    self.log_tab(i);
                    self.sessions.lock().unwrap().remove(&sid);
                    if was_live {
                        let label = self.tabs[i].label.clone();
                        self.toast(format!("{label}: {}", reason_text(&reason)), false);
                    }
                    if self.capture_tab == Some(self.tabs[i].key) {
                        self.set_capture(None);
                    }
                }
                _ => {}
            }
        } else if let Some(i) = self.hosts.iter().position(|h| h.sid == Some(sid)) {
            match e {
                "open" => {
                    self.hosts[i].state = HostState::Live;
                    match &self.hosts[i].auth {
                        Some(a) => {
                            // Unattended access: ask for the password first.
                            let un = &self.store.unattended;
                            let msg = json!({ "t": "auth", "nonce": a.nonce, "salt": un.salt, "totp": !un.totp.is_empty(), "os": platform() });
                            self.ctl(self.hosts[i].sid, msg);
                        }
                        None => self.host_live(i),
                    }
                }
                "ctl" => {
                    if let Ok(m) = serde_json::from_str::<Value>(ev["text"].as_str().unwrap_or("")) {
                        self.host_ctl(i, m);
                    }
                }
                "file" => self.file_text(sid, ev["text"].as_str().unwrap_or("")),
                "closed" => {
                    let (key, name, live) = (self.hosts[i].key, self.hosts[i].req.name.clone(), self.hosts[i].state == HostState::Live);
                    let reason = reason_text(ev["reason"].as_str().unwrap_or(""));
                    self.toast(format!("{name}: {}", if live { t("sess.ended") } else { reason }), !live);
                    self.close_host(key, false);
                }
                _ => {}
            }
        }
    }

    fn viewer_ctl(&mut self, i: usize, m: Value) {
        if matches!(m["t"].as_str(), Some("fls" | "fok" | "ferr")) {
            self.viewer_fm(i, &m);
            return;
        }
        if m["t"] == "wallpaper" {
            return self.viewer_wallpaper(i, &m);
        }
        if self.viewer_action(i, &m) {
            return;
        }
        let tab = &mut self.tabs[i];
        match m["t"].as_str() {
            Some("chat") => tab.chat.receive(m["text"].as_str().unwrap_or("")),
            Some("mic") => tab.remote_mic = m["on"].as_bool().unwrap_or(false),
            Some("cam") => {
                let (sid, on) = (tab.sid, m["on"].as_bool().unwrap_or(false));
                let mut cams = std::mem::take(&mut self.tabs[i].cams);
                self.remote_camera(sid, &mut cams, on);
                self.tabs[i].cams = cams;
            }
            Some("cur") => {
                tab.pointer = m["x"].as_f64().zip(m["y"].as_f64()).map(|(x, y)| (x as f32, y as f32));
                crate::bus::wake();
            }
            Some("curimg") => {
                use base64::Engine;
                let png = base64::engine::general_purpose::STANDARD.decode(m["png"].as_str().unwrap_or("")).unwrap_or_default();
                if let Ok(img) = image::load_from_memory_with_format(&png, image::ImageFormat::Png) {
                    let img = img.to_rgba8();
                    let f = |k: &str| m[k].as_f64().unwrap_or(0.0) as f32;
                    tab.pointer_shape = Some(RemoteCursor {
                        image: egui::ColorImage::from_rgba_premultiplied([img.width() as usize, img.height() as usize], img.as_raw()),
                        size: egui::Vec2::new(f("w"), f("h")),
                        hot: egui::Vec2::new(f("hx"), f("hy")),
                    });
                    tab.pointer_gen = tab.pointer_gen.wrapping_add(1);
                }
            }
            Some("auth") => {
                tab.os = m["os"].as_str().unwrap_or(&tab.os).to_string();
                tab.auth = Some(AuthAsk {
                    nonce: m["nonce"].as_str().unwrap_or("").to_string(),
                    salt: m["salt"].as_str().unwrap_or("").to_string(),
                    totp: m["totp"].as_bool().unwrap_or(false),
                    remember: true,
                    ..Default::default()
                });
                let key = tab.key;
                self.try_saved_auth(key);
                // Test hook: MANYDESK_TESTPASSWORD=<pw> answers the password prompt.
                if let Ok(pw) = std::env::var("MANYDESK_TESTPASSWORD") {
                    if let Some(a) = self.tabs.iter_mut().find(|t| t.key == key).and_then(|t| t.auth.as_mut()).filter(|a| !a.busy) {
                        a.password = pw;
                        // MANYDESK_TESTCODE=<6 digits>, MANYDESK_TESTTRUST=1: the TOTP code, and trust this device
                        a.code = std::env::var("MANYDESK_TESTCODE").unwrap_or_default();
                        a.trust = std::env::var_os("MANYDESK_TESTTRUST").is_some();
                        self.send_auth(key);
                    }
                }
            }
            Some("authfail") => {
                if let Some(a) = &mut tab.auth {
                    a.busy = false;
                    a.nonce = m["nonce"].as_str().unwrap_or(&a.nonce).to_string();
                    a.error = tf("auth.wrong", &[("n", &m["left"].as_u64().unwrap_or(0).to_string())]);
                }
                // a trust the host no longer has: the code is asked again
                let untrusted = tab.auth.as_mut().is_some_and(|a| a.trusted.take().is_some());
                let id = tab.peer_id.clone();
                if let Some(r) = self.store.recent.iter_mut().find(|r| r.id == id) {
                    if r.auth.take().is_some() | (untrusted && r.trust.take().is_some()) {
                        self.store.save();
                    }
                }
            }
            Some("trust") => {
                let id = tab.peer_id.clone();
                if let (Some(tok), Some(r)) = (m["token"].as_str().filter(|t| t.len() == 64), self.store.recent.iter_mut().find(|r| r.id == id)) {
                    r.trust = Some(tok.to_string());
                    self.store.save();
                }
            }
            Some("authok") => {
                let (key, id) = (tab.key, tab.peer_id.clone());
                let ask = tab.auth.take();
                if let (Some(a), Some(k)) = (ask, self.auth_keys.remove(&key)) {
                    if let Some(r) = self.store.recent.iter_mut().find(|r| r.id == id) {
                        r.auth = a.remember.then(|| (a.salt.clone(), k));
                        self.store.save();
                    }
                }
            }
            Some("reject") => {
                let key = tab.key;
                tab.state = TabState::Failed(t("req.rejected"));
                if self.capture_tab == Some(key) {
                    self.set_capture(None);
                }
            }
            Some("modes") => {
                self.viewer_modes(i, &m);
            }
            Some("term") => self.viewer_term(i, &m),
            Some("screens") => {
                if std::env::var_os("MANYDESK_DEBUG").is_some() {
                    eprintln!("[screens] {m}");
                }
                tab.screens = m["list"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(|s| {
                        Some(RemoteScreen {
                            id: s["id"].as_u64()? as u32,
                            name: s["name"].as_str().unwrap_or("").to_string(),
                            width: s["w"].as_u64().unwrap_or(0) as u32,
                            height: s["h"].as_u64().unwrap_or(0) as u32,
                        })
                    })
                    .collect();
                tab.screen = m["cur"].as_u64().map(|v| v as u32);
                // Test hook: MANYDESK_TESTSCREEN=1 switches to the next display 4 s after the list arrives.
                if std::env::var_os("MANYDESK_TESTSCREEN").is_some() && tab.screens.len() > 1 {
                    let key = tab.key;
                    crate::rt::spawn(async move {
                        tokio::time::sleep(Duration::from_secs(4)).await;
                        bus::emit("test:screen", json!({ "tab": key }));
                    });
                }
            }
            Some("perm") => {
                tab.remote = serde_json::from_value(m["p"].clone()).unwrap_or(Permissions {
                    control: m["control"].as_bool().unwrap_or(false),
                    clipboard: m["clipboard"].as_bool().unwrap_or(false),
                    ..Permissions::NONE
                });
                // an older host knows no camera permission (the default would allow it)
                tab.remote.camera = m["p"]["camera"].as_bool().unwrap_or(false);
                tab.os = m["os"].as_str().unwrap_or(&tab.os).to_string();
                tab.elev = m["elev"].as_bool();
                // a file transfer or terminal session: its window is the session
                match tab.mode {
                    SessMode::Files if !tab.fm.open => {
                        let key = tab.key;
                        self.fm_toggle(key);
                    }
                    SessMode::Terminal => self.tabs[i].term_open = true,
                    _ => {}
                }
                // allowed now (the host ticked Terminal): a shell refused before starts again
                let tab = &mut self.tabs[i];
                if tab.remote.terminal && tab.term.as_ref().is_some_and(|t| t.ended.is_some()) {
                    tab.term = None;
                }
                let tab = &mut self.tabs[i];
                let (key, cam_on) = (tab.key, tab.cams.mine.is_some());
                if !tab.remote.control && self.capture_tab == Some(tab.key) {
                    self.set_capture(None);
                }
                if cam_on && !self.tabs[i].remote.camera {
                    self.set_camera(Some(key), None, false);
                }
                // Test hook: MANYDESK_TESTCAM=1 turns the camera on as soon as the host allows it.
                if std::env::var_os("MANYDESK_TESTCAM").is_some() && !cam_on && self.tabs[i].remote.camera {
                    self.set_camera(Some(key), None, true);
                    eprintln!("[test] viewer camera on: {}", self.tabs[i].cams.mine.is_some());
                }
            }
            Some("clip") => {
                if tab.remote.clipboard && self.active == Some(tab.key) {
                    if let Some(text) = m["text"].as_str() {
                        self.clip_last = text.to_string();
                        clip::set_text(text, m["html"].as_str());
                    }
                }
            }
            Some("bye") => {
                let key = tab.key;
                tab.state = TabState::Failed(t("peer.ended"));
                if self.capture_tab == Some(key) {
                    self.set_capture(None);
                }
            }
            _ => {}
        }
    }

    /// Host: this computer's wallpaper, for the viewer's recent-sessions tile (as AnyDesk
    /// shows it there). Read off the UI thread; nothing is sent when it cannot be read.
    fn send_wallpaper(&self, i: usize) {
        let Some(s) = self.session(self.hosts[i].sid) else { return };
        crate::rt::spawn_blocking(move || {
            let Some(jpeg) = crate::wallpaper::jpeg() else { return };
            use base64::Engine;
            let msg = json!({ "t": "wallpaper", "jpg": base64::engine::general_purpose::STANDARD.encode(jpeg) }).to_string();
            crate::rt::spawn(async move {
                let _ = s.send_text(false, &msg).await;
            });
        });
    }

    /// Viewer: the host's wallpaper becomes its tile picture (a JPEG it can decode, kept small).
    fn viewer_wallpaper(&mut self, i: usize, m: &Value) {
        use base64::Engine;
        let Some(jpeg) = m["jpg"].as_str().filter(|b| b.len() < 2 << 20).and_then(|b| base64::engine::general_purpose::STANDARD.decode(b).ok()) else { return };
        let ok = image::load_from_memory_with_format(&jpeg, image::ImageFormat::Jpeg).is_ok_and(|img| (1..=4096).contains(&img.width()) && (1..=4096).contains(&img.height()));
        if ok && self.store.set_thumb(&self.tabs[i].peer_id, jpeg) {
            self.tabs[i].wallpaper = true;
        }
    }

    /// Host: tells the viewer which displays there are and which one it sees.
    fn send_screens(&mut self, i: usize) {
        self.refresh_screens(false);
        let list: Vec<Value> = self.screens.iter().map(|s| json!({ "id": s.id, "name": s.name, "w": s.width, "h": s.height })).collect();
        let cur = self.hosts[i].screen.as_ref().map(|s| s.id);
        self.ctl(self.hosts[i].sid, json!({ "t": "screens", "list": list, "cur": cur }));
    }

    fn host_ctl(&mut self, i: usize, m: Value) {
        if self.hosts[i].auth.is_some() {
            // Until the password is proven only "auth" and "bye" count.
            let (key, sid) = (self.hosts[i].key, self.hosts[i].sid);
            match m["t"].as_str() {
                Some("auth") => {
                    let Some(s) = self.session(sid) else { return };
                    let un = &self.store.unattended;
                    let nonce = self.hosts[i].auth.as_ref().map(|a| a.nonce.clone()).unwrap_or_default();
                    let (hfp, vfp, from) = (s.fingerprint().to_string(), s.peer_fingerprint(), self.hosts[i].req.from.clone());
                    // a trusted device proves its token instead of the TOTP code
                    let trusted = !un.totp.is_empty() && m["tt"].as_str().is_some_and(|tt| un.trusted.iter().any(|d| d.id == from && (d.idk.is_empty() || Some(&d.idk) == self.hosts[i].req.idk.as_ref()) && crate::auth::trust_ok(&d.token, &nonce, &hfp, &vfp, tt)));
                    let totp = if trusted { "" } else { un.totp.as_str() };
                    // unattended access turned off since the session started: no password admits it
                    let ok = un.enabled && !un.key.is_empty() && crate::auth::verify(&un.key, totp, &nonce, &hfp, &vfp, m["proof"].as_str().unwrap_or(""));
                    if ok {
                        let (perms, second) = (un.perms, !un.totp.is_empty());
                        // from now on others' wrong passwords do not lock this device out
                        if let Some(k) = self.hosts[i].req.idk.clone().filter(|_| self.hosts[i].req.commit.is_some()) {
                            if self.store.unattended.learn(&k) {
                                self.store.save();
                            }
                        }
                        if !trusted && second && m["trust"].as_bool() == Some(true) && !from.is_empty() {
                            let token = crate::auth::new_trust_token();
                            let name = self.hosts[i].req.name.clone();
                            let idk = self.hosts[i].req.idk.clone().unwrap_or_default();
                            let list = &mut self.store.unattended.trusted;
                            list.retain(|d| d.id != from);
                            list.push(crate::store::Trusted { id: from, name, ts: rv::now_ms(), token: token.clone(), idk });
                            if list.len() > crate::store::MAX_TRUSTED {
                                list.remove(0);
                            }
                            self.store.save();
                            self.ctl(sid, json!({ "t": "trust", "token": token }));
                        }
                        self.authorize(key, perms, true);
                        return;
                    }
                    let who = self.known_key(&self.hosts[i].req);
                    self.auth_fails.fail(who.as_deref());
                    let a = self.hosts[i].auth.as_mut().unwrap();
                    a.tries += 1;
                    let left = 3u8.saturating_sub(a.tries);
                    // a fresh nonce for each try
                    a.nonce = hex::encode(rand::random::<[u8; 16]>());
                    let msg = json!({ "t": "authfail", "left": left, "nonce": a.nonce });
                    self.ctl(sid, msg);
                    if left == 0 {
                        let name = self.hosts[i].req.name.clone();
                        self.toast(tf("auth.blocked", &[("who", &name)]), true);
                        self.close_host(key, true);
                    }
                }
                Some("bye") => self.close_host(key, false),
                _ => {}
            }
            return;
        }
        match m["t"].as_str() {
            Some("screen") => {
                let Some(id) = m["id"].as_u64().map(|v| v as u32) else { return };
                let (key, sid) = (self.hosts[i].key, self.hosts[i].sid);
                let Some(s) = self.session(sid) else { return };
                crate::rt::spawn(async move {
                    match s.switch_screen(id).await {
                        Some(screen) => bus::emit("host:screen", json!({ "host": key, "screen": serde_json::to_value(&screen).unwrap_or_default() })),
                        None => bus::emit("host:screen", json!({ "host": key })),
                    }
                });
            }
            Some("cursor") => {
                if let Some(s) = self.session(self.hosts[i].sid) {
                    s.cursor_apart();
                }
            }
            Some("chat") => self.hosts[i].chat.receive(m["text"].as_str().unwrap_or("")),
            Some("mic") => self.hosts[i].remote_mic = m["on"].as_bool().unwrap_or(false),
            Some("cam") => {
                let (sid, on) = (self.hosts[i].sid, m["on"].as_bool().unwrap_or(false) && self.hosts[i].perms.camera);
                let mut cams = std::mem::take(&mut self.hosts[i].cams);
                self.remote_camera(sid, &mut cams, on);
                self.hosts[i].cams = cams;
            }
            Some("quality") => {
                if let Some(mode) = m["mode"].as_str().and_then(Mode::parse) {
                    self.hosts[i].quality.set_mode(mode);
                    self.apply_quality(i);
                }
            }
            Some("rate") => self.hosts[i].rx_rate = m["bps"].as_f64().filter(|b| b.is_finite() && *b >= 0.0).map(|b| (b, Instant::now())),
            Some("view") => {
                self.hosts[i].quality.set_view(m["w"].as_f64().unwrap_or(0.0), m["h"].as_f64().unwrap_or(0.0));
                self.apply_quality(i);
            }
            // a zoomed phone: just this part of the display, at its size (roi.rs)
            Some("region") => {
                let v = |k: &str| m[k].as_f64().unwrap_or(f64::NAN);
                let r = crate::media::roi::sanitize([v("x"), v("y"), v("w"), v("h")]);
                self.hosts[i].region = Some(r);
                if std::env::var_os("MANYDESK_PERF").is_some() {
                    eprintln!("[region] {:.3},{:.3} {:.3}x{:.3}", r[0], r[1], r[2], r[3]);
                }
                if let Some(s) = self.session(self.hosts[i].sid) {
                    s.video_region(Some(r));
                }
                self.apply_quality(i);
            }
            Some("clip") => {
                if self.hosts[i].perms.clipboard {
                    if let Some(text) = m["text"].as_str() {
                        if std::env::var_os("MANYDESK_TESTNOINJECT").is_some() {
                            eprintln!("[clip] {:?} html {}", text.chars().take(40).collect::<String>(), m["html"].as_str().map_or(0, |h| h.len()));
                        }
                        self.clip_last = text.to_string();
                        clip::set_text(text, m["html"].as_str());
                    }
                }
            }
            Some("bye") => {
                let key = self.hosts[i].key;
                self.close_host(key, false);
            }
            Some(t @ ("fls" | "fget" | "fcancel" | "fmk" | "frm" | "fmv")) => self.host_fm(i, t, &m),
            Some("modes") => self.host_modes(i),
            Some("setmode") => self.host_setmode(i, &m),
            Some("vdisplay") => self.host_vdisplay(i, &m),
            Some("term") => self.host_term(i, &m),
            Some(t @ ("restart" | "privacy" | "special" | "lockend" | "draw" | "drawclear" | "switch" | "elevate")) => {
                self.host_action(i, t, &m);
            }
            Some(kind) if self.hosts[i].perms.control => {
                let kind: &'static str = match kind {
                    "down" => "down",
                    "scroll" => "scroll",
                    "key" | "text" => "key",
                    "up" => "up",
                    _ => "move",
                };
                // Test hook: MANYDESK_TESTNOINJECT=1 logs the viewer's input instead of playing it.
                if std::env::var_os("MANYDESK_TESTNOINJECT").is_some() {
                    if kind != "move" {
                        eprintln!("[input] {m}");
                    }
                    return;
                }
                let pos = self.hosts[i].screen.clone().and_then(|sc| self.input.handle(&sc, &m));
                let now = Instant::now();
                let h = &mut self.hosts[i];
                match (&mut h.pointer, pos) {
                    (Some(p), _) => {
                        if let Some((x, y)) = pos {
                            (p.x, p.y) = (x as f32, y as f32);
                        }
                        if kind != "up" {
                            p.kind = kind;
                        }
                        if kind == "down" {
                            p.click = Some(now);
                        }
                        p.at = now;
                    }
                    (None, Some((x, y))) => {
                        h.pointer = Some(Pointer { x: x as f32, y: y as f32, kind, at: now, click: (kind == "down").then_some(now) });
                    }
                    (None, None) => {}
                }
            }
            _ => {}
        }
    }

    // ------------------------------------------------- files ---

    pub fn send_files(&mut self, sid: Option<u32>, paths: Vec<PathBuf>) {
        let Some(s) = self.session(sid) else { return };
        crate::rt::spawn(async move {
            let cancel = AtomicBool::new(false);
            for p in paths {
                let name = p.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "file".into());
                let Some((f, size)) = fm::open_file(&p).await else {
                    bus::emit("toast", json!({ "text": format!("{name}: {}", tf("fm.skipped", &[("n", "1")])), "error": true }));
                    continue;
                };
                let id = rv::random_topic()[..16].to_string();
                let _turn = s.file_turn().await;
                if s.send_text(true, &json!({ "t": "fstart", "id": id, "name": name, "size": size }).to_string()).await.is_err() {
                    break;
                }
                match fm::send_contents(&s, f, &cancel, |_| {}).await {
                    Ok(fm::Contents::Whole { size, sha }) => {
                        let _ = s.send_text(true, &json!({ "t": "fend", "id": id, "size": size, "sha": sha }).to_string()).await;
                        bus::emit("toast", json!({ "text": tf("file.sent", &[("who", ""), ("f", &name)]).trim_start_matches(": ").to_string() }));
                    }
                    Ok(r) => {
                        let _ = s.send_text(true, &json!({ "t": "fstop", "id": id }).to_string()).await;
                        if let fm::Contents::Unreadable(e) = r {
                            bus::emit("toast", json!({ "text": format!("{name}: {e}"), "error": true }));
                        }
                    }
                    Err(_) => break,
                }
            }
        });
    }

    fn incoming_of(&mut self, sid: u32) -> Option<&mut Option<Incoming>> {
        if let Some(t) = self.tabs.iter_mut().find(|t| t.sid == Some(sid)) {
            return Some(&mut t.incoming);
        }
        self.hosts.iter_mut().find(|h| h.sid == Some(sid)).map(|h| &mut h.incoming)
    }

    fn file_text(&mut self, sid: u32, text: &str) {
        let Ok(m) = serde_json::from_str::<Value>(text) else { return };
        // a file we sent did not get there whole
        if m["t"] == "fbad" {
            if self.tabs.iter().any(|t| t.sid == Some(sid) && t.state == TabState::Live) || self.hosts.iter().any(|h| h.sid == Some(sid) && h.auth.is_none()) {
                let cut = |k: &str| m[k].as_str().unwrap_or("").chars().take(120).collect::<String>();
                self.toast(tf("file.notIn", &[("f", &cut("f")), ("e", &cut("e"))]), true);
            }
            return;
        }
        // A host takes files only with the permission (clipboard pictures: see clip.rs).
        let clip = m["fm"].as_str().is_some_and(|b| b.starts_with("clip-"));
        if !clip && self.hosts.iter().any(|h| h.sid == Some(sid) && !h.perms.files) {
            return;
        }
        if m["fm"].is_string() {
            self.fm_file_text(sid, &m);
            return;
        }
        match m["t"].as_str() {
            Some("fstart") => {
                let name = sanitize(m["name"].as_str().unwrap_or("file"));
                let id = m["id"].as_str().unwrap_or("").to_string();
                match fm::create_unique(&store::downloads().join(&name)) {
                    Ok((path, file)) => {
                        self.writer(sid).open(json!({ "id": id, "name": name }).to_string(), path, file);
                        self.set_incoming(sid, Some(Incoming { id, batch: None }));
                    }
                    Err(e) => {
                        self.set_incoming(sid, None);
                        self.file_failed(sid, &id, &name, &e.to_string());
                    }
                }
            }
            Some(end @ ("fend" | "fstop")) => {
                let Some(slot) = self.incoming_of(sid) else { return };
                if slot.as_ref().is_some_and(|i| i.batch.is_none() && m["id"] == i.id.as_str()) {
                    *slot = None;
                    if end == "fend" {
                        self.writer(sid).end(&m);
                    } else {
                        self.writer(sid).abort();
                    }
                }
            }
            _ => {}
        }
    }

    fn set_incoming(&mut self, sid: u32, inc: Option<Incoming>) {
        if let Some(slot) = self.incoming_of(sid) {
            *slot = inc;
        }
    }

    /// The thread that writes what session `sid` receives.
    fn writer(&mut self, sid: u32) -> &crate::recv::Writer {
        self.writers.entry(sid).or_insert_with(|| crate::recv::Writer::start(move |d| bus::received(sid, d)))
    }

    /// What the writer did (recv.rs). A file's tag says what it is for: {"fm": batch} or
    /// {"id", "name"}.
    fn on_received(&mut self, sid: u32, d: crate::recv::Done) {
        use crate::recv::Done;
        let parse = |tag: &str| serde_json::from_str::<Value>(tag).unwrap_or_default();
        match d {
            Done::Saved { tag, path } => {
                if let Some(name) = parse(&tag)["name"].as_str() {
                    self.toasts.push(Toast { text: tf("file.received", &[("who", ""), ("f", name)]).trim_start_matches(": ").into(), error: false, until: Instant::now() + Duration::from_secs(10), path: Some(path) });
                }
            }
            Done::Failed { tag, error } => {
                let tag = parse(&tag);
                match tag["fm"].as_str() {
                    Some(batch) => self.batch_failed(sid, batch, &error),
                    None => self.file_failed(sid, tag["id"].as_str().unwrap_or(""), tag["name"].as_str().unwrap_or(""), &error),
                }
            }
            Done::Mark(m) => self.fm_done(sid, &m),
        }
    }

    /// A single file did not get here whole: both sides say so.
    fn file_failed(&mut self, sid: u32, id: &str, name: &str, e: &str) {
        eprintln!("[recv] {name}: {e}");
        self.toast(tf("file.notIn", &[("f", name), ("e", e)]), true);
        let Some(s) = self.session(Some(sid)) else { return };
        let msg = json!({ "t": "fbad", "id": id, "f": name, "e": e }).to_string();
        crate::rt::spawn(async move {
            let _ = s.send_text(true, &msg).await;
        });
    }

    /// Part of a batch could not be written: it fails as a whole, and its sender stops.
    fn batch_failed(&mut self, sid: u32, batch: &str, e: &str) {
        eprintln!("[recv] batch {batch}: {e}");
        if self.rx_failed.insert((sid, batch.to_string()), e.to_string()).is_some() {
            return;
        }
        let clip = batch.starts_with("clip-");
        if let Some(i) = self.tabs.iter().position(|t| t.sid == Some(sid)) {
            if let Some(tr) = self.tabs[i].fm.transfer(batch) {
                tr.error = e.to_string();
            }
            if !clip {
                return self.ctl(Some(sid), json!({ "t": "fcancel", "rid": batch }));
            }
        } else if !clip || batch.starts_with("clip-paste-") {
            return self.ctl(Some(sid), json!({ "t": "ferr", "rid": batch, "e": e }));
        }
        self.toast(tf("file.notIn", &[("f", &t("perm.clipboard")), ("e", e)]), true);
    }

    fn on_file_bytes(&mut self, sid: u32, chunk: crate::mdp::session::Chunk) {
        let Some(Some(inc)) = self.incoming_of(sid) else { return };
        let batch = inc.batch.clone();
        if let (Some(b), Some(tab)) = (batch, self.tabs.iter_mut().find(|t| t.sid == Some(sid))) {
            if let Some(tr) = tab.fm.transfer(&b) {
                tr.done += chunk.data.len() as u64;
            }
        }
        self.writer(sid).data(chunk);
    }

    /// A file manager copy arriving: downloads (viewer) or uploads (host).
    fn fm_file_text(&mut self, sid: u32, m: &Value) {
        let batch = m["fm"].as_str().unwrap_or("").to_string();
        let tab = self.tabs.iter().position(|t| t.sid == Some(sid));
        let host = self.hosts.iter().position(|h| h.sid == Some(sid));
        // where the batch goes: the folder the viewer picked, or the one an upload names
        let clip = batch.starts_with("clip-");
        let base = match (tab, host) {
            _ if clip => self.clip_allowed(sid, &batch).then(|| clip::clip_dir(&batch)).flatten(),
            (Some(i), _) => self.tabs[i].fm.dests.get(&batch).cloned(),
            (_, Some(_)) => m["dir"].as_str().map(PathBuf::from).filter(|p| p.is_absolute() && p.is_dir()),
            _ => None,
        };
        match m["t"].as_str() {
            Some("fstart") => {
                if let Some(i) = tab {
                    if let Some(tr) = self.tabs[i].fm.transfer(&batch) {
                        tr.total = m["total"].as_u64().unwrap_or(tr.total);
                    }
                }
                self.set_incoming(sid, None);
                let rel = m["rel"].as_str().unwrap_or("");
                let empty_dir = m["d"].as_bool().unwrap_or(false);
                let Some(path) = base.and_then(|b| fm::target(&b, rel, empty_dir)) else {
                    // (a clipboard batch this side does not take is ignored)
                    if !clip {
                        self.batch_failed(sid, &batch, &format!("{rel}: {}", std::io::Error::from(std::io::ErrorKind::InvalidFilename)));
                    }
                    return;
                };
                let made = if empty_dir {
                    std::fs::create_dir_all(&path)
                } else {
                    fm::create_unique(&path).map(|(path, file)| {
                        self.writer(sid).open(json!({ "fm": batch }).to_string(), path, file);
                        self.set_incoming(sid, Some(Incoming { id: batch.clone(), batch: Some(batch.clone()) }));
                    })
                };
                // not writable (a phone without storage access, say): the copy says so
                if let Err(e) = made {
                    self.batch_failed(sid, &batch, &e.to_string());
                }
            }
            Some("fend") => {
                let Some(slot) = self.incoming_of(sid) else { return };
                if slot.as_ref().is_some_and(|inc| inc.id == batch) {
                    *slot = None;
                    if m["x"].as_bool().unwrap_or(false) {
                        self.writer(sid).abort();
                    } else {
                        self.writer(sid).end(m);
                    }
                }
            }
            // handled once the files before it are on the disk (fm_done)
            Some("fdone") => self.writer(sid).mark(m.clone()),
            _ => {}
        }
    }

    /// A batch is over, and everything that came of it written (or not: `rx_failed`).
    fn fm_done(&mut self, sid: u32, m: &Value) {
        let batch = m["fm"].as_str().unwrap_or("").to_string();
        let tab = self.tabs.iter().position(|t| t.sid == Some(sid));
        let host = self.hosts.iter().position(|h| h.sid == Some(sid));
        let failed = self.rx_failed.remove(&(sid, batch.clone()));
        let skipped = m["skip"].as_u64().unwrap_or(0);
        let (cancelled, mut e) = (m["x"].as_bool().unwrap_or(false), m["e"].as_str().unwrap_or("").to_string());
        if let Some(f) = failed {
            e = f;
        }
        if batch.starts_with("clip-") {
            if !cancelled && e.is_empty() && self.clip_allowed(sid, &batch) {
                self.clip_received(sid, &batch);
            }
            return;
        }
        if let Some(i) = tab {
            let f = &mut self.tabs[i].fm;
            f.dests.remove(&batch);
            let mut dest = None;
            if let Some(tr) = f.transfer(&batch) {
                tr.finished = true;
                tr.cancelled = cancelled;
                if e.is_empty() && !cancelled && skipped > 0 {
                    e = tf("fm.skipped", &[("n", &skipped.to_string())]);
                }
                if !e.is_empty() || tr.error.is_empty() {
                    tr.error = e;
                }
                if !cancelled && tr.error.is_empty() {
                    tr.done = tr.done.max(tr.total);
                }
                dest = Some(tr.dest.clone());
            }
            if dest.is_some_and(|d| d == f.local.path) {
                let p = f.local.path.clone();
                f.list_local(&p);
            }
        } else if let (Some(i), Some(dir)) = (host, m["dir"].as_str()) {
            if !cancelled && e.is_empty() {
                let who = self.hosts[i].req.name.clone();
                let dir = dir.to_string();
                self.toasts.push(Toast { text: tf("fm.hostPut", &[("who", &who), ("dir", &dir)]), error: false, until: Instant::now() + Duration::from_secs(10), path: Some(PathBuf::from(dir)) });
            }
        }
    }

    // ------------------------------------------------- file manager: host ---

    /// The viewer browses and copies from this computer (needs the files permission).
    fn host_fm(&mut self, i: usize, kind: &str, m: &Value) {
        let rid = m["rid"].as_str().unwrap_or("").to_string();
        let Some(s) = self.session(self.hosts[i].sid) else { return };
        if !self.hosts[i].perms.files {
            self.ctl(self.hosts[i].sid, json!({ "t": "ferr", "rid": rid, "e": t("fm.denied") }));
            return;
        }
        let strs = |v: &Value| -> Vec<String> { v.as_array().map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect()).unwrap_or_default() };
        match kind {
            "fls" => {
                let path = m["path"].as_str().unwrap_or("").to_string();
                crate::rt::spawn(async move {
                    let reply = tokio::task::spawn_blocking(move || fm::list_reply(&rid, &path)).await.unwrap_or_default();
                    let _ = s.send_text(false, &reply.to_string()).await;
                });
            }
            "fget" => {
                let paths: Vec<PathBuf> = strs(&m["paths"]).into_iter().map(PathBuf::from).filter(|p| p.is_absolute()).collect();
                let who = self.hosts[i].req.name.clone();
                self.toast(tf("fm.hostGet", &[("who", &who), ("n", &paths.len().to_string())]), false);
                let cancel = Arc::new(AtomicBool::new(false));
                self.hosts[i].fm_cancel.insert(rid.clone(), cancel.clone());
                crate::rt::spawn(async move {
                    let _ = fm::send_batch(s, paths, rid, None, cancel, |_, _| {}).await;
                });
            }
            "fcancel" => {
                if let Some(c) = self.hosts[i].fm_cancel.remove(&rid) {
                    c.store(true, Ordering::Relaxed);
                }
            }
            _ => {
                let op: Box<dyn FnOnce() -> std::io::Result<()> + Send> = match kind {
                    "fmk" => {
                        let p = PathBuf::from(m["path"].as_str().unwrap_or(""));
                        Box::new(move || if p.is_absolute() { std::fs::create_dir(&p) } else { Err(std::io::ErrorKind::InvalidInput.into()) })
                    }
                    "frm" => {
                        let ps: Vec<PathBuf> = strs(&m["paths"]).into_iter().map(PathBuf::from).filter(|p| p.is_absolute()).collect();
                        Box::new(move || ps.iter().try_for_each(|p| fm::remove(p)))
                    }
                    _ => {
                        let (from, to) = (PathBuf::from(m["from"].as_str().unwrap_or("")), PathBuf::from(m["to"].as_str().unwrap_or("")));
                        Box::new(move || {
                            if !from.is_absolute() || !to.is_absolute() || to.exists() {
                                return Err(std::io::ErrorKind::AlreadyExists.into());
                            }
                            std::fs::rename(&from, &to)
                        })
                    }
                };
                crate::rt::spawn(async move {
                    let r = tokio::task::spawn_blocking(op).await.unwrap_or_else(|e| Err(std::io::Error::other(e.to_string())));
                    let reply = match r {
                        Ok(()) => json!({ "t": "fok", "rid": rid }),
                        Err(e) => json!({ "t": "ferr", "rid": rid, "e": e.to_string() }),
                    };
                    let _ = s.send_text(false, &reply.to_string()).await;
                });
            }
        }
    }

    // ------------------------------------------------- file manager: viewer ---

    fn viewer_fm(&mut self, i: usize, m: &Value) {
        let (key, rid) = (self.tabs[i].key, m["rid"].as_str().unwrap_or("").to_string());
        let f = &mut self.tabs[i].fm;
        match m["t"].as_str() {
            Some("fls") => {
                if let Some(t) = rid.strip_prefix("probe-").and_then(|ms| ms.parse::<u128>().ok()) {
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0);
                    eprintln!("[probe] host answered in {} ms", now.saturating_sub(t));
                    return;
                }
                f.remote = Pane::from_reply(m);
            }
            Some("ferr") => {
                let e = m["e"].as_str().unwrap_or("").to_string();
                if let Some(tr) = f.transfer(&rid) {
                    tr.finished = true;
                    tr.error = e;
                    // an upload the host cannot write: no use sending the rest
                    if let Some(c) = f.cancels.get(&rid) {
                        c.store(true, Ordering::Relaxed);
                    }
                } else {
                    f.remote.loading = false;
                    f.remote.error = e;
                }
            }
            _ => {
                // fok: a remote change went through; show it
                let path = f.remote.path.clone();
                self.fm_ls(key, &path);
            }
        }
    }

    /// Opens or closes the file manager (first open lists both home folders).
    pub fn fm_toggle(&mut self, key: u32) {
        let Some(tab) = self.tab(key) else { return };
        // a file transfer session ends with its window (as in AnyDesk)
        if tab.mode == SessMode::Files && tab.fm.open {
            return self.close_tab(key);
        }
        tab.fm.open = !tab.fm.open;
        if tab.fm.open {
            tab.term_open = false;
        }
        if !tab.fm.open {
            return;
        }
        if tab.fm.local.path.is_empty() {
            tab.fm.list_local("");
        }
        if tab.fm.remote.path.is_empty() && !tab.fm.remote.loading {
            self.fm_ls(key, "");
        }
        if self.capture_tab == Some(key) {
            self.set_capture(None);
        }
    }

    /// Asks the host for a folder ("" = its home).
    pub fn fm_ls(&mut self, key: u32, path: &str) {
        let Some(tab) = self.tab(key) else { return };
        let rid = tab.fm.rid();
        tab.fm.remote.loading = true;
        tab.fm.remote.error.clear();
        let sid = tab.sid;
        self.ctl(sid, json!({ "t": "fls", "rid": rid, "path": path }));
    }

    pub fn fm_ls_local(&mut self, key: u32, path: &str) {
        if let Some(tab) = self.tab(key) {
            tab.fm.list_local(path);
        }
    }

    /// Copies `paths` (default: the selection) to the other side's open folder.
    pub fn fm_copy(&mut self, key: u32, upload: bool, paths: Option<Vec<String>>) {
        let Some(tab) = self.tab(key) else { return };
        let sid = tab.sid;
        let f = &mut tab.fm;
        let (sel, dest) = if upload { (f.local.selected_paths(), f.remote.path.clone()) } else { (f.remote.selected_paths(), f.local.path.clone()) };
        let paths = paths.unwrap_or(sel);
        if paths.is_empty() || dest.is_empty() {
            return;
        }
        let rid = f.rid();
        let name = fm::summary(&paths, |n| tf("fm.items", &[("n", &n.to_string())]));
        f.transfers.push(Transfer { id: rid.clone(), name, upload, dest: dest.clone(), ..Default::default() });
        if !upload {
            f.dests.insert(rid.clone(), PathBuf::from(&dest));
            self.ctl(sid, json!({ "t": "fget", "rid": rid, "paths": paths }));
            return;
        }
        let cancel = Arc::new(AtomicBool::new(false));
        f.cancels.insert(rid.clone(), cancel.clone());
        let Some(s) = self.session(sid) else { return };
        let sid = sid.unwrap_or(0);
        crate::rt::spawn(async move {
            let id = rid.clone();
            let r = fm::send_batch(s, paths.into_iter().map(PathBuf::from).collect(), rid, Some(dest), cancel, |done, total| {
                bus::emit("fm:progress", json!({ "sid": sid, "id": id, "done": done, "total": total }));
            })
            .await;
            bus::emit("fm:done", json!({ "sid": sid, "id": id, "x": r.as_ref().is_ok_and(|s| s.cancelled), "skip": r.as_ref().map_or(0, |s| s.skipped), "e": r.err().unwrap_or_default() }));
        });
    }

    /// Upload progress (reported by the sending task).
    fn on_fm_upload(&mut self, name: &str, v: &Value) {
        let sid = v["sid"].as_u64().map(|s| s as u32);
        let Some(i) = self.tabs.iter().position(|t| t.sid == sid) else { return };
        let (key, id) = (self.tabs[i].key, v["id"].as_str().unwrap_or(""));
        let f = &mut self.tabs[i].fm;
        let Some(tr) = f.transfer(id) else { return };
        if name == "fm:progress" {
            tr.done = v["done"].as_u64().unwrap_or(0);
            tr.total = v["total"].as_u64().unwrap_or(0);
            return;
        }
        tr.finished = true;
        tr.cancelled = v["x"].as_bool().unwrap_or(false);
        // (the host may have said before that it could not write it)
        if tr.error.is_empty() {
            tr.error = match (v["e"].as_str().unwrap_or(""), v["skip"].as_u64().unwrap_or(0)) {
                ("", n) if n > 0 && !tr.cancelled => tf("fm.skipped", &[("n", &n.to_string())]),
                (e, _) => e.to_string(),
            };
        }
        let dest = tr.dest.clone();
        f.cancels.remove(id);
        if dest == f.remote.path {
            self.fm_ls(key, &dest);
        }
    }

    pub fn fm_cancel(&mut self, key: u32, id: &str) {
        let Some(tab) = self.tab(key) else { return };
        let sid = tab.sid;
        let Some(tr) = tab.fm.transfer(id) else { return };
        if tr.finished {
            return;
        }
        if tr.upload {
            if let Some(c) = tab.fm.cancels.get(id) {
                c.store(true, Ordering::Relaxed);
            }
        } else {
            self.ctl(sid, json!({ "t": "fcancel", "rid": id }));
        }
    }

    /// New folder `name` in the open folder of one side.
    pub fn fm_mkdir(&mut self, key: u32, remote: bool, name: &str) {
        let Some(tab) = self.tab(key) else { return };
        let sid = tab.sid;
        let f = &mut tab.fm;
        if remote {
            let (rid, path) = (f.rid(), f.remote.join(name.trim()));
            self.ctl(sid, json!({ "t": "fmk", "rid": rid, "path": path }));
        } else {
            let path = f.local.join(name.trim());
            let r = std::fs::create_dir(&path);
            Self::fm_local_done(f, r);
        }
    }

    /// Deletes entries `names` of one side's open folder.
    pub fn fm_delete(&mut self, key: u32, remote: bool, names: &[String]) {
        let Some(tab) = self.tab(key) else { return };
        let sid = tab.sid;
        let f = &mut tab.fm;
        if remote {
            let (rid, paths): (String, Vec<String>) = (f.rid(), names.iter().map(|n| f.remote.join(n)).collect());
            self.ctl(sid, json!({ "t": "frm", "rid": rid, "paths": paths }));
        } else {
            let r = names.iter().try_for_each(|n| fm::remove(std::path::Path::new(&f.local.join(n))));
            Self::fm_local_done(f, r);
        }
    }

    pub fn fm_rename(&mut self, key: u32, remote: bool, old: &str, new: &str) {
        let Some(tab) = self.tab(key) else { return };
        let sid = tab.sid;
        let f = &mut tab.fm;
        if remote {
            let (rid, from, to) = (f.rid(), f.remote.join(old), f.remote.join(new.trim()));
            self.ctl(sid, json!({ "t": "fmv", "rid": rid, "from": from, "to": to }));
        } else {
            let (from, to) = (PathBuf::from(f.local.join(old)), PathBuf::from(f.local.join(new.trim())));
            let r = if to.exists() { Err(std::io::ErrorKind::AlreadyExists.into()) } else { std::fs::rename(&from, &to) };
            Self::fm_local_done(f, r);
        }
    }

    fn fm_local_done(f: &mut FileManager, r: std::io::Result<()>) {
        let path = f.local.path.clone();
        f.list_local(&path);
        if let Err(e) = r {
            f.local.error = e.to_string();
        }
    }

    // ------------------------------------------------- clipboard ---

    fn on_local_clipboard(&mut self, text: &str, html: Option<&str>) {
        if text == self.clip_last || text.is_empty() || text.len() > 1 << 20 {
            return;
        }
        self.clip_last = text.to_string();
        let msg = json!({ "t": "clip", "text": text, "html": html });
        for sid in self.clip_targets(false) {
            self.ctl(sid, msg.clone());
        }
    }

    // ------------------------------------------------- local network ---

    /// A ManyDesk answered on the LAN: a known one is online (and can be woken later); a
    /// direct IP we asked about is connected to.
    fn on_lan_peer(&mut self, v: &Value) {
        let id = v["id"].as_str().unwrap_or("").to_string();
        let ip = v["ip"].as_str().unwrap_or("").to_string();
        // A computer we know by its identity key must say so with it (ident.rs): another
        // one using its ID does not get to change where we reach it.
        let pinned = self.store.known_hosts.get(&id).cloned().unwrap_or_default();
        if crate::ident::check(&pinned, Ok(v["idk"].as_str())) == crate::ident::Check::Mismatch {
            return;
        }
        if let Some(r) = self.store.recent.iter_mut().find(|r| r.id == id) {
            let macs: Vec<String> = v["macs"].as_array().map(|a| a.iter().filter_map(|m| m.as_str().map(String::from)).collect()).unwrap_or_default();
            if (!macs.is_empty() && r.macs != macs) || r.ip != ip {
                if !macs.is_empty() {
                    r.macs = macs;
                }
                r.ip = ip.clone();
                self.store.save();
            }
            let busy = self.presence.get(&id).is_some_and(|(at, b)| *b && at.elapsed() < PRESENCE_FRESH);
            self.presence.insert(id.clone(), (Instant::now(), busy));
        }
        if self.ip_wait.as_ref().is_some_and(|(w, q, _, _)| w.to_string() == ip || v["q"].as_str() == Some(q.as_str())) {
            let mode = self.ip_wait.take().unwrap().2;
            self.connect_mode(&id, mode);
        }
    }

    /// Wake-on-LAN for a recent computer (its network cards are known from the LAN).
    pub fn wake(&mut self, id: &str) {
        let Some(r) = self.store.recent.iter().find(|r| r.id == id) else { return };
        let name = r.label();
        if r.macs.is_empty() {
            return self.toast(t("lan.noMac"), true);
        }
        if crate::lan::wake(&r.macs, r.ip.parse().ok()) {
            self.toast(tf("lan.woken", &[("who", &name)]), false);
            // it takes a while to boot: ask again for a minute
            self.last_poll = None;
        } else {
            self.toast(t("lan.wakeFailed"), true);
        }
    }

    pub fn set_lan_visible(&mut self, on: bool) {
        self.store.lan_visible = on;
        self.store.save();
        crate::lan::set_me(&self.name, on);
    }

    // ------------------------------------------------- presence ---

    fn poll_presence(&mut self) {
        self.last_poll = Some(Instant::now());
        let ids: Vec<String> = self.store.recent.iter().map(|r| r.id.clone()).collect();
        self.ping_ids(ids);
    }

    /// Asks these computers whether they are online (answers arrive as "pong").
    fn ping_ids(&mut self, ids: Vec<String>) {
        let (rv, topic, base) = (self.rv.clone(), self.presence_topic.clone(), self.presence_key);
        crate::rt::spawn_blocking(move || {
            for id in ids {
                // each computer gets a reply key of its own, so its answer can speak only for
                // itself (with one shared key, any pinged computer could rename the others)
                let (_, key) = rv::derive_key(&base, &id);
                let obj = json!({ "t": "ping", "reply": topic, "k": key, "ts": rv::now_ms() });
                let content = rv::seal(&rv::key_for_id(&id), &obj);
                let (rv, t) = (rv.clone(), rv::topic_for_id(&id));
                crate::rt::spawn(async move {
                    rv.publish(&t, &content).await;
                });
            }
        });
    }

    fn on_pong(&mut self, id: &str, msg: Value) {
        if msg["t"] != "pong" {
            return;
        }
        let Some(r) = self.store.recent.iter_mut().find(|r| r.id == id) else { return };
        self.presence.insert(id.to_string(), (Instant::now(), msg["busy"].as_bool().unwrap_or(false)));
        if let Some(n) = msg["name"].as_str().filter(|n| !n.is_empty() && *n != r.name) {
            r.name = n.chars().take(60).collect();
            self.store.save();
        }
    }

    fn answer_ping(&mut self, msg: &Value) {
        let reply = msg["reply"].as_str().unwrap_or("").to_string();
        if !self.store.presence || !is_hex64(&reply) {
            return;
        }
        let now = Instant::now();
        if self.pong_log.get(&reply).is_some_and(|t| now.duration_since(*t) < Duration::from_secs(3)) {
            return;
        }
        if now.duration_since(self.pong_window.0) > Duration::from_secs(60) {
            self.pong_window = (now, 0);
        }
        self.pong_window.1 += 1;
        if self.pong_window.1 > 60 {
            return;
        }
        if self.pong_log.len() > 500 {
            self.pong_log.clear();
        }
        self.pong_log.insert(reply.clone(), now);
        let Some(key) = msg["k"].as_str().and_then(rv::import_session_key) else { return };
        let busy = self.hosts.len() >= MAX_HOST;
        self.send(&reply, &key, json!({ "t": "pong", "id": self.store.my_id, "name": self.name, "os": platform(), "busy": busy }));
    }

    pub fn new_id(&mut self) {
        self.rv.unsubscribe(&self.my_topic);
        self.store.my_id = rv::random_id();
        self.store.save();
        self.my_topic = rv::topic_for_id(&self.store.my_id);
        self.rv.subscribe(&self.my_topic, true);
        let id = self.store.my_id.clone();
        crate::rt::spawn_blocking(move || rv::key_for_id(&id));
    }

    // ------------------------------------------------- stats ---

    fn update_stats(&mut self) {
        let now = Instant::now();
        for i in 0..self.tabs.len() {
            if self.tabs[i].state != TabState::Live || self.tabs[i].stats_prev.is_some_and(|p| now.duration_since(p.1) < Duration::from_millis(1500)) {
                continue;
            }
            let Some(s) = self.session(self.tabs[i].sid) else { continue };
            let st = s.stats();
            let tab = &mut self.tabs[i];
            let (fps, size, dec) = tab.feed.as_ref().map(|f| (f.shared.fps(), *f.shared.size.lock().unwrap(), *f.shared.decoder.lock().unwrap())).unwrap_or_default();
            let recv = st["recv"].as_u64().unwrap_or(0);
            // What actually arrived here, for the host's quality control: only the receiving
            // end knows what a slow link carried (the sender counts bytes before they are
            // lost or queued). Older hosts ignore the message.
            let rate = tab.stats_prev.map(|(b, at)| recv.saturating_sub(b) as f64 * 8.0 / now.duration_since(at).as_secs_f64().max(0.1));
            let sid = tab.sid;
            tab.stats = fmt_stats(&st, recv, &mut tab.stats_prev, fps, size, dec);
            if let Some(bps) = rate {
                self.ctl(sid, json!({ "t": "rate", "bps": bps.round() }));
            }
        }
        for i in 0..self.hosts.len() {
            if self.hosts[i].state != HostState::Live {
                continue;
            }
            let Some(s) = self.session(self.hosts[i].sid) else { continue };
            if now.duration_since(self.hosts[i].last_tick) >= Duration::from_secs(2) {
                self.hosts[i].last_tick = now;
                let st = s.stats();
                // a fresh report from the viewer, or 0: not known (an older viewer)
                let carried = self.hosts[i].rx_rate.filter(|(_, at)| at.elapsed() < Duration::from_secs(5)).map_or(0.0, |(b, _)| b);
                if self.hosts[i].quality.tick(&st["video"], st["rtt"].as_f64().unwrap_or(0.0), st["cwnd"].as_f64().unwrap_or(0.0), carried) {
                    self.apply_quality(i);
                }
                let h = &mut self.hosts[i];
                let v = &st["video"];
                let size = (v["frameWidth"].as_u64().unwrap_or(0) as usize, v["frameHeight"].as_u64().unwrap_or(0) as usize);
                let imp = v["encoderImplementation"].as_str().unwrap_or("");
                let sent = st["sent"].as_u64().unwrap_or(0);
                h.stats = fmt_stats(&st, sent, &mut h.stats_prev, v["framesPerSecond"].as_f64().unwrap_or(0.0), size, imp);
                // Windows: the UAC prompt or lock screen is up (it is out of our reach)
                #[cfg(windows)]
                if h.req.mode == SessMode::Desktop && !crate::signin() {
                    let secure = crate::platform::elevate::secure_desktop();
                    if secure != h.secure_sent {
                        h.secure_sent = secure;
                        let sid = h.sid;
                        self.ctl(sid, json!({ "t": "secure", "on": secure }));
                    }
                }
                let h = &mut self.hosts[i];
                // Live for a while and not one frame captured: the screen can't be read
                // here (macOS: Screen Recording permission). Say so on both ends.
                let frames = v["framesEncoded"].as_u64().unwrap_or(0);
                let waited = h.live_since.is_some_and(|t| now.duration_since(t) > Duration::from_secs(12));
                if frames == 0 && waited && h.auth.is_none() && !h.no_picture_sent && h.req.mode == SessMode::Desktop {
                    h.no_picture_sent = true;
                    eprintln!("[host] no frame captured 12 s after the session started (screen recording permission?)");
                    let sid = h.sid;
                    self.ctl(sid, json!({ "t": "nopicture", "os": platform() }));
                    self.toast(t("cap.noPictureHost"), true);
                    self.perms = perms::status();
                    if cfg!(target_os = "macos") {
                        perms::request(true);
                    }
                }
            }
        }
    }
}

fn fmt_stats(st: &Value, bytes: u64, prev: &mut Option<(u64, Instant)>, fps: f64, size: (usize, usize), imp: &str) -> String {
    let now = Instant::now();
    let kbps = prev.map(|(b, t)| (bytes.saturating_sub(b) as f64 * 8.0) / now.duration_since(t).as_secs_f64() / 1000.0).unwrap_or(0.0);
    *prev = Some((bytes, now));
    let mut parts = vec![if st["relay"].as_bool().unwrap_or(false) {
        // a relay reached over TCP/TLS (the network lets no UDP out): say so
        match st["via"].as_str() {
            Some(v @ ("tcp" | "tls")) => format!("{} · {}", t("st.relay"), v.to_uppercase()),
            Some(v @ ("tcp+proxy" | "tls+proxy")) => format!("{} · {} · {}", t("st.relay"), v[..3].to_uppercase(), t("st.proxy")),
            _ => t("st.relay"),
        }
    } else if st["lan"].as_bool().unwrap_or(false) {
        t("st.lan")
    } else {
        "P2P".into()
    }];
    if let Some(rtt) = st["rtt"].as_f64() {
        parts.push(format!("{} ms", rtt.round()));
    }
    if size.0 > 0 {
        parts.push(format!("{}×{}", size.0, size.1));
    }
    parts.push(format!("{} fps", fps.round()));
    parts.push(if imp.is_empty() { "H264".into() } else { format!("H264 · {imp}") });
    parts.push(if kbps > 1000.0 { format!("{:.1} Mbit/s", kbps / 1000.0) } else { format!("{} kbit/s", kbps.round()) });
    let total = (st["sent"].as_u64().unwrap_or(0) + st["recv"].as_u64().unwrap_or(0)) as f64 / 1_048_576.0;
    parts.push(tf("st.total", &[("mb", &if total < 10.0 { format!("{total:.1}") } else { format!("{}", total.round()) })]));
    parts.join("  ·  ")
}

/// The TURN server for a new session; a problem is shown and the session goes without.
async fn relay_server(cfg: crate::store::TurnCfg) -> Option<crate::mdp::turn::Server> {
    match crate::turncfg::server(cfg).await {
        Ok(s) => s,
        Err(e) => {
            bus::emit("toast", json!({ "text": tf("turn.notReady", &[("e", &e)]), "error": true }));
            None
        }
    }
}

fn reason_text(r: &str) -> String {
    match r {
        "bye" => t("peer.left"),
        "lost" => t("conn.lost"),
        "noroute" => t("conn.noRoute"),
        "noroute-turn" => t("conn.noRouteTurn"),
        other => tf("conn.failed", &[("e", other)]),
    }
}

/// Test hook helper: the US-layout key (KeyboardEvent.code) and Shift for an ASCII char.
fn us_key(c: char) -> Option<(&'static str, bool)> {
    const LETTERS: [&str; 26] = ["KeyA", "KeyB", "KeyC", "KeyD", "KeyE", "KeyF", "KeyG", "KeyH", "KeyI", "KeyJ", "KeyK", "KeyL", "KeyM", "KeyN", "KeyO", "KeyP", "KeyQ", "KeyR", "KeyS", "KeyT", "KeyU", "KeyV", "KeyW", "KeyX", "KeyY", "KeyZ"];
    const DIGITS: [&str; 10] = ["Digit0", "Digit1", "Digit2", "Digit3", "Digit4", "Digit5", "Digit6", "Digit7", "Digit8", "Digit9"];
    Some(match c {
        'a'..='z' => (LETTERS[(c as u8 - b'a') as usize], false),
        'A'..='Z' => (LETTERS[(c as u8 - b'A') as usize], true),
        '0'..='9' => (DIGITS[(c as u8 - b'0') as usize], false),
        ' ' => ("Space", false),
        '-' => ("Minus", false),
        '_' => ("Minus", true),
        '=' => ("Equal", false),
        '+' => ("Equal", true),
        '[' => ("BracketLeft", false),
        '{' => ("BracketLeft", true),
        ']' => ("BracketRight", false),
        '}' => ("BracketRight", true),
        '\\' => ("Backslash", false),
        '|' => ("Backslash", true),
        ';' => ("Semicolon", false),
        ':' => ("Semicolon", true),
        '\'' => ("Quote", false),
        '"' => ("Quote", true),
        ',' => ("Comma", false),
        '<' => ("Comma", true),
        '.' => ("Period", false),
        '>' => ("Period", true),
        '/' => ("Slash", false),
        '?' => ("Slash", true),
        '`' => ("Backquote", false),
        '~' => ("Backquote", true),
        '!' => ("Digit1", true),
        '@' => ("Digit2", true),
        '#' => ("Digit3", true),
        '$' => ("Digit4", true),
        '%' => ("Digit5", true),
        '^' => ("Digit6", true),
        '&' => ("Digit7", true),
        '*' => ("Digit8", true),
        '(' => ("Digit9", true),
        ')' => ("Digit0", true),
        _ => return None,
    })
}

fn test_fm_later(key: u32, step: u64, secs: u64) {
    crate::rt::spawn(async move {
        tokio::time::sleep(Duration::from_secs(secs)).await;
        bus::emit("test:fm", json!({ "tab": key, "step": step }));
    });
}

impl Core {
    /// MANYDESK_TESTFM: list, copy both ways, new folder, rename, delete, cancel — printed as "[testfm]".
    fn test_fm(&mut self, key: u32, step: u64) {
        let Some(tab) = self.tab(key) else { return };
        let f = &mut tab.fm;
        let names = |p: &Pane| p.entries.iter().map(|e| if e.d { format!("{}/", e.n) } else { e.n.clone() }).collect::<Vec<_>>().join(" ");
        eprintln!("[testfm] step {step}: local {} [{}] | remote {} [{}] err={:?}", f.local.path, names(&f.local), f.remote.path, names(&f.remote), f.remote.error);
        for t in &f.transfers {
            eprintln!("[testfm]   transfer {} {} up={} {}/{} finished={} cancelled={} err={:?}", t.id, t.name, t.upload, t.done, t.total, t.finished, t.cancelled, t.error);
        }
        let sel = |p: &mut Pane, want: &[&str]| p.selected = want.iter().map(|s| s.to_string()).collect();
        // wait for the host's listing, and for copies to finish
        if (step == 1 && f.remote.path.is_empty()) || (step == 2 && f.busy()) {
            return test_fm_later(key, step, 1);
        }
        match step {
            0 => self.fm_toggle(key),
            1 => {
                sel(&mut f.remote, &["Shared", "big.bin"]);
                sel(&mut f.local, &["Outbox"]);
                self.fm_copy(key, false, None);
                self.fm_copy(key, true, None);
                self.fm_mkdir(key, true, "made");
            }
            2 => self.fm_rename(key, true, "made", "renamed"),
            3 => self.fm_delete(key, true, &["renamed".to_string()]),
            4 => {
                sel(&mut f.remote, &["big.bin"]);
                self.fm_copy(key, false, None);
                let id = self.tab(key).and_then(|t| t.fm.transfers.last().map(|t| t.id.clone())).unwrap_or_default();
                self.fm_cancel(key, &id);
            }
            _ => return,
        }
        test_fm_later(key, step + 1, if step == 1 { 2 } else { 3 });
    }
}

fn sanitize(name: &str) -> String {
    let n: String = name.chars().map(|c| if "/\\:*?\"<>|".contains(c) || c.is_control() { '_' } else { c }).collect();
    let n = n.trim_start_matches('.').chars().take(200).collect::<String>();
    if n.is_empty() { "file".into() } else { n }
}

/// An address typed where an ID goes: "192.168.1.20", "fe80::1", "[::1]" (direct IP).
fn parse_ip(s: &str) -> Option<std::net::IpAddr> {
    let s = s.trim().trim_start_matches('[').trim_end_matches(']');
    if !s.contains(['.', ':']) {
        return None;
    }
    s.parse().ok()
}

#[cfg(test)]
mod zoom_tests {
    use super::zoom_step;

    #[test]
    fn a_pinch_zoom_asks_for_a_step_that_covers_it() {
        assert_eq!(zoom_step(1.0), 1.0);
        assert_eq!(zoom_step(1.02), 1.0);
        assert_eq!(zoom_step(1.3), 1.5);
        assert_eq!(zoom_step(1.97), 2.0);
        assert_eq!(zoom_step(2.4), 3.0);
        assert_eq!(zoom_step(9.0), 4.0);
    }
}
