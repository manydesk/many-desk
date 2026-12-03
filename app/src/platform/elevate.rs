// Request elevation (as AnyDesk): the viewer asks, the person here approves Windows' UAC
// prompt, and from then on the input helper runs elevated for the session.
//
// Without it ManyDesk runs with the signed-in user's ordinary rights — a portable copy,
// and the installed one too (the service starts it with the user's token) — and Windows
// (UIPI) keeps its synthetic input away from every window run as administrator: Task
// Manager, regedit, an admin console, installers. The viewer's clicks there did nothing.
//
// How: this process makes two named pipes (`<pipe>` to the helper, `<pipe>-out` back; one
// instance each, local clients only) and starts itself elevated with `--elevated-input
// <pipe> <pid>` (ShellExecuteEx "runas": Windows asks the user). That copy checks both are
// served by the process that asked, starts the shipped input helper — exactly the shipped
// bytes, kept from being changed while it starts — with them as its stdin and stdout, and
// exits. The helper inherits the elevated token and speaks the usual protocol.
// (Two pipes, not one both ways: reads and writes on one synchronous handle wait for each
// other, so a read waiting for the helper's next answer held up every command.)
//
// The UAC prompt itself (and the lock screen, Ctrl+Alt+Del) is on the secure desktop,
// which only SYSTEM sees: `secure_desktop` tells the viewer why its picture stopped.
use std::fs::File;
use std::os::windows::io::{AsRawHandle, FromRawHandle};
use std::time::Duration;

use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, ERROR_PIPE_CONNECTED, HANDLE, INVALID_HANDLE_VALUE};
use windows_sys::Win32::Security::{GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY};
use windows_sys::Win32::Storage::FileSystem::{FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_ACCESS_INBOUND, PIPE_ACCESS_OUTBOUND};
use windows_sys::Win32::System::Pipes::{ConnectNamedPipe, CreateNamedPipeW, DisconnectNamedPipe, GetNamedPipeServerProcessId, PIPE_REJECT_REMOTE_CLIENTS, PIPE_TYPE_BYTE};
use windows_sys::Win32::System::StationsAndDesktops::{CloseDesktop, GetUserObjectInformationW, OpenInputDesktop, UOI_NAME};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, GetCurrentProcessId, OpenProcessToken};

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Whether this process runs elevated (as administrator, or as SYSTEM).
pub fn elevated() -> bool {
    unsafe {
        let mut tok: HANDLE = std::ptr::null_mut();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut tok) == 0 {
            return false;
        }
        let mut e = TOKEN_ELEVATION { TokenIsElevated: 0 };
        let mut len = 0u32;
        let ok = GetTokenInformation(tok, TokenElevation, &mut e as *mut _ as *mut _, std::mem::size_of::<TOKEN_ELEVATION>() as u32, &mut len);
        CloseHandle(tok);
        ok != 0 && e.TokenIsElevated != 0
    }
}

/// Whether the desktop that gets input now is not the user's: a UAC prompt, the lock
/// screen or Ctrl+Alt+Del. An ordinary process may not even open it.
pub fn secure_desktop() -> bool {
    unsafe {
        let h = OpenInputDesktop(0, 0, 0x0001 /* DESKTOP_READOBJECTS */);
        if h.is_null() {
            return true;
        }
        let mut buf = [0u16; 64];
        let mut need = 0u32;
        let ok = GetUserObjectInformationW(h as HANDLE, UOI_NAME, buf.as_mut_ptr() as *mut _, (buf.len() * 2) as u32, &mut need);
        CloseDesktop(h);
        if ok == 0 {
            return false;
        }
        let n = buf.iter().position(|c| *c == 0).unwrap_or(buf.len());
        !String::from_utf16_lossy(&buf[..n]).eq_ignore_ascii_case("Default")
    }
}

/// Our ends of the elevated helper's pipes: its input, and its answers.
pub struct Pipe {
    pub to: File,
    pub from: File,
}

impl Pipe {
    /// Ends the session with the helper: it reads end-of-file and quits.
    pub fn disconnect(&self) {
        unsafe {
            DisconnectNamedPipe(self.to.as_raw_handle() as HANDLE);
            DisconnectNamedPipe(self.from.as_raw_handle() as HANDLE);
        }
    }
}

/// One end of a new pipe, served by this process only (an error if the name is taken).
fn serve(name: &str, outbound: bool) -> Result<File, String> {
    let mode = if outbound { PIPE_ACCESS_OUTBOUND } else { PIPE_ACCESS_INBOUND };
    let h = unsafe { CreateNamedPipeW(wide(name).as_ptr(), mode | FILE_FLAG_FIRST_PIPE_INSTANCE, PIPE_TYPE_BYTE | PIPE_REJECT_REMOTE_CLIENTS, 1, 64 * 1024, 64 * 1024, 0, std::ptr::null()) };
    if h == INVALID_HANDLE_VALUE {
        return Err(format!("pipe: {}", unsafe { GetLastError() }));
    }
    // owned from here: closed on every way out
    Ok(unsafe { File::from_raw_handle(h as _) })
}

/// Waits until a client is on `pipe` (in a thread: `name` is opened by us to end the wait).
fn accept(pipe: &File, name: &str, wait: Duration) -> bool {
    let raw = pipe.as_raw_handle() as usize;
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let ok = unsafe { ConnectNamedPipe(raw as HANDLE, std::ptr::null_mut()) != 0 || GetLastError() == ERROR_PIPE_CONNECTED };
        let _ = tx.send(ok);
    });
    match rx.recv_timeout(wait) {
        Ok(ok) => ok,
        Err(_) => {
            let _ = std::fs::OpenOptions::new().read(true).open(name).or_else(|_| std::fs::OpenOptions::new().write(true).open(name));
            let _ = rx.recv_timeout(Duration::from_secs(2));
            false
        }
    }
}

/// Asks Windows (UAC, on this computer's screen) to start the elevated helper, and waits
/// for it. Blocks until the person here answered: run it off the UI thread.
pub fn start_helper() -> Result<Pipe, String> {
    use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    let mut rnd = [0u8; 16];
    rand::RngCore::fill_bytes(&mut rand::thread_rng(), &mut rnd);
    let name = format!(r"\\.\pipe\manydesk-input-{}", hex::encode(rnd));
    let out_name = format!("{name}-out");
    let to = serve(&name, true)?;
    let from = serve(&out_name, false)?;
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let params = format!("--elevated-input {name} {}", unsafe { GetCurrentProcessId() });
    let (verb, path, params) = (wide("runas"), wide(&exe.to_string_lossy()), wide(&params));
    // Test hook (test builds): MANYDESK_TESTNOUAC=1 leaves the prompt out — a test starts
    // the elevated copy itself (dist-native/vmtest/bridge.ps1), as no script may click Yes.
    let skip = crate::unsafe_hook("MANYDESK_TESTNOUAC").is_some();
    if skip {
        eprintln!("[elevate] test: waiting on {name} for pid {}", unsafe { GetCurrentProcessId() });
    }
    if !skip {
        unsafe {
            let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
            info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
            // no error box of Windows' own (it waited on the screen here for an OK, and the
            // call with it, when the prompt was cancelled or failed)
            info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI;
            info.lpVerb = verb.as_ptr();
            info.lpFile = path.as_ptr();
            info.lpParameters = params.as_ptr();
            info.nShow = 0;
            if ShellExecuteExW(&mut info) == 0 {
                return Err("declined".into());
            }
            if !info.hProcess.is_null() {
                CloseHandle(info.hProcess);
            }
        }
    }
    // the elevated copy connects within moments; if it never does, a connect of our own
    // ends the wait
    let wait = Duration::from_secs(if skip { 90 } else { 20 });
    if accept(&to, &name, wait) && accept(&from, &out_name, Duration::from_secs(5)) {
        Ok(Pipe { to, from })
    } else {
        Err("the helper did not connect".into())
    }
}

/// The elevated copy (`--elevated-input <pipe> <pid>`): connects the helper and exits.
pub fn bridge(args: &[String]) -> i32 {
    match bridge_inner(args) {
        Ok(()) => 0,
        Err(e) => {
            eprintln!("[elevate] {e}");
            1
        }
    }
}

fn bridge_inner(args: &[String]) -> Result<(), String> {
    use std::io::Read;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::process::CommandExt;
    use std::process::{Command, Stdio};
    let at = args.iter().position(|a| a == "--elevated-input").ok_or("args")?;
    let name = args.get(at + 1).ok_or("no pipe")?;
    let pid: u32 = args.get(at + 2).and_then(|p| p.parse().ok()).ok_or("no pid")?;
    if !name.starts_with(r"\\.\pipe\manydesk-input-") {
        return Err("not our pipe".into());
    }
    let input = std::fs::OpenOptions::new().read(true).open(name).map_err(|e| format!("pipe: {e}"))?;
    let output = std::fs::OpenOptions::new().write(true).open(format!("{name}-out")).map_err(|e| format!("pipe: {e}"))?;
    // only the ManyDesk that asked (and that the person here just approved) gets the helper
    for p in [&input, &output] {
        let mut server = 0u32;
        if unsafe { GetNamedPipeServerProcessId(p.as_raw_handle() as HANDLE, &mut server) } == 0 || server != pid {
            return Err("pipe served by another process".into());
        }
    }
    let path = crate::input::helper_file().ok_or("no helper")?;
    // The helper sits in the user's own folder: held open with no write or delete
    // sharing while it is checked and started, so nothing swaps it in between.
    let mut held = std::fs::OpenOptions::new().read(true).share_mode(0x1 /* FILE_SHARE_READ */).open(&path).map_err(|e| format!("helper: {e}"))?;
    let mut bytes = Vec::new();
    held.read_to_end(&mut bytes).map_err(|e| e.to_string())?;
    if bytes != crate::input::HELPER {
        return Err("helper differs from the shipped one".into());
    }
    Command::new(&path)
        .stdin(Stdio::from(input))
        .stdout(Stdio::from(output))
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000) // CREATE_NO_WINDOW
        .spawn()
        .map_err(|e| format!("start: {e}"))?;
    drop(held);
    Ok(())
}
