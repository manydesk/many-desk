// Core → UI events: a name plus JSON (the same shapes the old web UI received), and raw
// media bytes per session. The UI drains them every frame.
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};

use serde_json::Value;

use crate::mdp::session::Chunk;

pub type Emit = Arc<dyn Fn(&'static str, Value) + Send + Sync>;

pub enum Msg {
    Event(&'static str, Value),
    /// binary file-transfer chunk for session `sid`
    File(u32, Chunk),
    /// what session `sid`'s file writer did (recv.rs)
    Received(u32, crate::recv::Done),
}

static TX: OnceLock<Mutex<Sender<Msg>>> = OnceLock::new();
static WAKE: OnceLock<egui::Context> = OnceLock::new();

pub fn init() -> Receiver<Msg> {
    let (tx, rx) = channel();
    let _ = TX.set(Mutex::new(tx));
    rx
}

/// Lets core threads wake the UI when something arrives.
pub fn set_waker(ctx: egui::Context) {
    let _ = WAKE.set(ctx);
}

pub fn wake() {
    if let Some(c) = WAKE.get() {
        c.request_repaint();
    }
}

/// One pass, now: for a new video picture. (egui answers `request_repaint` with two passes,
/// so things settle after a change — at 60 pictures a second that drew every one twice.
/// A request with any delay is answered with one.)
/// A pass after `d` (a check that waits on time, not on an event).
pub fn wake_after(d: std::time::Duration) {
    if let Some(c) = WAKE.get() {
        c.request_repaint_after(d);
    }
}

pub fn wake_once() {
    if let Some(c) = WAKE.get() {
        c.request_repaint_after(std::time::Duration::from_nanos(1));
    }
}

pub fn emit(name: &'static str, v: Value) {
    if let Some(tx) = TX.get() {
        let _ = tx.lock().unwrap().send(Msg::Event(name, v));
    }
    wake();
}

pub fn file(sid: u32, data: Chunk) {
    if let Some(tx) = TX.get() {
        let _ = tx.lock().unwrap().send(Msg::File(sid, data));
    }
    wake();
}

pub fn received(sid: u32, done: crate::recv::Done) {
    if let Some(tx) = TX.get() {
        let _ = tx.lock().unwrap().send(Msg::Received(sid, done));
    }
    wake();
}

pub fn emitter() -> Emit {
    Arc::new(emit)
}
