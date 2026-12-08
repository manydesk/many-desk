// Windows: the ManyDesk service, so a computer can be reached with nobody signed in.
//
// The service runs as LocalSystem and starts with Windows. Being in session 0 it draws
// nothing itself; it launches a copy of ManyDesk (--background) into the interactive
// console session and keeps it running there — after a sign-out, a restart, or while the
// sign-in screen is up. It also sends Ctrl+Alt+Del when a viewer asks (a service is the
// only thing allowed to), through a shared event the running app waits on.
//
//   manydesk --install-service     register and start it (needs admin)
//   manydesk --uninstall-service   stop and remove it
//   manydesk --service             the service entry point (called by Windows)
#![cfg(windows)]
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, Ordering};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::System::RemoteDesktop::*;
use windows_sys::Win32::System::Services::*;
use windows_sys::Win32::System::Environment::{CreateEnvironmentBlock, DestroyEnvironmentBlock};
use windows_sys::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows_sys::Win32::System::Threading::*;

const SERVICE_NAME: &str = "ManyDesk";
const SAS_EVENT: &str = r"Global\ManyDeskSAS";
/// The app asks the service to update ManyDesk (an installed copy, platform/update.rs).
const UPDATE_EVENT: &str = r"Global\ManyDeskUpdate";

fn wide(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(Some(0)).collect()
}

static STOP: AtomicBool = AtomicBool::new(false);
static mut STATUS_HANDLE: SERVICE_STATUS_HANDLE = std::ptr::null_mut();

/// Viewer asked for Ctrl+Alt+Del: signal the service's SAS worker (or, if we are the
/// session app, the service reads this event and calls SendSAS).
pub fn request_sas() -> Result<(), String> {
    use windows_sys::Win32::System::Threading::{OpenEventW, SetEvent};
    unsafe {
        let h = OpenEventW(0x0002 /* EVENT_MODIFY_STATE */, 0, wide(SAS_EVENT).as_ptr());
        if h.is_null() {
            return Err("service not running".into());
        }
        let ok = SetEvent(h) != 0;
        CloseHandle(h);
        if ok {
            Ok(())
        } else {
            Err("SetEvent".into())
        }
    }
}

/// Asks the service to look for an update and install it (the installed app cannot write
/// to Program Files; the service, as SYSTEM, downloads and checks the setup itself).
pub fn request_update() -> Result<(), String> {
    use windows_sys::Win32::System::Threading::{OpenEventW, SetEvent};
    unsafe {
        let h = OpenEventW(0x0002 /* EVENT_MODIFY_STATE */, 0, wide(UPDATE_EVENT).as_ptr());
        if h.is_null() {
            return Err("service not running".into());
        }
        let ok = SetEvent(h) != 0;
        CloseHandle(h);
        if ok {
            Ok(())
        } else {
            Err("SetEvent".into())
        }
    }
}

/// An event in the global namespace that the signed-in user's app may signal: SYSTEM and
/// administrators own it, authenticated users get SYNCHRONIZE | EVENT_MODIFY_STATE. (With the
/// default security of a SYSTEM process, a standard user's app could not open it.)
unsafe fn shared_event(name: &str) -> HANDLE {
    use windows_sys::Win32::Security::Authorization::ConvertStringSecurityDescriptorToSecurityDescriptorW;
    let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
    let sddl = wide("D:(A;;GA;;;SY)(A;;GA;;;BA)(A;;0x00100002;;;AU)");
    let ok = ConvertStringSecurityDescriptorToSecurityDescriptorW(sddl.as_ptr(), 1, &mut sd, std::ptr::null_mut()) != 0;
    let sa = SECURITY_ATTRIBUTES { nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32, lpSecurityDescriptor: sd, bInheritHandle: 0 };
    let h = CreateEventW(if ok { &sa } else { std::ptr::null() }, 0, 0, wide(name).as_ptr());
    if ok {
        LocalFree(sd as _);
    }
    h
}

/// Setups an earlier update left in the install folder's update directory. The one that
/// installed this version may still be finishing when the service starts: what cannot go
/// now goes on a later try.
fn remove_old_setups() {
    let Ok(exe) = std::env::current_exe() else { return };
    let Ok(entries) = std::fs::read_dir(exe.with_file_name("update")) else { return };
    for e in entries.flatten() {
        let p = e.path();
        if p.extension().is_some_and(|x| x.eq_ignore_ascii_case("exe")) {
            let _ = std::fs::remove_file(&p);
        }
    }
}

/// The service's update: the newest release's setup, checked against its SHA256SUMS,
/// downloaded into the install folder (only administrators can write there) and run
/// silently. The setup stops this service, replaces the files and starts it again.
fn service_update() {
    let log = |msg: &str| {
        if let Ok(exe) = std::env::current_exe() {
            let line = format!("{} {msg}\n", chrono::Local::now().format("%Y-%m-%d %H:%M:%S"));
            let path = exe.with_file_name("update").join("update.log");
            let _ = std::fs::OpenOptions::new().create(true).append(true).open(path).and_then(|mut f| std::io::Write::write_all(&mut f, line.as_bytes()));
        }
    };
    let _ = crate::mdp::tls::ring().install_default();
    let Ok(rt) = tokio::runtime::Builder::new_current_thread().enable_all().build() else { return };
    let r: Result<String, String> = rt.block_on(async {
        // Test hook, in the service's Environment (registry, administrators only):
        // MANYDESK_UPDATE_SETUP=<setup.exe> runs that setup instead of the newest release's
        if let Some(setup) = crate::unsafe_hook("MANYDESK_UPDATE_SETUP") {
            std::process::Command::new(&setup).arg("/S").spawn().map_err(|e| format!("start {setup}: {e}"))?;
            return Ok(format!("test setup {setup} started"));
        }
        // MANYDESK_UPDATE_CURRENT in the service's Environment (registry): test an update
        let cur = std::env::var("MANYDESK_UPDATE_CURRENT").unwrap_or_else(|_| env!("CARGO_PKG_VERSION").to_string());
        let Some(u) = super::update::check(&cur).await? else { return Ok(format!("{cur} is the newest")) };
        if u.sums.is_none() {
            return Err(format!("{}: no SHA256SUMS, not installed", u.version));
        }
        let dir = std::env::current_exe().map_err(|e| e.to_string())?.with_file_name("update");
        std::fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
        remove_old_setups();
        let setup = super::update::download(&u, &dir).await?;
        std::process::Command::new(&setup).arg("/S").spawn().map_err(|e| format!("start {}: {e}", setup.display()))?;
        Ok(format!("{cur} -> {}: {} started", u.version, setup.display()))
    });
    match r {
        Ok(m) => log(&m),
        Err(e) => log(&format!("update failed: {e}")),
    }
}

/// Where the service's program lives: a folder only administrators can write to. The
/// service runs as LocalSystem, so its file must not be one a standard user can replace —
/// registering a portable copy in Downloads would hand SYSTEM to anyone who can write there.
fn service_exe() -> Result<std::path::PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let pf = std::env::var_os("ProgramFiles").map(std::path::PathBuf::from).ok_or("no Program Files")?;
    if exe.starts_with(&pf) {
        return Ok(exe); // installed by the setup (or already the service's copy)
    }
    let dir = pf.join("ManyDesk");
    std::fs::create_dir_all(&dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let target = dir.join("ManyDesk.exe");
    // a running copy cannot be overwritten, but it can be renamed out of the way
    if target.exists() && std::fs::copy(&exe, &target).is_err() {
        let old = dir.join("ManyDesk.old.exe");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(&target, &old).map_err(|e| e.to_string())?;
    }
    std::fs::copy(&exe, &target).map_err(|e| format!("{}: {e}", target.display()))?;
    Ok(target)
}

/// Registers and starts the service (as an administrator: see `install_elevated`). An
/// existing registration is pointed at the protected copy too.
pub fn install() -> Result<(), String> {
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_ALL_ACCESS);
        if scm.is_null() {
            return Err("need administrator".into());
        }
        let exe = match service_exe() {
            Ok(e) => e,
            Err(e) => {
                CloseServiceHandle(scm);
                return Err(e);
            }
        };
        let cmd = wide(&format!("\"{}\" --service", exe.display()));
        let mut svc = CreateServiceW(
            scm,
            wide(SERVICE_NAME).as_ptr(),
            wide("ManyDesk Remote Access").as_ptr(),
            SERVICE_ALL_ACCESS,
            SERVICE_WIN32_OWN_PROCESS,
            SERVICE_AUTO_START,
            SERVICE_ERROR_NORMAL,
            cmd.as_ptr(),
            std::ptr::null(),
            std::ptr::null_mut(),
            std::ptr::null(),
            std::ptr::null(), // LocalSystem
            std::ptr::null(),
        );
        let err = GetLastError();
        if svc.is_null() && err == 1073 {
            // ERROR_SERVICE_EXISTS: keep it, on the protected path
            svc = OpenServiceW(scm, wide(SERVICE_NAME).as_ptr(), SERVICE_ALL_ACCESS);
            if !svc.is_null() {
                ChangeServiceConfigW(svc, SERVICE_NO_CHANGE, SERVICE_AUTO_START, SERVICE_NO_CHANGE, cmd.as_ptr(), std::ptr::null(), std::ptr::null_mut(), std::ptr::null(), std::ptr::null(), std::ptr::null(), std::ptr::null());
            }
        }
        if svc.is_null() {
            CloseServiceHandle(scm);
            return Err(format!("CreateService failed ({err})"));
        }
        // what it is, in the Services console
        let mut text = wide("Keeps this computer reachable through ManyDesk when nobody is signed in, and installs ManyDesk updates.");
        let desc = SERVICE_DESCRIPTIONW { lpDescription: text.as_mut_ptr() };
        ChangeServiceConfig2W(svc, SERVICE_CONFIG_DESCRIPTION, &desc as *const _ as *const _);
        // a crash does not end unattended access: Windows starts it again (5 s, 5 s, 30 s;
        // the count starts over after a day without one)
        let mut actions = [
            SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5_000 },
            SC_ACTION { Type: SC_ACTION_RESTART, Delay: 5_000 },
            SC_ACTION { Type: SC_ACTION_RESTART, Delay: 30_000 },
        ];
        let fail = SERVICE_FAILURE_ACTIONSW { dwResetPeriod: 86_400, lpRebootMsg: std::ptr::null_mut(), lpCommand: std::ptr::null_mut(), cActions: actions.len() as u32, lpsaActions: actions.as_mut_ptr() };
        ChangeServiceConfig2W(svc, SERVICE_CONFIG_FAILURE_ACTIONS, &fail as *const _ as *const _);
        StartServiceW(svc, 0, std::ptr::null());
        CloseServiceHandle(svc);
        CloseServiceHandle(scm);
    }
    Ok(())
}

pub fn uninstall() -> Result<(), String> {
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_ALL_ACCESS);
        if scm.is_null() {
            return Err("need administrator".into());
        }
        let svc = OpenServiceW(scm, wide(SERVICE_NAME).as_ptr(), SERVICE_ALL_ACCESS);
        if !svc.is_null() {
            let mut st: SERVICE_STATUS = std::mem::zeroed();
            ControlService(svc, SERVICE_CONTROL_STOP, &mut st);
            DeleteService(svc);
            CloseServiceHandle(svc);
        }
        CloseServiceHandle(scm);
    }
    // the copy `install` made for a portable ManyDesk (the setup's files are its uninstaller's)
    if let Some(dir) = std::env::var_os("ProgramFiles").map(|p| std::path::PathBuf::from(p).join("ManyDesk")) {
        if !dir.join("Uninstall.exe").exists() && std::env::current_exe().is_ok_and(|e| !e.starts_with(&dir)) {
            // the copy the service kept running in the user's session: without the service
            // it has no reason to stay, and its file could not be removed while it runs
            end_processes_of(&dir.join("ManyDesk.exe"));
            for f in ["ManyDesk.exe", "ManyDesk.old.exe"] {
                let p = dir.join(f);
                // Windows lets go of a just-ended program's file a moment later
                let mut gone = !p.exists();
                for _ in 0..20 {
                    if gone {
                        break;
                    }
                    gone = std::fs::remove_file(&p).is_ok();
                    if !gone {
                        std::thread::sleep(std::time::Duration::from_millis(250));
                    }
                }
                if !gone {
                    // still running (the copy the service started): gone at the next restart
                    unsafe {
                        windows_sys::Win32::Storage::FileSystem::MoveFileExW(wide(&p.to_string_lossy()).as_ptr(), std::ptr::null(), windows_sys::Win32::Storage::FileSystem::MOVEFILE_DELAY_UNTIL_REBOOT);
                    }
                }
            }
            let _ = std::fs::remove_dir_all(dir.join("update"));
            let _ = std::fs::remove_dir(&dir);
        }
    }
    Ok(())
}

/// Ends every process (but this one) whose program is `exe`, and waits for them to go.
fn end_processes_of(exe: &std::path::Path) {
    use windows_sys::Win32::System::Diagnostics::ToolHelp::{CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS};
    let want = exe.to_string_lossy().to_lowercase();
    unsafe {
        let snap = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0);
        if snap == INVALID_HANDLE_VALUE {
            return;
        }
        let mut e: PROCESSENTRY32W = std::mem::zeroed();
        e.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
        let mut more = Process32FirstW(snap, &mut e) != 0;
        while more {
            if e.th32ProcessID != GetCurrentProcessId() {
                let h = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION | PROCESS_TERMINATE | PROCESS_SYNCHRONIZE, 0, e.th32ProcessID);
                if !h.is_null() {
                    let mut buf = [0u16; 1024];
                    let mut len = buf.len() as u32;
                    if QueryFullProcessImageNameW(h, 0, buf.as_mut_ptr(), &mut len) != 0 && String::from_utf16_lossy(&buf[..len as usize]).to_lowercase() == want {
                        TerminateProcess(h, 0);
                        WaitForSingleObject(h, 5_000);
                    }
                    CloseHandle(h);
                }
            }
            more = Process32NextW(snap, &mut e) != 0;
        }
        CloseHandle(snap);
    }
}

/// `install` / `uninstall` from the app: done here when it runs as an administrator,
/// otherwise in an elevated copy of itself after Windows asked the user (UAC). Blocks
/// until that copy is done.
pub fn change_elevated(install_it: bool) -> Result<(), String> {
    let direct = if install_it { install() } else { uninstall() };
    match direct {
        Err(e) if e == "need administrator" => {}
        other => return other,
    }
    use windows_sys::Win32::UI::Shell::{ShellExecuteExW, SEE_MASK_FLAG_NO_UI, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW};
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let (verb, file, params) = (wide("runas"), wide(&exe.to_string_lossy()), wide(if install_it { "--install-service" } else { "--uninstall-service" }));
    unsafe {
        let mut info: SHELLEXECUTEINFOW = std::mem::zeroed();
        info.cbSize = std::mem::size_of::<SHELLEXECUTEINFOW>() as u32;
        // no error box of Windows' own (it waited on the screen here for an OK, and the
        // call with it, when the prompt was cancelled or failed)
        info.fMask = SEE_MASK_NOCLOSEPROCESS | SEE_MASK_FLAG_NO_UI;
        info.lpVerb = verb.as_ptr();
        info.lpFile = file.as_ptr();
        info.lpParameters = params.as_ptr();
        info.nShow = 0;
        if ShellExecuteExW(&mut info) == 0 || info.hProcess.is_null() {
            return Err("not approved".into());
        }
        WaitForSingleObject(info.hProcess, 60_000);
        CloseHandle(info.hProcess);
    }
    if installed() == install_it {
        Ok(())
    } else {
        Err("the service did not change".into())
    }
}

pub fn installed() -> bool {
    unsafe {
        let scm = OpenSCManagerW(std::ptr::null(), std::ptr::null(), SC_MANAGER_CONNECT);
        if scm.is_null() {
            return false;
        }
        let svc = OpenServiceW(scm, wide(SERVICE_NAME).as_ptr(), SERVICE_QUERY_STATUS);
        let yes = !svc.is_null();
        if yes {
            CloseServiceHandle(svc);
        }
        CloseServiceHandle(scm);
        yes
    }
}

/// Called when Windows starts the service (main.rs sees --service).
pub fn run() {
    unsafe {
        let table = [
            SERVICE_TABLE_ENTRYW { lpServiceName: wide(SERVICE_NAME).as_ptr() as *mut u16, lpServiceProc: Some(service_main) },
            SERVICE_TABLE_ENTRYW { lpServiceName: std::ptr::null_mut(), lpServiceProc: None },
        ];
        StartServiceCtrlDispatcherW(table.as_ptr());
    }
}

unsafe extern "system" fn handler(control: u32) {
    if control == SERVICE_CONTROL_STOP || control == SERVICE_CONTROL_SHUTDOWN {
        STOP.store(true, Ordering::SeqCst);
        set_state(SERVICE_STOP_PENDING);
    }
}

unsafe fn set_state(state: u32) {
    let mut st: SERVICE_STATUS = std::mem::zeroed();
    st.dwServiceType = SERVICE_WIN32_OWN_PROCESS;
    st.dwCurrentState = state;
    st.dwControlsAccepted = if state == SERVICE_RUNNING { SERVICE_ACCEPT_STOP | SERVICE_ACCEPT_SHUTDOWN } else { 0 };
    SetServiceStatus(STATUS_HANDLE, &mut st);
}

unsafe extern "system" fn service_main(_argc: u32, _argv: *mut *mut u16) {
    STATUS_HANDLE = RegisterServiceCtrlHandlerW(wide(SERVICE_NAME).as_ptr(), Some(handler));
    if STATUS_HANDLE.is_null() {
        return;
    }
    set_state(SERVICE_RUNNING);

    // The SAS event viewers trigger through request_sas(), and the app's update requests.
    let sas = shared_event(SAS_EVENT);
    let update = shared_event(UPDATE_EVENT);
    let updating = std::sync::Arc::new(AtomicBool::new(false));
    // the setup of the last update, once it has finished (it starts this service as its
    // last step, so give it a moment)
    std::thread::spawn(|| {
        for _ in 0..6 {
            std::thread::sleep(std::time::Duration::from_secs(10));
            remove_old_setups();
        }
    });

    let mut child: Option<HANDLE> = None;
    // Some while the child is the sign-in-screen copy (SYSTEM): the job holds it and every
    // process it starts (its opaque restart, lib.rs), and all of them end once someone
    // signs in, or when the service goes
    let mut child_job: Option<HANDLE> = None;
    let mut last_session = 0xFFFF_FFFFu32;
    // the signed-in user runs ManyDesk already (autostart, the Start menu): our copy left
    // at once; look again only now and then, less often while that goes on (5 s up to 15 s)
    let mut wait_until: Option<std::time::Instant> = None;
    let mut backoff = 0u64;
    // the session whose user ended ManyDesk ("Quit" in the tray icon's menu): no copy is
    // started there again until it signs out or another session takes the console
    let mut quit_in: Option<u32> = None;
    while !STOP.load(Ordering::SeqCst) {
        // Ctrl+Alt+Del requests
        if !sas.is_null() && WaitForSingleObject(sas, 0) == WAIT_OBJECT_0 {
            send_sas();
        }
        if !update.is_null() && WaitForSingleObject(update, 0) == WAIT_OBJECT_0 && !updating.swap(true, Ordering::SeqCst) {
            let flag = updating.clone();
            std::thread::spawn(move || {
                service_update();
                flag.store(false, Ordering::SeqCst);
            });
        }
        // Keep an app running in the active console session.
        let session = WTSGetActiveConsoleSessionId();
        // Someone signed in: the SYSTEM copy gives way to one running as that user (it
        // must not stay on behind the user's session with SYSTEM rights).
        if child_job.is_some() && session != 0xFFFF_FFFF && user_signed_in(session) {
            if let Some(job) = child_job.take() {
                windows_sys::Win32::System::JobObjects::TerminateJobObject(job, 0);
                if let Some(h) = child {
                    TerminateProcess(h, 0);
                    WaitForSingleObject(h, 5000);
                }
                CloseHandle(job);
            }
        }
        let alive = child.map(|h| WaitForSingleObject(h, 0) != WAIT_OBJECT_0).unwrap_or(false);
        if !alive {
            if let Some(h) = child.take() {
                let mut code = 0u32;
                let got = GetExitCodeProcess(h, &mut code) != 0;
                if got && code == crate::platform::instance::ALREADY_RUNNING as u32 {
                    backoff = (backoff * 2).clamp(5, 15);
                    wait_until = Some(std::time::Instant::now() + std::time::Duration::from_secs(backoff));
                } else if got && code == crate::platform::instance::QUIT as u32 {
                    quit_in = Some(last_session);
                    backoff = 0;
                } else {
                    backoff = 0;
                }
                CloseHandle(h);
            }
            // whatever the sign-in copy left running goes with it
            if let Some(job) = child_job.take() {
                CloseHandle(job);
            }
        }
        if quit_in.is_some_and(|q| q != session || !user_signed_in(session)) {
            quit_in = None;
        }
        let waiting = wait_until.is_some_and(|t| std::time::Instant::now() < t) && session == last_session;
        if session != 0xFFFF_FFFF && (!alive || session != last_session) && !waiting && quit_in.is_none() {
            wait_until = None;
            if let Some(h) = child.take() {
                CloseHandle(h);
            }
            if let Some(job) = child_job.take() {
                CloseHandle(job);
            }
            if let Some((h, job)) = launch_in_session(session) {
                child = Some(h);
                child_job = job;
                last_session = session;
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    }
    if let Some(h) = child.take() {
        CloseHandle(h);
    }
    if let Some(job) = child_job.take() {
        CloseHandle(job);
    }
    set_state(SERVICE_STOPPED);
}

/// SendSAS(FALSE) presses Ctrl+Alt+Del. It lives in sas.dll.
unsafe fn send_sas() {
    type SendSas = unsafe extern "system" fn(i32);
    let dll = LoadLibraryW(wide("sas.dll").as_ptr());
    if dll.is_null() {
        return;
    }
    let p = GetProcAddress(dll, b"SendSAS\0".as_ptr());
    if let Some(f) = p {
        let f: SendSas = std::mem::transmute(f);
        f(0);
    }
}

/// A user is signed in to `session`.
unsafe fn user_signed_in(session: u32) -> bool {
    let mut token: HANDLE = std::ptr::null_mut();
    if WTSQueryUserToken(session, &mut token) == 0 {
        return false;
    }
    CloseHandle(token);
    true
}

/// HKLM\SOFTWARE\ManyDesk: only administrators (and this service) can change it.
const REG_KEY: &str = r"SOFTWARE\ManyDesk";
/// The signed-in owner's settings folder, which the sign-in-screen copy reads.
const REG_OWNER: &str = "SigninConfigDir";

unsafe fn reg_set(name: &str, value: &str) {
    use windows_sys::Win32::System::Registry::*;
    let mut key: HKEY = std::ptr::null_mut();
    if RegCreateKeyExW(HKEY_LOCAL_MACHINE, wide(REG_KEY).as_ptr(), 0, std::ptr::null(), 0, KEY_SET_VALUE, std::ptr::null(), &mut key, std::ptr::null_mut()) != 0 {
        return;
    }
    let v = wide(value);
    RegSetValueExW(key, wide(name).as_ptr(), 0, REG_SZ, v.as_ptr() as *const u8, (v.len() * 2) as u32);
    RegCloseKey(key);
}

unsafe fn reg_get(name: &str) -> Option<String> {
    use windows_sys::Win32::System::Registry::*;
    let mut buf = vec![0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    if RegGetValueW(HKEY_LOCAL_MACHINE, wide(REG_KEY).as_ptr(), wide(name).as_ptr(), RRF_RT_REG_SZ, std::ptr::null_mut(), buf.as_mut_ptr() as *mut _, &mut size) != 0 {
        return None;
    }
    let n = buf.iter().position(|&c| c == 0).unwrap_or(0);
    Some(String::from_utf16_lossy(&buf[..n])).filter(|s| !s.is_empty())
}

/// Remembers where the signed-in user keeps ManyDesk's settings ({RoamingAppData}\
/// manydesk\ManyDesk\config, as `directories` places them): at the sign-in screen the
/// service's copy uses that user's unattended password and ID.
unsafe fn remember_owner(token: HANDLE) {
    use windows_sys::Win32::UI::Shell::{FOLDERID_RoamingAppData, SHGetKnownFolderPath};
    let mut p: windows_sys::core::PWSTR = std::ptr::null_mut();
    if SHGetKnownFolderPath(&FOLDERID_RoamingAppData, 0, token, &mut p) != 0 || p.is_null() {
        return;
    }
    let len = (0..).take_while(|&i| *p.add(i) != 0).count();
    let base = String::from_utf16_lossy(std::slice::from_raw_parts(p, len));
    windows::Win32::System::Com::CoTaskMemFree(Some(p as *const std::ffi::c_void));
    reg_set(REG_OWNER, &format!(r"{base}\manydesk\ManyDesk\config"));
}

/// Starts manydesk --background in `session` as the signed-in user (or, on the sign-in
/// screen, the restricted SYSTEM copy: the second value is true) so it can capture and
/// control that desktop.
/// The process, and for the sign-in-screen copy the job that holds it and its children.
unsafe fn launch_in_session(session: u32) -> Option<(HANDLE, Option<HANDLE>)> {
    let mut token: HANDLE = std::ptr::null_mut();
    if WTSQueryUserToken(session, &mut token) == 0 {
        // No user yet (sign-in screen): run as SYSTEM on the Winlogon desktop.
        return launch_system(session).map(|(h, job)| (h, Some(job)));
    }
    remember_owner(token);
    let exe = std::env::current_exe().ok()?;
    let mut cmd = wide(&format!("\"{}\" --background", exe.display()));
    let mut env: *mut std::ffi::c_void = std::ptr::null_mut();
    CreateEnvironmentBlock(&mut env, token, 0);
    let mut si: STARTUPINFOW = std::mem::zeroed();
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut desktop = wide(r"winsta0\default");
    si.lpDesktop = desktop.as_mut_ptr();
    let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
    let ok = CreateProcessAsUserW(
        token,
        std::ptr::null(),
        cmd.as_mut_ptr(),
        std::ptr::null(),
        std::ptr::null(),
        0,
        CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW,
        env,
        std::ptr::null(),
        &si,
        &mut pi,
    );
    if !env.is_null() {
        DestroyEnvironmentBlock(env);
    }
    CloseHandle(token);
    if ok != 0 {
        CloseHandle(pi.hThread);
        Some((pi.hProcess, None))
    } else {
        None
    }
}

/// Sign-in screen: a SYSTEM process on the Winlogon desktop (best effort — enough for
/// input; capturing the secure desktop depends on the Windows build's policy). It runs
/// restricted (--signin, lib.rs): only the owner's unattended password admits a viewer,
/// with input only; nobody at the screen can accept, change settings or open a shell.
unsafe fn launch_system(session: u32) -> Option<(HANDLE, HANDLE)> {
    use windows_sys::Win32::System::JobObjects::*;
    let proc = GetCurrentProcess();
    let mut tok: HANDLE = std::ptr::null_mut();
    if OpenProcessToken(proc, TOKEN_DUPLICATE | TOKEN_QUERY | TOKEN_ASSIGN_PRIMARY, &mut tok) == 0 {
        return None;
    }
    let mut dup: HANDLE = std::ptr::null_mut();
    let ok_dup = DuplicateTokenEx(tok, TOKEN_ALL_ACCESS, std::ptr::null(), SecurityIdentification, TokenPrimary, &mut dup);
    CloseHandle(tok);
    if ok_dup == 0 {
        return None;
    }
    SetTokenInformation(dup, TokenSessionId, &session as *const _ as *const _, std::mem::size_of::<u32>() as u32);
    let exe = std::env::current_exe().ok()?;
    let config = reg_get(REG_OWNER).map(|d| format!(" --config-dir \"{d}\"")).unwrap_or_default();
    let mut cmd = wide(&format!("\"{}\" --background --signin{config}", exe.display()));
    let mut si: STARTUPINFOW = std::mem::zeroed();
    si.cb = std::mem::size_of::<STARTUPINFOW>() as u32;
    let mut desktop = wide(r"winsta0\winlogon");
    si.lpDesktop = desktop.as_mut_ptr();
    let mut pi: PROCESS_INFORMATION = std::mem::zeroed();
    // A job, so that ending it ends the processes this copy starts too: its opaque restart
    // (lib.rs) is the one that runs, and it stayed on as SYSTEM behind the user's session.
    let job = CreateJobObjectW(std::ptr::null(), std::ptr::null());
    if job.is_null() {
        CloseHandle(dup);
        return None;
    }
    let mut limits: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = std::mem::zeroed();
    limits.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
    SetInformationJobObject(job, JobObjectExtendedLimitInformation, &limits as *const _ as *const _, std::mem::size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>() as u32);
    let ok = CreateProcessAsUserW(dup, std::ptr::null(), cmd.as_mut_ptr(), std::ptr::null(), std::ptr::null(), 0, CREATE_UNICODE_ENVIRONMENT | CREATE_NO_WINDOW | CREATE_SUSPENDED, std::ptr::null_mut(), std::ptr::null(), &si, &mut pi);
    CloseHandle(dup);
    if ok == 0 {
        CloseHandle(job);
        return None;
    }
    // in the job before it runs a single instruction, so nothing it starts escapes
    if AssignProcessToJobObject(job, pi.hProcess) == 0 {
        TerminateProcess(pi.hProcess, 0);
        CloseHandle(pi.hThread);
        CloseHandle(pi.hProcess);
        CloseHandle(job);
        return None;
    }
    ResumeThread(pi.hThread);
    CloseHandle(pi.hThread);
    Some((pi.hProcess, job))
}
