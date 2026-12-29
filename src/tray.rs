//! Tray icon, hand-rolled on `Shell_NotifyIconW`.
//!
//! The `tray-icon` crate would do this too, but it pulls in a windowing stack of
//! its own; the raw API is about eighty lines and keeps the binary small.

use std::sync::mpsc::{Sender, channel};
use std::sync::{Mutex, OnceLock};

use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NOTIFYICONDATAW, Shell_NotifyIconW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW,
    GetCursorPos, GetMessageW, MF_SEPARATOR, MF_STRING, PostQuitMessage, RegisterClassW,
    RegisterWindowMessageW, SetForegroundWindow, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenu,
    TranslateMessage, WM_APP, WM_COMMAND, WM_DESTROY, WM_LBUTTONUP, WM_RBUTTONUP, WNDCLASSW,
    WS_EX_NOACTIVATE, WS_OVERLAPPED,
};
use windows::core::{PCWSTR, w};

/// A menu action the user picked in the tray menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrayEvent {
    ToggleSession,
    ShowWindow,
    Quit,
}

const MENU_TOGGLE: usize = 1001;
const MENU_SHOW: usize = 1002;
const MENU_QUIT: usize = 1003;

static SENDER: OnceLock<Sender<TrayEvent>> = OnceLock::new();
/// Used to wake the UI when a menu pick arrives.
static UI_CTX: OnceLock<eframe::egui::Context> = OnceLock::new();
/// The hidden window that owns the tray icon, so the icon can be re-added when
/// Explorer restarts without the app having to restart.
static TRAY_HWND: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);
/// "TaskbarCreated" — broadcast by Explorer after it (re)starts. The icon must
/// be added again then, or it silently disappears until the app is restarted.
/// Registered in `spawn` before the window is created.
static TASKBAR_CREATED: OnceLock<u32> = OnceLock::new();

/// Hand an event to the UI and make sure it repaints to pick it up.
fn emit(event: TrayEvent) {
    if let Some(tx) = SENDER.get() {
        let _ = tx.send(event);
    }
    if let Some(ctx) = UI_CTX.get() {
        ctx.request_repaint();
    }
}
/// Whether the menu should offer "Close apps" or "Open apps". Set by the UI
/// whenever the session state changes, so the tray entry names the operation it
/// would actually perform.
static TOGGLE_LABEL_ACTIVE: Mutex<bool> = Mutex::new(false);

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Start the tray icon on its own thread, reporting menu picks on a channel.
///
/// Returns the channel receiver. The icon persists for the life of the process;
/// dropping the receiver simply stops the events from being read.
///
/// The egui context is kept so a menu pick can wake the UI. Without it the event
/// sits in the channel until something else happens to repaint, and a tray click
/// that does nothing is indistinguishable from a broken app.
pub fn spawn(ctx: eframe::egui::Context) -> Option<std::sync::mpsc::Receiver<TrayEvent>> {
    let (tx, rx) = channel::<TrayEvent>();
    let _ = SENDER.set(tx);
    let _ = UI_CTX.set(ctx);
    // Both calls are safe from any thread; registering before the window exists
    // means the message id is known to the window procedure by the time it runs.
    unsafe {
        let _ = TASKBAR_CREATED.set(RegisterWindowMessageW(w!("TaskbarCreated")));
    }

    std::thread::Builder::new()
        .name("tray".into())
        .spawn(|| unsafe {
            let hinstance = GetModuleHandleW(None).unwrap_or_default();
            let class_name = w!("GamingSessionTray");

            let wc = WNDCLASSW {
                lpfnWndProc: Some(wndproc),
                hInstance: hinstance.into(),
                lpszClassName: class_name,
                ..Default::default()
            };
            if RegisterClassW(&wc) == 0 {
                return;
            }

            let hwnd = match CreateWindowExW(
                WS_EX_NOACTIVATE,
                class_name,
                w!("Gaming Session"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance.into()),
                None,
            ) {
                Ok(h) => h,
                Err(_) => return,
            };
            TRAY_HWND.store(hwnd.0 as isize, std::sync::atomic::Ordering::Relaxed);
            add_icon(hwnd);

            let mut msg = windows::Win32::UI::WindowsAndMessaging::MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }

            remove_icon(hwnd);
        })
        .ok()?;

    Some(rx)
}

/// Tell the tray how to label its toggle row, so the menu matches the app state.
pub fn set_session_active(active: bool) {
    if let Ok(mut flag) = TOGGLE_LABEL_ACTIVE.lock() {
        *flag = active;
    }
}

fn add_icon(hwnd: HWND) {
    unsafe {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            uFlags: NIF_MESSAGE | NIF_TIP | NIF_ICON,
            uCallbackMessage: WM_APP + 1,
            hIcon: app_icon(),
            ..Default::default()
        };
        let tip = wide("Gaming Session");
        let n = tip.len().min(nid.szTip.len());
        nid.szTip[..n].copy_from_slice(&tip[..n]);
        let _ = Shell_NotifyIconW(NIM_ADD, &nid);
    }
}

fn remove_icon(hwnd: HWND) {
    unsafe {
        let nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 1,
            ..Default::default()
        };
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

/// A stock application icon. Loading our own resource would mean shipping a
/// resource compiler in the build, which is not worth the setup for a tray dot.
///
/// `LoadIconW` takes the icon id as a *pointer* (`MAKEINTRESOURCE`), so the
/// numeric id is cast rather than pointing at a string. `IDI_APPLICATION` is 32512.
fn app_icon() -> windows::Win32::UI::WindowsAndMessaging::HICON {
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::{IDI_APPLICATION, LoadIconW};
        LoadIconW(None, IDI_APPLICATION).unwrap_or_default()
    }
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    // Explorer restarted: our icon is gone from the new notification area, so
    // put it back. Compared first because the id is dynamic.
    if let Some(taskbar) = TASKBAR_CREATED.get()
        && msg == *taskbar
    {
        add_icon(hwnd);
        return LRESULT(0);
    }
    match msg {
        m if m == WM_APP + 1 => {
            // Tray callback. Right click opens the menu; left click opens the
            // window, which is what people expect from a tray icon.
            let event = lparam.0 as u32;
            if event == WM_RBUTTONUP {
                unsafe { show_menu(hwnd) };
            } else if event == WM_LBUTTONUP {
                emit(TrayEvent::ShowWindow);
            }
            LRESULT(0)
        }
        WM_COMMAND => {
            let id = wparam.0 & 0xFFFF;
            let event = match id {
                MENU_TOGGLE => Some(TrayEvent::ToggleSession),
                MENU_SHOW => Some(TrayEvent::ShowWindow),
                MENU_QUIT => Some(TrayEvent::Quit),
                _ => None,
            };
            if let Some(e) = event {
                emit(e);
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            unsafe { PostQuitMessage(0) };
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

unsafe fn show_menu(hwnd: HWND) {
    unsafe {
        let Ok(menu) = CreatePopupMenu() else {
            return;
        };

        let active = TOGGLE_LABEL_ACTIVE.lock().map(|f| *f).unwrap_or(false);
        let toggle_label = if active { "Open apps" } else { "Close apps" };

        let t = wide(toggle_label);
        let s = wide("Show window");
        let q = wide("Quit");

        let _ = AppendMenuW(menu, MF_STRING, MENU_TOGGLE, PCWSTR(t.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MENU_SHOW, PCWSTR(s.as_ptr()));
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
        let _ = AppendMenuW(menu, MF_STRING, MENU_QUIT, PCWSTR(q.as_ptr()));

        let mut pt = POINT::default();
        let _ = GetCursorPos(&mut pt);
        // SetForegroundWindow first, or the menu will not close when the user
        // clicks elsewhere. This is a documented quirk of TrackPopupMenu.
        let _ = SetForegroundWindow(hwnd);
        let cmd = TrackPopupMenu(
            menu,
            TPM_RETURNCMD | TPM_RIGHTBUTTON,
            pt.x,
            pt.y,
            None,
            hwnd,
            None,
        );
        let _ = DestroyMenu(menu);

        if cmd.0 != 0 {
            let event = match cmd.0 as usize {
                MENU_TOGGLE => Some(TrayEvent::ToggleSession),
                MENU_SHOW => Some(TrayEvent::ShowWindow),
                MENU_QUIT => Some(TrayEvent::Quit),
                _ => None,
            };
            if let Some(e) = event {
                emit(e);
            }
        }
    }
}
