// ManyDesk — native remote desktop. egui UI on top of the native core: rendezvous over
// public Nostr/MQTT, MDP sessions (QUIC over hole-punched UDP), hardware capture/encode.
mod audio;
mod auth;
mod bus;
mod core;
mod diag;
mod fm;
mod i18n;
mod ident;
mod input;
mod lan;
mod keymap;
mod keys;
mod mdp;
mod media;
mod perf;
mod proxy;
mod platform;
mod quality;
mod recv;
mod relsign;
mod rendezvous;
mod rt;
mod rv;
mod sprite;
mod store;
mod theme;
mod turncfg;
mod ui;
mod video;
mod wallpaper;
#[cfg(not(target_os = "ios"))]
mod video_gl;
#[cfg(target_os = "android")]
mod android;
#[cfg(target_os = "ios")]
mod ios;
/// What both phones offer the shared code (clipboard text, the soft keyboard).
#[cfg(target_os = "android")]
use android as phone;
#[cfg(target_os = "ios")]
use ios as phone;

/// "0.14.0 · build 20261020.1405" (build "dev" outside scripts/package-native.sh).
pub fn version() -> String {
    format!("{} · build {}", env!("CARGO_PKG_VERSION"), env!("MANYDESK_BUILD"))
}

/// A test hook that lowers a host's guard — accepting every request, granting every
/// permission, running a given setup as the service. It exists only in builds made with
/// `--features test-hooks`: in a released ManyDesk an environment variable must not be
/// able to open the computer to whoever connects.
/// The copy the Windows service runs as SYSTEM at the sign-in screen (--signin): only
/// the owner's unattended password lets anyone in, with input only (no Accept prompt for
/// whoever sits there, no terminal, files, tunnels or settings).
pub fn signin() -> bool {
    static S: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *S.get_or_init(|| std::env::args().any(|a| a == "--signin"))
}

pub(crate) fn unsafe_hook(name: &str) -> Option<String> {
    if cfg!(feature = "test-hooks") {
        std::env::var(name).ok()
    } else {
        None
    }
}

/// The desktop app (src/main.rs); Android starts at `android_main`, iOS at `manydesk_main`.
pub fn run() -> eframe::Result<()> {
    if std::env::args().any(|a| a == "--version" || a == "-V") {
        println!("ManyDesk {}", version());
        return Ok(());
    }
    // Windows GUI apps have no console: MANYDESK_LOG=<file> captures stdout/stderr (tests).
    #[cfg(windows)]
    if let Ok(path) = std::env::var("MANYDESK_LOG") {
        use std::os::windows::io::IntoRawHandle;
        if let Ok(f) = std::fs::File::create(path) {
            let h = f.into_raw_handle();
            unsafe {
                use windows_sys::Win32::System::Console::{SetStdHandle, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE};
                SetStdHandle(STD_OUTPUT_HANDLE, h as _);
                SetStdHandle(STD_ERROR_HANDLE, h as _);
            }
        }
    }
    // Service control (Windows). These return before any window is created.
    #[cfg_attr(not(windows), allow(unused_variables))]
    let args: Vec<String> = std::env::args().collect();
    // test hook: one end of a connection with no window (src/mdp/lab.rs)
    #[cfg(feature = "test-hooks")]
    if let Some(i) = args.iter().position(|a| a == "--pathlab") {
        std::process::exit(mdp::lab::main(&args[i + 1..]));
    }
    // the sign-in-screen copy reads the owner's settings (--config-dir, from the service)
    if signin() {
        if let Some(dir) = args.iter().position(|a| a == "--config-dir").and_then(|i| args.get(i + 1)) {
            std::env::set_var("MANYDESK_CONFIG_DIR", dir);
        }
    }
    #[cfg(windows)]
    {
        if args.iter().any(|a| a == "--service") {
            platform::service::run();
            return Ok(());
        }
        if args.iter().any(|a| a == "--install-service") {
            return match platform::service::install() {
                Ok(()) => Ok(()),
                Err(e) => {
                    eprintln!("{e}");
                    std::process::exit(1);
                }
            };
        }
        // the elevated copy that "Request elevation" starts: hands the helper over, exits
        if args.iter().any(|a| a == "--elevated-input") {
            std::process::exit(platform::elevate::bridge(&args));
        }
        if args.iter().any(|a| a == "--uninstall-service") {
            let _ = platform::service::uninstall();
            return Ok(());
        }
    }

    // a copy started by an update waits for the one it replaces, then clears up after it
    #[cfg(not(mobile))]
    platform::update::after_update();
    // Windows: one copy per session (another start shows this one's window instead)
    #[cfg(windows)]
    let mut instance = match platform::instance::claim() {
        Some(g) => Some(g),
        None => std::process::exit(platform::instance::ALREADY_RUNNING),
    };
    #[cfg(target_os = "macos")]
    platform::system::refresh_autostart();
    let _ = crate::mdp::tls::ring().install_default();
    rt::handle(); // start the runtime before anything spawns
    platform::keep_responsive();
    perf::start_watchdog();
    let rx = bus::init();
    // Some GL drivers (VMs, old GPUs, X11 without a compositor) have no surface with
    // alpha: then the app runs opaque and the host overlay is off (see the retry below).
    let transparent = std::env::var_os("MANYDESK_OPAQUE").is_none();
    ui::OVERLAY.store(transparent, std::sync::atomic::Ordering::Relaxed);
    let icon = eframe::icon_data::from_png_bytes(include_bytes!("../assets/icon.png")).ok();
    // macOS: the traffic lights sit inside our own title bar, like the web build's overlay title bar.
    let mut viewport = egui::ViewportBuilder::default()
        .with_title("ManyDesk")
        .with_inner_size([1180.0, 760.0])
        .with_min_inner_size([720.0, 480.0])
        // an alpha-capable GL surface, so the host overlay window can be transparent
        .with_transparent(transparent)
        .with_fullsize_content_view(true)
        .with_titlebar_shown(false)
        .with_title_shown(false);
    if let Some(icon) = icon {
        viewport = viewport.with_icon(icon);
    }
    // Test hook: MANYDESK_WINPOS=x,y,w,h places the window (two instances side by side).
    if let Some(v) = std::env::var("MANYDESK_WINPOS").ok().map(|s| s.split(',').filter_map(|n| n.trim().parse::<f32>().ok()).collect::<Vec<_>>()).filter(|v| v.len() == 4) {
        viewport = viewport.with_position([v[0], v[1]]).with_inner_size([v[2], v[3]]);
    }
    let options = eframe::NativeOptions { viewport, ..Default::default() };
    let r = eframe::run_native("ManyDesk", options, Box::new(|cc| Ok(Box::new(ui::App::new(cc, rx)))));
    if transparent && r.as_ref().is_err_and(|e| format!("{e:?}").contains("NoGlutinConfigs")) {
        // winit's event loop cannot be created twice in one process: start over opaque.
        if let Ok(exe) = std::env::current_exe() {
            // This process stays (the service watches it) but its windows would sit there
            // never answering a message — and a hung top-level window stalls everyone who
            // sends to all windows: display and full-screen changes froze other apps.
            #[cfg(windows)]
            drop_dead_windows();
            // the copy started here is the one now
            #[cfg(windows)]
            drop(instance.take());
            let status = std::process::Command::new(exe).args(std::env::args_os().skip(1)).env("MANYDESK_OPAQUE", "1").status();
            std::process::exit(status.map(|s| s.code().unwrap_or(0)).unwrap_or(1));
        }
    }
    #[cfg(windows)]
    drop(instance.take());
    // "Quit" in the tray icon's menu: tell the service not to start it again
    #[cfg(windows)]
    if r.is_ok() && platform::tray::QUIT.load(std::sync::atomic::Ordering::SeqCst) {
        std::process::exit(platform::instance::QUIT);
    }
    r
}

/// Destroys the windows a failed event loop left on this thread, without running winit's
/// window procedure on its freed state.
#[cfg(windows)]
fn drop_dead_windows() {
    use windows_sys::core::BOOL;
    use windows_sys::Win32::Foundation::{HWND, LPARAM};
    use windows_sys::Win32::System::Threading::GetCurrentThreadId;
    use windows_sys::Win32::UI::WindowsAndMessaging::{DefWindowProcW, DestroyWindow, EnumThreadWindows, GetClassNameW, SetWindowLongPtrW, GWLP_WNDPROC};
    unsafe extern "system" fn each(h: HWND, out: LPARAM) -> BOOL {
        let mut class = [0u16; 64];
        let n = GetClassNameW(h, class.as_mut_ptr(), class.len() as i32).max(0) as usize;
        // the input method's own windows go with the thread's last window
        if !String::from_utf16_lossy(&class[..n]).contains("IME") {
            (*(out as *mut Vec<HWND>)).push(h);
        }
        1
    }
    let mut found: Vec<HWND> = Vec::new();
    unsafe {
        EnumThreadWindows(GetCurrentThreadId(), Some(each), &mut found as *mut Vec<HWND> as LPARAM);
        for h in found {
            SetWindowLongPtrW(h, GWLP_WNDPROC, DefWindowProcW as usize as isize);
            DestroyWindow(h);
        }
    }
}

/// Android: the NativeActivity's entry point (the library is loaded by
/// android/app/src/main/java/az/manydesk/MainActivity.java).
#[cfg(target_os = "android")]
#[no_mangle]
fn android_main(app: winit::platform::android::activity::AndroidApp) {
    android::init(&app);
    // an update's APK, once it is installed (or was turned down), goes
    platform::update::after_update();
    perf::startup("start");
    let _ = crate::mdp::tls::ring().install_default();
    rt::handle();
    perf::start_watchdog();
    let rx = bus::init();
    ui::OVERLAY.store(false, std::sync::atomic::Ordering::Relaxed);
    let options = eframe::NativeOptions { android_app: Some(app), ..Default::default() };
    if let Err(e) = eframe::run_native("ManyDesk", options, Box::new(|cc| Ok(Box::new(ui::App::new(cc, rx))))) {
        log::error!("ManyDesk: {e}");
    }
}

/// iOS: called from ios/main.m on the main thread; never returns (UIKit's run loop).
#[cfg(target_os = "ios")]
#[no_mangle]
pub extern "C" fn manydesk_main() {
    let _ = crate::mdp::tls::ring().install_default();
    rt::handle();
    perf::start_watchdog();
    let rx = bus::init();
    ui::OVERLAY.store(false, std::sync::atomic::Ordering::Relaxed);
    let options = eframe::NativeOptions { renderer: eframe::Renderer::Wgpu, ..Default::default() };
    if let Err(e) = eframe::run_native("ManyDesk", options, Box::new(|cc| Ok(Box::new(ui::App::new(cc, rx))))) {
        eprintln!("ManyDesk: {e}");
    }
}
