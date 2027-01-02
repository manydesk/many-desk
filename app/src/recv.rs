// Files arriving over a session, written off the UI thread: one writer thread per session.
// A file counts as received only when all of it is on the disk, its size and SHA-256 as the
// sender says (older senders say neither); anything less is deleted and reported.
use std::io::Write;
use std::path::PathBuf;
use std::sync::mpsc::{channel, Receiver, Sender};

use serde_json::Value;
use sha2::{Digest, Sha256};

use crate::mdp::session::Chunk;

const SYNC_FROM: u64 = 8 << 20;

enum Job {
    Open { tag: String, path: PathBuf, file: std::fs::File },
    Data(Chunk),
    End { size: Option<u64>, sha: Option<String> },
    Abort,
    Mark(Value),
}

/// What the writer reports.
#[derive(Debug, PartialEq)]
pub enum Done {
    /// the file opened with this tag is complete
    Saved { tag: String, path: PathBuf },
    /// it could not be written, or did not arrive whole (and is gone)
    Failed { tag: String, error: String },
    /// everything handed over before `mark` is done with
    Mark(Value),
}

/// Dropping it deletes a file still unfinished.
pub struct Writer(Sender<Job>);

impl Writer {
    pub fn start(report: impl Fn(Done) + Send + 'static) -> Writer {
        let (tx, rx) = channel();
        if let Err(e) = std::thread::Builder::new().name("file-in".into()).spawn(move || run(rx, report)) {
            eprintln!("[recv] no writer thread: {e}");
        }
        Writer(tx)
    }

    /// The next bytes go to `file` (just created at `path`). One file at a time: one still
    /// open is given up.
    pub fn open(&self, tag: String, path: PathBuf, file: std::fs::File) {
        let _ = self.0.send(Job::Open { tag, path, file });
    }

    pub fn data(&self, c: Chunk) {
        let _ = self.0.send(Job::Data(c));
    }

    /// The sender is through with the file ("fend": its "size" and "sha").
    pub fn end(&self, m: &Value) {
        let _ = self.0.send(Job::End { size: m["size"].as_u64(), sha: m["sha"].as_str().map(str::to_ascii_lowercase) });
    }

    /// The sender gave the file up.
    pub fn abort(&self) {
        let _ = self.0.send(Job::Abort);
    }

    pub fn mark(&self, v: Value) {
        let _ = self.0.send(Job::Mark(v));
    }
}

struct Open {
    tag: String,
    path: PathBuf,
    file: std::fs::File,
    size: u64,
    sha: Sha256,
}

impl Open {
    fn discard(self) {
        drop(self.file);
        let _ = std::fs::remove_file(&self.path);
    }
}

fn run(rx: Receiver<Job>, report: impl Fn(Done)) {
    let mut cur: Option<Open> = None;
    for job in rx {
        match job {
            Job::Open { tag, path, file } => {
                if let Some(o) = cur.replace(Open { tag, path, file, size: 0, sha: Sha256::new() }) {
                    o.discard();
                }
            }
            Job::Data(c) => {
                let Some(o) = cur.as_mut() else { continue };
                match o.file.write_all(&c.data) {
                    Ok(()) => {
                        o.size += c.data.len() as u64;
                        o.sha.update(&c.data);
                    }
                    // a full disk, say: the rest of this file is skipped
                    Err(e) => {
                        let o = cur.take().unwrap();
                        let tag = o.tag.clone();
                        o.discard();
                        report(Done::Failed { tag, error: e.to_string() });
                    }
                }
            }
            Job::End { size, sha } => {
                let Some(o) = cur.take() else { continue };
                let whole = size.is_none_or(|s| s == o.size) && sha.is_none_or(|s| s == hex::encode(o.sha.clone().finalize()));
                // some file systems (network drives) report a full disk only now; asked for big
                // files only, a folder of small ones would take far longer
                let synced = if o.size >= SYNC_FROM { o.file.sync_data() } else { Ok(()) };
                let error = if whole { synced.err().map(|e| e.to_string()) } else { Some(crate::i18n::t("file.incomplete")) };
                match error {
                    None => report(Done::Saved { tag: o.tag, path: o.path }),
                    Some(error) => {
                        let tag = o.tag.clone();
                        o.discard();
                        report(Done::Failed { tag, error });
                    }
                }
            }
            Job::Abort => {
                if let Some(o) = cur.take() {
                    o.discard();
                }
            }
            Job::Mark(v) => report(Done::Mark(v)),
        }
    }
    if let Some(o) = cur {
        o.discard();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::mpsc::channel;

    fn dir(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("md-recv-{name}-{}", rand::random::<u32>()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn writer() -> (Writer, Receiver<Done>) {
        let (tx, rx) = channel();
        (Writer::start(move |d| tx.send(d).unwrap()), rx)
    }

    fn open(w: &Writer, p: &std::path::Path) {
        w.open("t".into(), p.to_path_buf(), std::fs::File::create_new(p).unwrap());
    }

    fn sha(b: &[u8]) -> String {
        hex::encode(Sha256::digest(b))
    }

    #[test]
    fn a_whole_file_is_saved() {
        let (d, (w, rx)) = (dir("whole"), writer());
        let p = d.join("a");
        open(&w, &p);
        w.data(Chunk::new(b"hello ".to_vec()));
        w.data(Chunk::new(b"world".to_vec()));
        w.end(&json!({ "size": 11, "sha": sha(b"hello world") }));
        w.mark(json!(1));
        assert_eq!(rx.recv().unwrap(), Done::Saved { tag: "t".into(), path: p.clone() });
        assert_eq!(rx.recv().unwrap(), Done::Mark(json!(1)));
        assert_eq!(std::fs::read(&p).unwrap(), b"hello world");
        // an older sender says neither size nor hash
        let q = d.join("b");
        open(&w, &q);
        w.end(&json!({}));
        assert!(matches!(rx.recv().unwrap(), Done::Saved { .. }));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_short_or_changed_file_is_not() {
        let (d, (w, rx)) = (dir("short"), writer());
        for m in [json!({ "size": 4 }), json!({ "size": 3, "sha": sha(b"abd") })] {
            let p = d.join("a");
            open(&w, &p);
            w.data(Chunk::new(b"abc".to_vec()));
            w.end(&m);
            assert!(matches!(rx.recv().unwrap(), Done::Failed { .. }), "{m}");
            assert!(!p.exists());
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_write_error_is_reported_once() {
        let (d, (w, rx)) = (dir("error"), writer());
        let p = d.join("a");
        std::fs::write(&p, b"").unwrap();
        // opened for reading only: every write fails, as on a full disk
        w.open("t".into(), p.clone(), std::fs::File::open(&p).unwrap());
        w.data(Chunk::new(b"abc".to_vec()));
        w.data(Chunk::new(b"def".to_vec()));
        w.end(&json!({ "size": 6 }));
        w.mark(json!("end"));
        assert!(matches!(rx.recv().unwrap(), Done::Failed { .. }));
        assert_eq!(rx.recv().unwrap(), Done::Mark(json!("end")));
        assert!(!p.exists());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn an_unfinished_file_goes_with_the_session() {
        let (d, (w, rx)) = (dir("lost"), writer());
        let p = d.join("a");
        open(&w, &p);
        w.data(Chunk::new(b"abc".to_vec()));
        drop(w);
        assert!(rx.recv().is_err()); // the thread ended
        assert!(!p.exists());
        let _ = std::fs::remove_dir_all(d);
    }
}
