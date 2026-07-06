#![windows_subsystem = "windows"]
//! Keeps the taskbar on top normally, but drops it behind the foreground window while a
//! borderless app is sitting over it. Windows and StartAllBack both leave the bar on top
//! of borderless-windowed games, which is the annoyance this fixes — including games
//! confined to part of an ultrawide, where the window doesn't own the whole monitor but
//! still covers the taskbar.
//!
//! The bar drops when the foreground window isn't owned by explorer (so Start, search and
//! tray flyouts are ignored), has no title bar, and overlaps a taskbar rectangle. A
//! maximized window stops at the work area, so it never overlaps and never counts.
//!
//! Built for the GUI subsystem so nothing flashes a console window at login. The
//! subcommands reattach to the parent terminal when you run them by hand.

use clap::{Parser, Subcommand};
use windows_sys::Win32::Foundation::{GENERIC_READ, GENERIC_WRITE, HWND, RECT};
use windows_sys::Win32::Storage::FileSystem::{CreateFileW, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_EXISTING};
use windows_sys::Win32::System::Console::{
    AttachConsole, GetStdHandle, SetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE, STD_OUTPUT_HANDLE,
};
use windows_sys::Win32::UI::Accessibility::SetWinEventHook;
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, FindWindowExW, FindWindowW, GetClassNameW, GetForegroundWindow, GetMessageW, GetShellWindow,
    GetWindowLongW, GetWindowRect, GetWindowThreadProcessId, SetTimer, SetWindowPos, TranslateMessage, EVENT_SYSTEM_FOREGROUND,
    GWL_EXSTYLE, GWL_STYLE, HWND_BOTTOM, HWND_TOP, HWND_TOPMOST, MSG, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOOWNERZORDER,
    SWP_NOSENDCHANGING, SWP_NOSIZE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_TIMER, WS_CAPTION, WS_EX_TOPMOST,
};

// A GUI-subsystem build can have no stdout, and `println!` panics if the write fails.
// These drop the line instead of panicking.
macro_rules! outln {
    ($($a:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stdout(), $($a)*);
    }};
}
macro_rules! errln {
    ($($a:tt)*) => {{
        use std::io::Write;
        let _ = writeln!(std::io::stderr(), $($a)*);
    }};
}

const SWP_FLAGS: u32 = SWP_NOSIZE | SWP_NOMOVE | SWP_NOACTIVATE | SWP_NOOWNERZORDER | SWP_NOSENDCHANGING;

/// NUL-terminated UTF-16 for the `*W` APIs.
fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// When we have no stdout (GUI build launched by double-click), attach to the parent
/// terminal so subcommand output shows up. A redirected pipe or an existing console is
/// left alone so we never overwrite output that's already going somewhere.
fn ensure_console() {
    unsafe {
        let out = GetStdHandle(STD_OUTPUT_HANDLE);
        if !out.is_null() && out as isize != -1 {
            return;
        }
        if AttachConsole(ATTACH_PARENT_PROCESS) == 0 {
            return;
        }
        let name = wide("CONOUT$");
        let conout = CreateFileW(
            name.as_ptr(),
            GENERIC_READ | GENERIC_WRITE,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            std::ptr::null(),
            OPEN_EXISTING,
            0,
            std::ptr::null_mut(),
        );
        if !conout.is_null() && conout as isize != -1 {
            SetStdHandle(STD_OUTPUT_HANDLE, conout);
            SetStdHandle(STD_ERROR_HANDLE, conout);
        }
    }
}

fn class_name(h: HWND) -> String {
    let mut buf = [0u16; 256];
    let n = unsafe { GetClassNameW(h, buf.as_mut_ptr(), buf.len() as i32) };
    if n <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(&buf[..n as usize])
}

fn pid_of(h: HWND) -> u32 {
    let mut pid = 0u32;
    unsafe { GetWindowThreadProcessId(h, &mut pid) };
    pid
}

fn window_rect(h: HWND) -> Option<RECT> {
    let mut r = RECT::default();
    if unsafe { GetWindowRect(h, &mut r) } != 0 {
        Some(r)
    } else {
        None
    }
}

fn intersects(a: &RECT, b: &RECT) -> bool {
    a.left < b.right && a.right > b.left && a.top < b.bottom && a.bottom > b.top
}

/// `(left,top,right,bottom)` or `none` — RECT has no Debug of its own.
fn rect_str(r: &Option<RECT>) -> String {
    match r {
        Some(r) => format!("({},{},{},{})", r.left, r.top, r.right, r.bottom),
        None => "none".to_string(),
    }
}

/// Collect the primary `Shell_TrayWnd` plus every `Shell_SecondaryTrayWnd`.
fn taskbar_windows() -> Vec<HWND> {
    let mut out = Vec::new();

    let tray_class = wide("Shell_TrayWnd");
    let primary = unsafe { FindWindowW(tray_class.as_ptr(), std::ptr::null()) };
    if !primary.is_null() {
        out.push(primary);
    }

    let sec_class = wide("Shell_SecondaryTrayWnd");
    let mut prev: HWND = std::ptr::null_mut();
    loop {
        let h = unsafe { FindWindowExW(std::ptr::null_mut(), prev, sec_class.as_ptr(), std::ptr::null()) };
        if h.is_null() {
            break;
        }
        out.push(h);
        prev = h;
    }

    out
}

fn is_topmost(h: HWND) -> bool {
    let ex = unsafe { GetWindowLongW(h, GWL_EXSTYLE) };
    (ex & WS_EX_TOPMOST as i32) != 0
}

/// Sink `h` to the bottom of the z-order; this also clears WS_EX_TOPMOST.
fn sink(h: HWND) {
    unsafe {
        SetWindowPos(h, HWND_BOTTOM, 0, 0, 0, 0, SWP_FLAGS);
    }
}

/// Raise `h` back to topmost (the taskbar's normal always-on-top state).
fn raise_topmost(h: HWND) {
    unsafe {
        SetWindowPos(h, HWND_TOP, 0, 0, 0, 0, SWP_FLAGS);
        SetWindowPos(h, HWND_TOPMOST, 0, 0, 0, 0, SWP_FLAGS);
    }
}

/// If the foreground window is a borderless, non-shell app, return its rectangle;
/// otherwise `None`. Callers then check whether that rect overlaps a given taskbar.
fn foreground_borderless_rect() -> Option<RECT> {
    let fg = unsafe { GetForegroundWindow() };
    if fg.is_null() {
        return None;
    }

    // Cheap check first: the desktop and the bars themselves are never games.
    match class_name(fg).as_str() {
        "Shell_TrayWnd" | "Shell_SecondaryTrayWnd" | "WorkerW" | "Progman" => return None,
        _ => {}
    }

    // Skip everything explorer owns: Start, search, tray flyouts, the desktop. GetShellWindow
    // returns the desktop, which belongs to explorer.
    let shell_pid = pid_of(unsafe { GetShellWindow() });
    if shell_pid != 0 && pid_of(fg) == shell_pid {
        return None;
    }

    // A title bar means it isn't a borderless game.
    let style = unsafe { GetWindowLongW(fg, GWL_STYLE) };
    if (style & WS_CAPTION as i32) == WS_CAPTION as i32 {
        return None;
    }

    window_rect(fg)
}

/// Sink any taskbar a borderless foreground window overlaps, keep the rest on top. Touches
/// a bar only when its state needs to change, to stay light on the shell.
fn update_taskbars() {
    let game = foreground_borderless_rect();
    for tb in taskbar_windows() {
        let want_sunk = match (&game, window_rect(tb)) {
            (Some(g), Some(t)) => intersects(g, &t),
            _ => false,
        };
        let sunk = !is_topmost(tb);
        if want_sunk && !sunk {
            sink(tb);
        } else if !want_sunk && sunk {
            raise_topmost(tb);
        }
    }
}

/// Fires on every foreground change; re-evaluate.
unsafe extern "system" fn on_foreground(
    _hook: HWND,
    _event: u32,
    _hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _thread: u32,
    _time: u32,
) {
    update_taskbars();
}

/// Auto-launch handle for this exe, registered with no args so login starts the daemon.
fn autostart() -> Result<auto_launch::AutoLaunch, Box<dyn std::error::Error>> {
    let auto = auto_launch::AutoLaunchBuilder::new()
        .set_app_name("start-all-background")
        .set_app_path(&exe_path())
        .build()?;
    Ok(auto)
}

fn exe_path() -> String {
    std::env::current_exe()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Hook foreground changes, add a slow timer, then pump messages until killed.
fn run_daemon(safety_ms: u32) -> ! {
    unsafe {
        SetWinEventHook(
            EVENT_SYSTEM_FOREGROUND,
            EVENT_SYSTEM_FOREGROUND,
            std::ptr::null_mut(),
            Some(on_foreground),
            0,
            0,
            WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS,
        );
        // The hook misses a window that goes borderless in place, and dies when explorer
        // restarts. This timer re-checks periodically to cover both.
        SetTimer(std::ptr::null_mut(), 1, safety_ms, None);

        update_taskbars();

        let mut msg = std::mem::zeroed::<MSG>();
        loop {
            let r = GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0);
            if r <= 0 {
                std::process::exit(0);
            }
            if msg.message == WM_TIMER {
                update_taskbars();
            }
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

#[derive(Parser)]
#[command(
    name = "start-all-background",
    version,
    about = "Taskbar on top, except under borderless apps that overlap it",
    long_about = None
)]
struct Cli {
    /// Safety-poll interval in milliseconds (daemon mode)
    #[arg(long, default_value_t = 1000, value_name = "MS")]
    poll: u32,

    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Subcommand)]
enum Command {
    /// Register launch-at-login (runs the daemon at startup)
    Startup {
        /// Remove the launch-at-login entry instead of adding it
        #[arg(long)]
        remove: bool,
        /// Print whether launch-at-login is enabled and exit
        #[arg(long)]
        status: bool,
    },
    /// Force the taskbar back to always-on-top and exit
    Restore,
    /// Evaluate the current foreground once and exit (diagnostics)
    Once,
}

fn cmd_startup(remove: bool, status: bool) {
    let auto = match autostart() {
        Ok(a) => a,
        Err(e) => {
            errln!("startup: {e}");
            std::process::exit(1);
        }
    };

    let result = if status {
        auto.is_enabled().map(|on| {
            outln!("launch-at-login: {}", if on { "enabled" } else { "disabled" });
        })
    } else if remove {
        auto.disable().map(|()| outln!("launch-at-login removed"))
    } else {
        auto.enable()
            .map(|()| outln!("launch-at-login enabled: \"{}\"", exe_path()))
    };

    if let Err(e) = result {
        errln!("startup: {e}");
        std::process::exit(1);
    }
}

fn cmd_restore() {
    if taskbar_windows().is_empty() {
        errln!("No taskbar window found. Is explorer running?");
        std::process::exit(1);
    }
    for h in taskbar_windows() {
        raise_topmost(h);
        outln!("restore {:?}: topmost={}", h, is_topmost(h));
    }
}

fn cmd_once() {
    let fg = unsafe { GetForegroundWindow() };
    let game = foreground_borderless_rect();
    outln!(
        "foreground: class={:?} borderless-app={} rect={}",
        class_name(fg),
        game.is_some(),
        rect_str(&game)
    );
    for tb in taskbar_windows() {
        let tbr = window_rect(tb);
        let overlap = match (&game, &tbr) {
            (Some(g), Some(t)) => intersects(g, t),
            _ => false,
        };
        outln!("taskbar {:?}: rect={} overlap={} topmost(before)={}", tb, rect_str(&tbr), overlap, is_topmost(tb));
    }
    update_taskbars();
    for tb in taskbar_windows() {
        outln!("taskbar {:?}: topmost(after)={}", tb, is_topmost(tb));
    }
}

fn main() {
    // Show subcommand output in the terminal that launched us. At login there's no parent
    // console, so this quietly does nothing.
    ensure_console();

    let cli = Cli::parse();
    match cli.command {
        Some(Command::Startup { remove, status }) => cmd_startup(remove, status),
        Some(Command::Restore) => cmd_restore(),
        Some(Command::Once) => cmd_once(),
        None => {
            if taskbar_windows().is_empty() {
                std::process::exit(1);
            }
            run_daemon(cli.poll);
        }
    }
}
