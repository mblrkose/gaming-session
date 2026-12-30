//! Windows process layer: enumerate what is running, capture how to start it
//! again, close it, and bring it back without a window.
//!
//! Built on raw Win32 rather than a cross-platform process crate: the command
//! line and window-hiding behaviour come from APIs a portable abstraction hides,
//! and every dependency adds weight to an app whose point is being light.

use std::ffi::{OsStr, OsString};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::path::PathBuf;

use windows::Win32::Foundation::{
    CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HWND, LPARAM, RECT, UNICODE_STRING,
};
use windows::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, PROCESSENTRY32W, Process32FirstW, Process32NextW, TH32CS_SNAPPROCESS,
};
use windows::Win32::Storage::FileSystem::GetLongPathNameW;
use windows::Win32::System::Threading::{
    CREATE_NO_WINDOW, CreateMutexW, CreateProcessW, OpenProcess,
    PROCESS_INFORMATION, PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_TERMINATE,
    QueryFullProcessImageNameW, STARTF_USESHOWWINDOW, STARTUPINFOW, TerminateProcess,
};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, EnumWindows, GetClassNameW, GetForegroundWindow, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible,
    SW_HIDE,
    SW_RESTORE, SetForegroundWindow, SetWindowPos, ShowWindow, HWND_NOTOPMOST, HWND_TOPMOST,
    SWP_NOMOVE, SWP_NOSIZE, SWP_SHOWWINDOW,
};
use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Wdk::System::Threading::{NtQueryInformationProcess, ProcessCommandLineInformation};
use windows::core::{PCWSTR, PWSTR};

/// A process as it appears in the live listing.
#[derive(Debug, Clone)]
pub struct ProcInfo {
    pub exe: PathBuf,
    pub name: String,
    /// Whether the process owns a visible titled top-level window. A running
    /// app without one is the tray/background kind this app exists for.
    pub has_window: bool,
    /// Running in this user's session and safe to terminate. Services live in
    /// session 0 and cannot be killed from the interactive desktop.
    pub closable: bool,
}

impl ProcInfo {
    pub fn exe_str(&self) -> String {
        self.exe.to_string_lossy().into_owned()
    }
}

/// Convert a NUL-terminated UTF-16 slice to a Rust `String`.
fn from_wide(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    OsString::from_wide(&buf[..end]).to_string_lossy().into_owned()
}

/// NUL-terminate a string for the Win32 wide APIs.
fn wide(s: &OsStr) -> Vec<u16> {
    s.encode_wide().chain(std::iter::once(0)).collect()
}

/// Resolve the DOS 8.3 short path form (`C:\PROGRA~1\...`) that some processes
/// report into the long form a user recognises.
fn long_path(path: &str) -> String {
    let w = wide(OsStr::new(path));
    let mut buf = vec![0u16; 4096];
    unsafe {
        let n = GetLongPathNameW(PCWSTR(w.as_ptr()), Some(&mut buf));
        if n > 0 && (n as usize) < buf.len() {
            return from_wide(&buf);
        }
    }
    path.to_string()
}

/// Normalise an executable path so entries from different sources compare equal.
///
/// Startup entries can store short 8.3 paths or forward slashes while the process
/// scan always reports long paths with backslashes; without this the same app
/// looks like two different apps and its "running" state is wrong.
pub fn normalize_exe_path(path: &str) -> String {
    let slash_fixed = path.replace('/', "\\");
    long_path(&slash_fixed)
}

/// Path to this app's own executable, used to keep it out of the list.
pub fn current_exe() -> PathBuf {
    std::env::current_exe().unwrap_or_default()
}

/// This process's Windows session id (usually 1 on an interactive desktop).
pub fn current_session() -> u32 {
    let mut sid = 0u32;
    unsafe {
        let _ = ProcessIdToSessionId(std::process::id(), &mut sid);
    }
    sid
}

/// Our own top-level main window (the eframe window), found once and kept.
///
/// A full `EnumWindows` pass is surprisingly expensive on a busy desktop
/// (100-200 ms when many windows belong to other processes), and this used to
/// be called every frame by the visibility watcher, which made the UI feel
/// like it was running at 3-5 fps. Looking the handle up once and asking
/// Windows about that single window is microseconds.
fn cached_main_window() -> HWND {
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicIsize, AtomicU64, Ordering};
    static HANDLE: AtomicIsize = AtomicIsize::new(0);
    static LOOKUP: Mutex<()> = Mutex::new(());
    /// Milliseconds since process start of the last failed search. A failed
    /// lookup (the window does not exist yet, or the title ever differs)
    /// must not turn back into one full enumeration per frame; retry at most
    /// twice a second until the handle is found.
    static LAST_FAIL_MS: AtomicU64 = AtomicU64::new(0);
    static START: std::sync::OnceLock<std::time::Instant> = std::sync::OnceLock::new();
    let now_ms = || START.get_or_init(std::time::Instant::now).elapsed().as_millis() as u64;

    let stored = HANDLE.load(Ordering::Relaxed);
    if stored != 0 {
        let hwnd = HWND(stored as *mut core::ffi::c_void);
        unsafe {
            if IsWindow(Some(hwnd)).as_bool() {
                return hwnd;
            }
        }
        HANDLE.store(0, Ordering::Relaxed);
    }
    let last_fail = LAST_FAIL_MS.load(Ordering::Relaxed);
    if last_fail != 0 && now_ms().saturating_sub(last_fail) < 500 {
        return HWND::default();
    }

    let _guard = LOOKUP.lock().unwrap_or_else(|e| e.into_inner());
    let stored = HANDLE.load(Ordering::Relaxed);
    if stored != 0 {
        return HWND(stored as *mut core::ffi::c_void);
    }

    struct Search {
        me: u32,
        found: HWND,
    }
    unsafe extern "system" fn find(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let search = unsafe { &mut *(lparam.0 as *mut Search) };
        let mut pid: u32 = 0;
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != search.me {
                return true.into();
            }
            let mut class = [0u16; 64];
            let n = GetClassNameW(hwnd, &mut class);
            if String::from_utf16_lossy(&class[..n.max(0) as usize]).contains("Tray") {
                return true.into();
            }
            let mut text = [0u16; 64];
            let t = GetWindowTextW(hwnd, &mut text);
            if String::from_utf16_lossy(&text[..t.max(0) as usize]) == "Gaming Session" {
                search.found = hwnd;
                return false.into();
            }
        }
        true.into()
    }

    let mut search = Search {
        me: std::process::id(),
        found: HWND::default(),
    };
    unsafe {
        let _ = EnumWindows(Some(find), LPARAM(&mut search as *mut Search as isize));
    }
    if !search.found.0.is_null() {
        HANDLE.store(search.found.0 as isize, Ordering::Relaxed);
        LAST_FAIL_MS.store(0, Ordering::Relaxed);
    } else {
        LAST_FAIL_MS.store(now_ms().max(1), Ordering::Relaxed);
    }
    search.found
}

/// Is this process's main window actually on screen (not hidden to the tray
/// and not minimised)?
///
/// egui's own viewport "visible" flag only reflects minimised/occluded state and
/// never learns about a window hidden with `ShowWindow(SW_HIDE)`, so this asks
/// Windows directly about the cached main window handle.
pub fn main_window_visible() -> bool {
    let hwnd = cached_main_window();
    if hwnd.0.is_null() {
        return true;
    }
    unsafe { IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool() }
}

/// Hand the pages this process no longer touches back to Windows.
///
/// Called when the window hides to the tray. Without it the working set stays
/// wherever the last frames left it (tens of MB of GPU/driver mappings that
/// nothing will touch while hidden), which is what made the app look heavy
/// while it was doing nothing in the background.
pub fn trim_working_set() {
    use windows::Win32::System::Threading::{GetCurrentProcess, SetProcessWorkingSetSize};
    unsafe {
        let _ = SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX);
    }
}

/// Memory priority for the current process. A hidden process at
/// `MEMORY_PRIORITY_LOW` is asked to be paged out before anything the user is
/// actually using; normal priority is restored the moment the window shows.
fn set_memory_priority(priority: windows::Win32::System::Threading::MEMORY_PRIORITY) {
    use windows::Win32::System::Threading::{
        GetCurrentProcess, MEMORY_PRIORITY_INFORMATION, ProcessMemoryPriority,
        SetProcessInformation,
    };
    let info = MEMORY_PRIORITY_INFORMATION {
        MemoryPriority: priority,
    };
    unsafe {
        let _ = SetProcessInformation(
            GetCurrentProcess(),
            ProcessMemoryPriority,
            &info as *const _ as *const core::ffi::c_void,
            std::mem::size_of::<MEMORY_PRIORITY_INFORMATION>() as u32,
        );
    }
}

pub fn set_memory_priority_low() {
    set_memory_priority(windows::Win32::System::Threading::MEMORY_PRIORITY_LOW);
}

pub fn set_memory_priority_normal() {
    set_memory_priority(windows::Win32::System::Threading::MEMORY_PRIORITY_NORMAL);
}

/// Whether this process is running elevated (administrator token).
///
/// Closing elevated apps and services needs it, so the app starts itself
/// elevated when it is not. Checked through the token rather than group
/// membership: an admin account running unelevated is *not* elevated.
pub fn is_elevated() -> bool {
    use windows::Win32::Security::{GetTokenInformation, TOKEN_ELEVATION, TokenElevation};
    use windows::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
    unsafe {
        let mut token = windows::Win32::Foundation::HANDLE::default();
        if OpenProcessToken(
            GetCurrentProcess(),
            windows::Win32::Security::TOKEN_QUERY,
            &mut token,
        )
        .is_err()
        {
            return false;
        }
        let mut elevation = TOKEN_ELEVATION::default();
        let mut len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elevation as *mut _ as *mut core::ffi::c_void),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elevation.TokenIsElevated != 0
    }
}

/// Re-launch this executable elevated via the UAC prompt.
///
/// Returns `Ok(())` when the elevated copy was started (the caller should then
/// exit), `Err(message)` when the user declined or elevation is unavailable.
pub fn relaunch_elevated() -> Result<(), String> {
    use windows::Win32::UI::Shell::{
        SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
        ShellExecuteExW,
    };
    use windows::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    use windows::core::PCWSTR;

    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let exe_w = wide(exe.as_os_str());
    let verb_w = wide(OsStr::new("runas"));
    // Pass through the arguments this copy was started with, quoted so paths
    // with spaces survive.
    let args: Vec<String> = std::env::args()
        .skip(1)
        .map(|a| {
            if a.contains(' ') {
                format!("\"{a}\"")
            } else {
                a
            }
        })
        .collect();
    let params_w = wide(OsStr::new(&args.join(" ")));

    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        fMask: SEE_MASK_NOCLOSEPROCESS | SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        hwnd: HWND::default(),
        lpVerb: PCWSTR(verb_w.as_ptr()),
        lpFile: PCWSTR(exe_w.as_ptr()),
        lpParameters: PCWSTR(params_w.as_ptr()),
        nShow: SW_SHOWNORMAL.0,
        ..Default::default()
    };
    unsafe {
        match ShellExecuteExW(&mut info) {
            Ok(()) => {
                if !info.hProcess.is_invalid() {
                    let _ = CloseHandle(info.hProcess);
                }
                Ok(())
            }
            Err(e) => Err(e.message()),
        }
    }
}

/// Executables that must never be offered for closing: killing any of them
/// crashes or logs out the desktop.
fn is_protected_name(name: &str) -> bool {
    let stem = std::path::Path::new(name)
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    matches!(
        stem.as_str(),
        "explorer"
            | "winlogon"
            | "dwm"
            | "csrss"
            | "wininit"
            | "services"
            | "lsass"
            | "smss"
            | "fontdrvhost"
            | "sihost"
            | "system"
            | "registry"
            | "memory compression"
            | "secure system"
            | "audiodg"
            | "gaming-session"
    )
}

/// Pids that own a visible, titled top-level window, in one enumeration.
fn pids_with_visible_windows() -> std::collections::HashSet<u32> {
    use std::sync::Mutex;
    static FOUND: std::sync::OnceLock<Mutex<std::collections::HashSet<u32>>> = std::sync::OnceLock::new();

    unsafe extern "system" fn collect(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let set = unsafe { &*(lparam.0 as *const Mutex<std::collections::HashSet<u32>>) };
        let mut pid = 0u32;
        unsafe {
            if IsWindowVisible(hwnd).as_bool() && GetWindowTextLengthW(hwnd) > 0 {
                let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
                if pid != 0
                    && let Ok(mut guard) = set.lock()
                {
                    guard.insert(pid);
                }
            }
        }
        true.into()
    }

    let set = FOUND.get_or_init(|| Mutex::new(std::collections::HashSet::new()));
    if let Ok(mut guard) = set.lock() {
        guard.clear();
    }
    unsafe {
        let _ = EnumWindows(Some(collect), LPARAM(set as *const Mutex<std::collections::HashSet<u32>> as isize));
    }
    set.lock().map(|g| g.clone()).unwrap_or_default()
}

/// Every process we can open and read a path for, one row per executable.
///
/// Several processes of the same app are one entry to the user, and we act on all
/// of them together, so the list is de-duplicated by exe path. A path whose
/// package version changed is still the same app (see `same_exe`).
pub fn list_processes() -> Vec<ProcInfo> {
    let me = std::process::id();
    let my_session = current_session();
    let with_window = pids_with_visible_windows();
    let mut raw: Vec<ProcInfo> = Vec::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return raw;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let pid = entry.th32ProcessID;
                if pid != 0 && pid != me
                    && let Some(exe) = process_path(pid)
                {
                    let mut sid = 0u32;
                    let _ = ProcessIdToSessionId(pid, &mut sid);
                    let name = from_wide(&entry.szExeFile);
                    let has_window = with_window.contains(&pid);
                    let closable = sid == my_session && !is_protected_name(&name);
                    raw.push(ProcInfo {
                        name,
                        exe,
                        has_window,
                        closable,
                    });
                }
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }

    raw.sort_by_cached_key(|p| p.exe_str().to_lowercase());
    // Merge duplicates: one app with several processes is one row, and the row
    // counts as having a window if any of its processes does.
    let mut out: Vec<ProcInfo> = Vec::new();
    for p in raw {
        match out.last_mut() {
            Some(last) if last.exe_str().eq_ignore_ascii_case(&p.exe_str()) => {
                last.has_window |= p.has_window;
            }
            _ => out.push(p),
        }
    }
    out
}

/// Full image path for a pid, or `None` when the process is protected or gone.
pub fn process_path(pid: u32) -> Option<PathBuf> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut buf = vec![0u16; 32768];
        let mut len = buf.len() as u32;
        let res = QueryFullProcessImageNameW(
            handle,
            Default::default(),
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        );
        let _ = CloseHandle(handle);
        if res.is_err() || len == 0 {
            return None;
        }
        let raw = from_wide(&buf[..len as usize]);
        Some(PathBuf::from(long_path(&raw)))
    }
}

/// Every (pid, exe path) pair in one pass.
///
/// The path lookup is the expensive part, because it opens a handle per process.
/// Callers that need several answers (which pids match an exe, which are running)
/// should take one snapshot and filter it rather than scanning repeatedly: the
/// close path used to rescan the whole machine up to thirty times per app.
fn snapshot_paths() -> Vec<(u32, PathBuf)> {
    let mut out = Vec::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                let pid = entry.th32ProcessID;
                if pid != 0
                    && let Some(p) = process_path(pid)
                {
                    out.push((pid, p));
                }
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
    out
}

/// Pids belonging to a given executable path.
pub fn pids_for_exe(exe: &str) -> Vec<u32> {
    snapshot_paths()
        .into_iter()
        .filter(|(_, p)| path_matches(&p.to_string_lossy(), exe))
        .map(|(pid, _)| pid)
        .collect()
}

/// Executables whose tray icon is currently shown on the taskbar.
///
/// Read from the same `HKCU\Control Panel\NotifyIconSettings` key Explorer
/// uses. Only the promoted icons (the ones visible without opening the
/// overflow flyout) are returned, because those are the ones the user sees as
/// "sitting in the tray". Values are stored as executable paths, sometimes
/// with a `{FOLDERID}` prefix, which is expanded here.
pub fn tray_icon_apps() -> Vec<String> {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, RegCloseKey, RegEnumKeyExW, RegOpenKeyExW,
        RegQueryValueExW, REG_DWORD, REG_VALUE_TYPE,
    };
    let mut out = Vec::new();
    let root = wide(OsStr::new(r"Control Panel\NotifyIconSettings"));
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(root.as_ptr()), None, KEY_READ, &mut key)
            != windows::Win32::Foundation::ERROR_SUCCESS
        {
            return out;
        }
        let mut index = 0u32;
        loop {
            let mut name = vec![0u16; 128];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(
                key,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            ) != windows::Win32::Foundation::ERROR_SUCCESS
            {
                break;
            }
            index += 1;
            let mut sub = HKEY::default();
            if RegOpenKeyExW(key, PCWSTR(name.as_ptr()), None, KEY_READ, &mut sub)
                != windows::Win32::Foundation::ERROR_SUCCESS
            {
                continue;
            }
            let mut promoted = 0u32;
            let mut size = 4u32;
            let promoted_w = wide(OsStr::new("IsPromoted"));
            let mut ty = REG_VALUE_TYPE::default();
            let is_promoted = RegQueryValueExW(
                sub,
                PCWSTR(promoted_w.as_ptr()),
                None,
                Some(&mut ty),
                Some(&mut promoted as *mut u32 as *mut u8),
                Some(&mut size),
            ) == windows::Win32::Foundation::ERROR_SUCCESS
                && ty == REG_DWORD
                && promoted != 0;
            if is_promoted {
                let exe_w = wide(OsStr::new("ExecutablePath"));
                let mut buf = vec![0u16; 1024];
                let mut bytes = (buf.len() * 2) as u32;
                let mut ty2 = REG_VALUE_TYPE::default();
                if RegQueryValueExW(
                    sub,
                    PCWSTR(exe_w.as_ptr()),
                    None,
                    Some(&mut ty2),
                    Some(buf.as_mut_ptr() as *mut u8),
                    Some(&mut bytes),
                ) == windows::Win32::Foundation::ERROR_SUCCESS
                {
                    let raw = from_wide(&buf);
                    if let Some(exe) = expand_known_folder(&raw) {
                        out.push(exe);
                    }
                }
            }
            let _ = RegCloseKey(sub);
        }
        let _ = RegCloseKey(key);
    }
    out
}

/// Executables that have a shortcut on the desktop or in the Start menu.
///
/// A shortcut is the cheapest sign that a running process is an app the user
/// chose to use (Chrome, WhatsApp, Steam) rather than a helper that happens to
/// be up. Only `.lnk` files directly on the desktop and in the two Programs
/// folders are walked — a recursive Start-menu walk would take far longer for
/// no extra signal. Failures are skipped silently: this only affects ordering.
pub fn shortcut_targets() -> Vec<String> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize, IPersistFile, STGM_READ,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, SLGP_RAWPATH, ShellLink};
    use windows::core::{HSTRING, IUnknown, Interface};

    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(profile) = std::env::var_os("USERPROFILE") {
        dirs.push(PathBuf::from(&profile).join("Desktop"));
    }
    if let Some(public) = std::env::var_os("PUBLIC") {
        dirs.push(PathBuf::from(public).join("Desktop"));
    }
    if let Some(appdata) = std::env::var_os("APPDATA") {
        dirs.push(PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs"));
    }
    if let Some(programdata) = std::env::var_os("PROGRAMDATA") {
        dirs.push(PathBuf::from(programdata).join(r"Microsoft\Windows\Start Menu\Programs"));
    }

    let mut out: Vec<String> = Vec::new();
    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let we_initialised = hr.is_ok();
        for dir in &dirs {
            let Ok(entries) = std::fs::read_dir(dir) else {
                continue;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                if !path
                    .extension()
                    .map(|e| e.eq_ignore_ascii_case("lnk"))
                    .unwrap_or(false)
                {
                    continue;
                }
                let resolved = (|| -> windows::core::Result<String> {
                    let link: IShellLinkW =
                        CoCreateInstance(&ShellLink, None::<&IUnknown>, CLSCTX_INPROC_SERVER)?;
                    let file: IPersistFile = link.cast()?;
                    file.Load(&HSTRING::from(path.as_os_str()), STGM_READ)?;
                    let mut buf = [0u16; 1024];
                    link.GetPath(&mut buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)?;
                    Ok(from_wide(&buf))
                })();
                if let Ok(exe) = resolved
                    && !exe.is_empty()
                {
                    out.push(long_path(&exe));
                }
            }
        }
        if we_initialised {
            CoUninitialize();
        }
    }
    out.sort_by_key(|s| s.to_lowercase());
    out.dedup_by(|a, b| a.eq_ignore_ascii_case(b));
    out
}

/// Expand the `{FOLDERID}` prefix Explorer stores in tray icon paths.
fn expand_known_folder(raw: &str) -> Option<String> {
    use windows::Win32::UI::Shell::{
        FOLDERID_ProgramFilesX64, FOLDERID_ProgramFilesX86, FOLDERID_System, FOLDERID_Windows,
        KF_FLAG_DEFAULT, SHGetKnownFolderPath,
    };
    let (guid, rest) = match raw.strip_prefix('{') {
        Some(without) => {
            let (id, rest) = without.split_once('}')?;
            (id.to_uppercase(), rest.trim_start_matches('\\'))
        }
        None => {
            return if raw.is_empty() { None } else { Some(raw.to_string()) };
        }
    };
    let folder = match guid.as_str() {
        "6D809377-6AF0-444B-8957-A3773F02200E" => &FOLDERID_ProgramFilesX64,
        "7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E" => &FOLDERID_ProgramFilesX86,
        "1AC14E77-02E7-4E5D-B744-2EB1AE5198B7" => &FOLDERID_System,
        "F38BF404-1D43-42F2-9305-67DE0B28FC23" => &FOLDERID_Windows,
        _ => return None,
    };
    unsafe {
        let path = SHGetKnownFolderPath(folder, KF_FLAG_DEFAULT, None).ok()?;
        let base = path.to_string().ok()?;
        let _ = windows::Win32::System::Com::CoTaskMemFree(Some(path.0 as *const _));
        Some(format!(r"{}\{}", base.trim_end_matches('\\'), rest))
    }
}

/// Does a path from the process snapshot refer to the same file as `wanted`?
///
/// The snapshot only ever holds absolute paths, but callers can hold relative
/// ones — the self-test takes its target straight off the command line — so a
/// plain string comparison silently misses. Separators are normalised too,
/// because `/` and `\` both turn up.
fn path_matches(found: &str, wanted: &str) -> bool {
    let norm = |s: &str| s.replace('/', "\\").to_lowercase();
    let found_n = norm(found);
    if found_n == norm(wanted) || found_n == norm(&absolute(wanted)) {
        return true;
    }
    // Packaged apps move to a new versioned folder on every update; the same
    // package family plus the path inside it is the same app.
    crate::model::same_exe(found, wanted)
}

/// Resolve a possibly-relative path against the current directory.
///
/// `std::fs::canonicalize` is not used on purpose: it needs the file to exist
/// and returns a `\\?\` prefix, which would stop matching the plain paths the
/// process snapshot produces.
fn absolute(exe: &str) -> String {
    let path = std::path::Path::new(exe);
    if path.is_absolute() {
        return exe.to_string();
    }
    std::env::current_dir()
        .map(|dir| dir.join(path).to_string_lossy().into_owned())
        .unwrap_or_else(|_| exe.to_string())
}

/// Live child processes of `pid`, so a caller can tell whether a kill left
/// helpers orphaned behind the app.
pub fn child_processes(pid: u32) -> Vec<(u32, String)> {
    let mut out = Vec::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                if entry.th32ParentProcessID == pid && entry.th32ProcessID != pid {
                    out.push((entry.th32ProcessID, from_wide(&entry.szExeFile)));
                }
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
    out
}

/// Whether any process of this executable is currently running.
pub fn is_running(exe: &str) -> bool {
    !pids_for_exe(exe).is_empty()
}

/// Background apps worth offering first: things that belong in the tray.
///
/// The point of this app is the ten utilities sitting in the notification area,
/// and they are needle-in-a-haystack in a flat process list. These are the
/// categories that are almost always tray apps, matched on the executable name
/// because that is all a `CreateToolhelp32Snapshot` gives cheaply. Anything the
/// user has already added is shown separately, so this only has to be a good
/// default rather than a complete classification.
pub fn is_background_app(exe: &str) -> bool {
    const HINTS: &[&str] = &[
        // launchers and command palettes
        "raycast", "wox", "flow", "powerrun", "ueli", "keypirinha", "luatools", "pixelperch",
        // clipboard, screenshot, capture
        "sharex", "greenshot", "flameshot", "ditto", "clipboard", "snipaste", "obs",
        // note and menu utilities
        "everything", "deskpins", "windhawk", "powertoys", "quicklook", "onenote",
        // sync, VPN, virtual drives
        "dropbox", "onedrive", "cloudflare", "warp", "google drive", "pcloud", "tresorit",
        // download managers and updaters
        "idman", "vantage", "glasswire", "adguard", "wallpaper",
        // communication clients that live in the tray
        "discord", "telegram", "whatsapp", "signal", "slack", "teams", "zoom",
        // media and controllers
        "spotify", "steam", "epicgameslauncher", "battle.net", "gog", "vitrine",
        "nvcontainer", "overlay", "rtss", "msi afterburner", "logi", "razer", "corsair",
        // assistants and input tools
        "blip", "quickshare", "claude", "chatgpt", "copilot", "opencode",
    ];

    let name = std::path::Path::new(exe)
        .file_stem()
        .map(|s| s.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    if name.is_empty() {
        return false;
    }
    HINTS.iter().any(|hint| name.contains(hint))
}

/// Every pid currently listed by the kernel, in one cheap snapshot.
///
/// Used instead of `OpenProcess` for liveness because `OpenProcess` fails with
/// access denied on elevated or protected processes — and a failed open was
/// being read as "the process exited", so a kill that never happened still
/// reported success.
fn live_pids() -> std::collections::HashSet<u32> {
    let mut out = std::collections::HashSet::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                out.insert(entry.th32ProcessID);
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
    out
}

/// Whether a specific process id is still alive.
pub fn is_running_pid(pid: u32) -> bool {
    live_pids().contains(&pid)
}

/// Every process id together with its parent, for building a process tree.
fn process_parents() -> Vec<(u32, u32)> {
    let mut out = Vec::new();
    unsafe {
        let Ok(snapshot) = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) else {
            return out;
        };
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                out.push((entry.th32ProcessID, entry.th32ParentProcessID));
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
    }
    out
}

/// `roots` plus every process descended from them.
///
/// App-framework programs launch a helper or backend child: Raycast runs a
/// `node.exe` from its own folder, Electron apps run renderers, launchers run
/// update agents. Killing only the parent leaves those orphans holding memory and
/// ports, so the whole subtree goes. Only descendants are collected — a shared
/// runtime that the app merely *uses* is a parent, not a child, and is left alone.
fn with_descendants(roots: &[u32]) -> Vec<u32> {
    if roots.is_empty() {
        return Vec::new();
    }
    let parents = process_parents();
    let mut all: Vec<u32> = roots.to_vec();
    let mut changed = true;
    while changed {
        changed = false;
        for (pid, parent) in &parents {
            if all.contains(parent) && !all.contains(pid) {
                all.push(*pid);
                changed = true;
            }
        }
    }
    all
}

/// The command line a process was actually started with.
///
/// Read through `NtQueryInformationProcess(ProcessCommandLineInformation)`, which
/// returns the real string. The `CommandLineToArgvW(GetCommandLine)` trick only
/// reads the *caller's* command line, so it would report this app's arguments for
/// every other process.
fn command_line_of(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut size: u32 = 0;
        // First call only sizes the buffer and fails with length mismatch.
        let _ = NtQueryInformationProcess(
            handle,
            ProcessCommandLineInformation,
            std::ptr::null_mut(),
            0,
            &mut size,
        );
        if size == 0 {
            let _ = CloseHandle(handle);
            return None;
        }
        let mut buf = vec![0u8; size as usize];
        let status = NtQueryInformationProcess(
            handle,
            ProcessCommandLineInformation,
            buf.as_mut_ptr().cast(),
            size,
            &mut size,
        );
        let _ = CloseHandle(handle);
        if status.0 < 0 {
            return None;
        }
        let us = &*(buf.as_ptr() as *const UNICODE_STRING);
        if us.Buffer.is_null() || us.Length == 0 {
            return None;
        }
        let slice = std::slice::from_raw_parts(us.Buffer.0, (us.Length / 2) as usize);
        Some(OsString::from_wide(slice).to_string_lossy().into_owned())
    }
}

/// Strip the executable token off a full command line, leaving just arguments.
///
/// The exe may be quoted or bare, so this walks the string the way the Windows
/// parser does rather than splitting on whitespace. `exe` is the process's own
/// image path: matching it first is what keeps an unquoted path with spaces
/// (`C:\Program Files\App\app.exe --tray`) from being cut at the first space.
pub fn args_from_command_line(cmd: &str, exe: &str) -> String {
    let trimmed = cmd.trim_start();
    if trimmed.is_empty() {
        return String::new();
    }

    if let Some(stripped) = trimmed.strip_prefix('"') {
        // Quoted exe: the path ends at the closing quote.
        return match stripped.find('"') {
            Some(i) => stripped[i + 1..].trim().to_string(),
            None => String::new(),
        };
    }

    // Bare exe: compare against the known image path, tolerating separator style.
    let exe_norm = exe.replace('/', "\\");
    let cmd_norm = trimmed.replace('/', "\\");
    if !exe_norm.is_empty()
        && cmd_norm.len() >= exe_norm.len()
        && cmd_norm.is_char_boundary(exe_norm.len())
        && cmd_norm[..exe_norm.len()].eq_ignore_ascii_case(&exe_norm)
    {
        let rest = &trimmed[exe_norm.len()..];
        return rest.strip_prefix('"').unwrap_or(rest).trim().to_string();
    }

    match trimmed.find(char::is_whitespace) {
        Some(i) => trimmed[i..].trim().to_string(),
        None => String::new(),
    }
}

/// The working directory to start an app in.
///
/// Its own folder is the right default: it is what Explorer uses for most
/// shortcuts, and it is where apps look for their config and assets. Reading the
/// original directory out of a live process means walking another process's PEB,
/// which needs extra access rights that fail on elevated apps for no real gain.
fn default_cwd(exe: &str) -> String {
    std::path::Path::new(exe)
        .parent()
        .map(|p| p.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// Build the restore record for a running app, read from the live process.
pub fn capture_launch_spec(exe: &str, hidden: bool) -> Option<super::model::LaunchSpec> {
    let pid = *pids_for_exe(exe).first()?;
    let args = command_line_of(pid)
        .map(|c| args_from_command_line(&c, exe))
        .unwrap_or_default();

    Some(super::model::LaunchSpec {
        exe: exe.to_string(),
        args,
        cwd: default_cwd(exe),
        hidden,
        aumid: aumid_for_pid(pid),
    })
}

/// Application User Model ID of a packaged process, e.g.
/// `5319275A.WhatsAppDesktop_cv1g1gvanyjgm!App`. `None` for ordinary desktop
/// programs.
fn aumid_for_pid(pid: u32) -> Option<String> {
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut len = 0u32;
        let _ = GetApplicationUserModelId(handle, &mut len, None);
        if len == 0 {
            let _ = CloseHandle(handle);
            return None;
        }
        let mut buf = vec![0u16; len as usize + 1];
        let err = GetApplicationUserModelId(handle, &mut len, Some(PWSTR(buf.as_mut_ptr())));
        let _ = CloseHandle(handle);
        if err.0 != 0 {
            return None;
        }
        let id = from_wide(&buf);
        if id.is_empty() { None } else { Some(id) }
    }
}

/// Find the AUMID of the currently installed version of a packaged app from
/// its executable path. Used when a tracked app was closed earlier, so there is
/// no live process to ask.
fn aumid_for_exe(exe: &str) -> Option<String> {
    let family = crate::model::winapps_family(exe)?;
    // The app id is the part after `!`; the Start menu knows the full string.
    // Ask the registry where packaged apps register their AppUserModelID.
    let candidates = [
        format!(r"Software\Classes\ActivatableClasses\Package\{family}"),
        format!(r"Software\Classes\AppUserModelId\{family}"),
    ];
    for path in &candidates {
        if let Some(id) = find_aumid_in_key(path, &family) {
            return Some(id);
        }
    }
    // Fall back to the convention WhatsApp and most Store apps use: the
    // package family plus `!App`.
    Some(format!("{family}!App"))
}

fn find_aumid_in_key(subkey: &str, family: &str) -> Option<String> {
    use windows::Win32::System::Registry::{
        HKEY, HKEY_CURRENT_USER, KEY_READ, RegCloseKey, RegEnumKeyExW, RegOpenKeyExW,
    };
    let subkey_w = wide(OsStr::new(subkey));
    unsafe {
        let mut key = HKEY::default();
        if RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(subkey_w.as_ptr()), None, KEY_READ, &mut key)
            != windows::Win32::Foundation::ERROR_SUCCESS
        {
            return None;
        }
        let mut found = None;
        let mut index = 0u32;
        loop {
            let mut name = vec![0u16; 256];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(
                key,
                index,
                Some(PWSTR(name.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            ) != windows::Win32::Foundation::ERROR_SUCCESS
            {
                break;
            }
            index += 1;
            let n = String::from_utf16_lossy(&name[..len as usize]);
            if n.starts_with(family) && n.contains('!') {
                found = Some(n);
                break;
            }
        }
        let _ = RegCloseKey(key);
        found
    }
}

/// Outcome of asking one app to close.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CloseOutcome {
    Closed,
    /// The app could not be terminated because it runs at a higher integrity
    /// level (as administrator). Distinct from `Failed` because the fix is for
    /// the user to run this app elevated, not to retry.
    AccessDenied,
    Failed,
    NotRunning,
}

/// Close every process of an app.
///
/// This terminates immediately by design: a graceful close can raise a
/// "save changes?" dialog, and a dialog is exactly the popup this app exists to
/// avoid. Background tray apps carry no unsaved state worth preserving.
pub fn close_app(exe: &str, timeout_ms: u64) -> CloseOutcome {
    // One snapshot for the whole operation. Rescanning the machine in the polling
    // loop was the reason closing felt stuck: every check re-opened a handle to
    // every process on the system.
    let paths = snapshot_paths();
    let mut roots: Vec<u32> = paths
        .iter()
        .filter(|(_, p)| path_matches(&p.to_string_lossy(), exe))
        .map(|(pid, _)| *pid)
        .collect();
    if roots.is_empty() {
        return CloseOutcome::NotRunning;
    }
    // Services live in session 0 and protected system processes refuse
    // termination; leave those out so a session-0 twin cannot make a
    // closable app look un-closable. A process in another session cannot be
    // killed from the desktop at all.
    let my_session = current_session();
    roots.retain(|pid| {
        let mut sid = 0u32;
        unsafe {
            let _ = ProcessIdToSessionId(*pid, &mut sid);
        }
        sid == my_session
    });
    if roots.is_empty() {
        return CloseOutcome::AccessDenied;
    }

    // Descendants first: killing the parent would orphan them, and an orphaned
    // helper is exactly the stray process that keeps a fan spinning.
    let mut tree = with_descendants(&roots);
    tree.reverse();
    let denied = terminate_all(&tree);

    // Nothing could even be opened for termination: retrying will not help, and
    // the caller should hear "run as administrator" rather than an invented
    // timeout failure.
    if denied == tree.len() {
        return CloseOutcome::AccessDenied;
    }

    // Poll with one cheap snapshot per pass, checking the tree as a set. The
    // previous version opened a handle per pid per pass, which meant an elevated
    // process made `OpenProcess` fail and was read as "already exited" — a kill
    // that never happened used to report success.
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_millis(timeout_ms.max(1500));
    loop {
        let live = live_pids();
        if !tree.iter().any(|pid| live.contains(pid)) {
            return CloseOutcome::Closed;
        }
        if std::time::Instant::now() >= deadline {
            // Something ignored the request; try once more, harder, then report.
            let denied = terminate_all(&tree);
            std::thread::sleep(std::time::Duration::from_millis(250));
            let live = live_pids();
            let still_running = tree.iter().any(|pid| live.contains(pid));
            return if !still_running {
                CloseOutcome::Closed
            } else if denied > 0 && denied == tree.len() {
                CloseOutcome::AccessDenied
            } else {
                CloseOutcome::Failed
            };
        }
        std::thread::sleep(std::time::Duration::from_millis(40));
    }
}

/// Terminate every pid in `pids`, returning how many were refused because of
/// insufficient rights.
///
/// Only `ERROR_ACCESS_DENIED` counts: a process that has already exited also
/// makes `OpenProcess` fail, with `ERROR_INVALID_PARAMETER`, and calling that
/// "access denied" would tell the user to run as administrator for no reason.
fn terminate_all(pids: &[u32]) -> usize {
    let mut denied = 0;
    for pid in pids {
        unsafe {
            match OpenProcess(PROCESS_TERMINATE, false, *pid) {
                Ok(handle) => {
                    let _ = TerminateProcess(handle, 0);
                    let _ = CloseHandle(handle);
                }
                Err(_) => {
                    if GetLastError() == windows::Win32::Foundation::ERROR_ACCESS_DENIED {
                        denied += 1;
                    }
                }
            }
        }
    }
    denied
}

/// Start a packaged (Store/MSIX) app through the shell's activation manager.
///
/// Packaged apps cannot be started with `CreateProcessW` on their exe path: the
/// package identity is set up by the AppX activation service. Returns the pid
/// of the process the activation produced when one is reported.
fn activate_packaged(aumid: &str) -> Result<u32, String> {
    use windows::Win32::System::Com::{
        CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize,
    };
    use windows::Win32::UI::Shell::{
        AO_NOSPLASHSCREEN, ACTIVATEOPTIONS, ApplicationActivationManager,
        IApplicationActivationManager,
    };
    use windows::core::HSTRING;

    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let initialised = hr.is_ok();
        let result = (|| -> windows::core::Result<u32> {
            let manager: IApplicationActivationManager =
                CoCreateInstance(&ApplicationActivationManager, None::<&windows::core::IUnknown>, CLSCTX_LOCAL_SERVER)?;
            let id = HSTRING::from(aumid);
            manager.ActivateApplication(&id, None, ACTIVATEOPTIONS(AO_NOSPLASHSCREEN.0))
        })();
        if initialised {
            CoUninitialize();
        }
        match result {
            Ok(pid) => Ok(pid),
            Err(e) => Err(format!("{} ({aumid})", e.message())),
        }
    }
}

/// Start an app again from a captured spec, optionally without a window.
///
/// `SW_HIDE` covers most apps; [`hide_windows_for`] handles the rest, which create
/// their window a moment after starting.
///
/// Packaged apps go through the shell's activation manager using their AUMID;
/// everything else is started directly.
pub fn relaunch(spec: &super::model::LaunchSpec) -> Result<u32, String> {
    // A packaged app: activate by AUMID. Its exe path is inside WindowsApps,
    // which CreateProcessW cannot launch with package identity.
    if let Some(aumid) = spec.aumid.as_deref().filter(|s| !s.is_empty()) {
        return activate_packaged(aumid);
    }
    // Store apps without a recorded AUMID (e.g. launched from a startup entry)
    // still need activation, never a bare CreateProcessW.
    if let Some(aumid) = aumid_for_exe(&spec.exe) {
        return activate_packaged(&aumid);
    }

    let exe_w = wide(OsStr::new(&spec.exe));
    let mut cmd_w = wide(OsStr::new(&spec.command_line()));
    // A working directory that no longer exists makes CreateProcessW fail with
    // ERROR_DIRECTORY before it even looks at the executable, so fall back to
    // inheriting the current one instead of refusing to start the app.
    let cwd_w = if spec.cwd.is_empty() || !std::path::Path::new(&spec.cwd).is_dir() {
        None
    } else {
        Some(wide(OsStr::new(&spec.cwd)))
    };

    let mut si = STARTUPINFOW {
        cb: std::mem::size_of::<STARTUPINFOW>() as u32,
        ..Default::default()
    };
    if spec.hidden {
        si.dwFlags = STARTF_USESHOWWINDOW;
        si.wShowWindow = SW_HIDE.0 as u16;
    }

    let mut pi = PROCESS_INFORMATION::default();
    let cwd_param = cwd_w
        .as_ref()
        .map(|c| PCWSTR(c.as_ptr()))
        .unwrap_or_else(PCWSTR::null);

    let result = unsafe {
        CreateProcessW(
            PCWSTR(exe_w.as_ptr()),
            Some(PWSTR(cmd_w.as_mut_ptr())),
            None,
            None,
            false,
            CREATE_NO_WINDOW,
            None,
            cwd_param,
            &si,
            &mut pi,
        )
    };

    match result {
        Ok(()) => {
            let pid = pi.dwProcessId;
            unsafe {
                let _ = CloseHandle(pi.hProcess);
                let _ = CloseHandle(pi.hThread);
            }
            Ok(pid)
        }
        Err(e) => Err(format!("{} ({})", e.message(), spec.exe)),
    }
}

/// Watch for windows belonging to `pid` — or to any helper it spawned — and
/// hide them as they appear.
///
/// Runs on its own thread for `secs`, then stops. This is what makes the silent
/// path work for apps that create their window a second or two after launch, and
/// for launchers that start the real app as a child (Discord's Update.exe starts
/// Discord.exe; Raycast starts node.exe): a child's window belongs to the child's
/// pid, so watching only the process we started would miss it.
pub fn hide_windows_for(pid: u32, secs: u64) {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(secs);
    while std::time::Instant::now() < deadline {
        let tree = with_descendants(&[pid]);
        unsafe {
            let _ = EnumWindows(Some(hide_cb), LPARAM(&tree as *const Vec<u32> as isize));
        }
        std::thread::sleep(std::time::Duration::from_millis(120));
    }
}

unsafe extern "system" fn hide_cb(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
    let tree = unsafe { &*(lparam.0 as *const Vec<u32>) };
    let mut owner: u32 = 0;
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut owner));
        // A window with no title is a tooltip, an IME surface or a hidden
        // helper; hiding those would be pointless noise.
        if tree.contains(&owner) && IsWindowVisible(hwnd).as_bool() && GetWindowTextLengthW(hwnd) > 0
        {
            let _ = ShowWindow(hwnd, SW_HIDE);
        }
    }
    true.into()
}

/// Answer slot for [`has_visible_window`]. EnumWindows reports only success or
/// failure, not what the callback found, so the result is recorded out of band.
static VISIBLE_FOUND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

unsafe extern "system" fn visible_probe(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
    use std::sync::atomic::Ordering;

    let target = lparam.0 as u32;
    let mut owner: u32 = 0;
    unsafe {
        let _ = GetWindowThreadProcessId(hwnd, Some(&mut owner));
        if owner == target && IsWindowVisible(hwnd).as_bool() && GetWindowTextLengthW(hwnd) > 0 {
            VISIBLE_FOUND.store(true, Ordering::Relaxed);
        }
    }
    // Keep walking; the flag carries the answer.
    true.into()
}

/// Whether any top-level window owned by `pid` is currently visible.
///
/// Used by the self-test to prove the hidden-restore path actually hid
/// something, rather than trusting that `SW_HIDE` was honoured.
pub fn has_visible_window(pid: u32) -> bool {
    use std::sync::atomic::Ordering;

    VISIBLE_FOUND.store(false, Ordering::Relaxed);
    unsafe {
        let _ = EnumWindows(Some(visible_probe), LPARAM(pid as isize));
    }
    VISIBLE_FOUND.load(Ordering::Relaxed)
}

/// Put a window in the foreground even when this process is not allowed to.
///
/// Windows only lets the process that owns the foreground window change it, to
/// stop apps stealing focus. A freshly started app is not that process, so a
/// plain `SetForegroundWindow` is silently ignored — the window appears behind
/// whatever is maximised, which reads as "the app didn't open". The documented
/// workaround is to attach to the foreground thread's input queue first, which
/// temporarily makes us a legitimate foreground candidate.
unsafe fn raise_to_front(hwnd: HWND) {
    unsafe {
        let fg = GetForegroundWindow();
        let this_thread = GetCurrentThreadId();
        let mut fg_thread = 0u32;
        if !fg.is_invalid() {
            fg_thread = GetWindowThreadProcessId(fg, None);
        }

        let attached = fg_thread != 0 && fg_thread != this_thread
            && AttachThreadInput(this_thread, fg_thread, true).as_bool();

        // The topmost toggle raises the window above everything regardless of
        // foreground permission, which is what actually makes it visible when
        // another app is maximised. It is reverted immediately afterwards so the
        // window does not stay pinned above other windows.
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
        );
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);

        // Revert immediately. An earlier version slept here to hold the flag, which
        // blocked the UI thread for 120 ms per call and made the whole window
        // stutter. The raise itself does the work; the pause is not needed.
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_NOTOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE,
        );

        if attached {
            let _ = AttachThreadInput(this_thread, fg_thread, false);
        }
    }
}

/// Whether this process's main window is missing, minimised, or parked off-screen.
///
/// Separate from [`force_show_main_window`] so the caller can ask every frame and
/// only act when something is actually wrong, instead of fighting the user's own
/// moves once the window is properly on screen.
pub fn main_window_needs_restore() -> bool {
    let hwnd = cached_main_window();
    if hwnd.0.is_null() {
        return false;
    }
    unsafe {
        let mut rect = RECT::default();
        // A window parked at -32000 without WS_MINIMIZE has a rousing
        // "normal" rect from IsIconic's point of view, so the off-screen
        // check is what catches a start that came up minimised.
        let offscreen = GetWindowRect(hwnd, &mut rect).is_ok()
            && (rect.right - rect.left < 320 || rect.left <= -30000);
        offscreen || IsIconic(hwnd).as_bool()
    }
}

/// Force this process's main window into a normal, visible, foreground state.
///
/// Launching a GUI-subsystem exe from a console, a script or a second copy can
/// pass `STARTUPINFO.wShowWindow = SW_SHOWMINNOACTIVE`, which leaves the window
/// minimised at the -25600,-25600 parking position. That looks identical to an app
/// that failed to start, so rather than trusting the launch flags the window is
/// restored explicitly once it exists.
pub fn force_show_main_window() -> bool {
    unsafe extern "system" fn restore(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let me = lparam.0 as u32;
        let mut pid: u32 = 0;
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != me {
                return true.into();
            }
            // The tray helper lives in its own class and must stay hidden.
            let mut class = [0u16; 64];
            let n = GetClassNameW(hwnd, &mut class);
            let class_name = String::from_utf16_lossy(&class[..n.max(0) as usize]);
            if class_name.contains("Tray") {
                return true.into();
            }
            let mut text = [0u16; 128];
            let t = GetWindowTextW(hwnd, &mut text);
            let title = String::from_utf16_lossy(&text[..t.max(0) as usize]);
            if !title.contains("Gaming Session") {
                return true.into();
            }
            let _ = ShowWindow(hwnd, SW_RESTORE);

            // Restoring alone does not always clear the minimised placement, so
            // the window is also given an explicit normal position and size. This
            // is what actually makes it appear, as opposed to merely reporting a
            // normal rect while still parked off-screen.
            let mut rect = RECT::default();
            if GetWindowRect(hwnd, &mut rect).is_ok()
                && (rect.right - rect.left < 320 || rect.left <= -30000)
            {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_NOTOPMOST),
                    120,
                    120,
                    980,
                    620,
                    SWP_SHOWWINDOW,
                );
            }
            raise_to_front(hwnd);
        }
        true.into()
    }

    let me = std::process::id();
    unsafe {
        let _ = EnumWindows(Some(restore), LPARAM(me as isize));
    }
    true
}

/// Bring whatever window the already-running instance owns to the front.
///
/// Used when a second copy is launched: instead of exiting silently (which looks
/// exactly like a broken app), the existing window is raised so the double-click
/// does what the user expected.
pub fn focus_existing_instance() -> bool {
    unsafe extern "system" fn raise(hwnd: HWND, lparam: LPARAM) -> windows::core::BOOL {
        let mut pid: u32 = 0;
        unsafe {
            let _ = GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid != lparam.0 as u32 {
                return true.into();
            }
            // The tray's helper window shares the title, so skip it by class.
            let mut class = [0u16; 64];
            let n = GetClassNameW(hwnd, &mut class);
            if String::from_utf16_lossy(&class[..n.max(0) as usize]).contains("Tray") {
                return true.into();
            }
            let mut text = [0u16; 64];
            let n = GetWindowTextW(hwnd, &mut text);
            let title = String::from_utf16_lossy(&text[..n.max(0) as usize]);
            if title.contains("Gaming Session") {
                // Show it even if the first copy was closed to the tray.
                if !IsWindowVisible(hwnd).as_bool() {
                    // The first copy hid itself through winit, which only
                    // clears a visibility kit flag: the window's WS_VISIBLE
                    // stays set, and plain ShowWindow(SW_RESTORE) then sees
                    // "already visible" and does nothing. A hide/show pair
                    // through ShowWindow is what turns the flag into an
                    // actual ShowWindow call that reports
                    // SW_SHOWNOACTIVATE, so the process's own frame loop
                    // un-hides it and it repaints.
                    let _ = ShowWindow(hwnd, SW_HIDE);
                    let _ = ShowWindow(hwnd, windows::Win32::UI::WindowsAndMessaging::SW_SHOWNOACTIVATE);
                } else {
                    let _ = ShowWindow(hwnd, SW_RESTORE);
                }
                raise_to_front(hwnd);
                return false.into();
            }
        }
        true.into()
    }

    // Find the instance by its process name, skipping ourselves — a second copy
    // would otherwise match its own pid and raise nothing.
    let Some(other) = pid_of_process_named("gaming-session.exe") else {
        return false;
    };
    unsafe {
        let _ = EnumWindows(Some(raise), LPARAM(other as isize));
    }
    true
}

/// First pid whose image name matches, case-insensitively, excluding this process.
fn pid_of_process_named(name: &str) -> Option<u32> {
    unsafe {
        let snapshot = CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0).ok()?;
        let mut entry = PROCESSENTRY32W {
            dwSize: std::mem::size_of::<PROCESSENTRY32W>() as u32,
            ..Default::default()
        };
        let me = std::process::id();
        let mut found = None;
        if Process32FirstW(snapshot, &mut entry).is_ok() {
            loop {
                if entry.th32ProcessID != me && from_wide(&entry.szExeFile).eq_ignore_ascii_case(name) {
                    found = Some(entry.th32ProcessID);
                    break;
                }
                if Process32NextW(snapshot, &mut entry).is_err() {
                    break;
                }
            }
        }
        let _ = CloseHandle(snapshot);
        found
    }
}

/// Handle of the single-instance mutex, kept open for the life of the process.
///
/// Closing the handle destroys the mutex when no other process holds it, and
/// the next launch would then create a fresh one and also think it is the
/// first copy. The handle must outlive the claim. Stored as an integer because
/// a raw HANDLE is not `Send` and so cannot live in a static.
static INSTANCE_MUTEX: std::sync::atomic::AtomicIsize = std::sync::atomic::AtomicIsize::new(0);

/// Claim the single-instance mutex, returning `false` if another copy holds it.
///
/// Uses the `Local\` namespace on purpose: `Global\` requires
/// SeCreateGlobalPrivilege, which a normal user account may not have, and a
/// failed create would make every copy think it is the first one.
pub fn claim_single_instance() -> bool {
    use std::sync::atomic::Ordering;
    unsafe {
        let name = wide(OsStr::new("Local\\GamingSessionSingleInstance"));
        match CreateMutexW(None, true, PCWSTR(name.as_ptr())) {
            // A pre-existing mutex makes GetLastError report this, which is how
            // a second instance is detected. The handle is stored so it stays
            // open; a repeat claim in this same process sees the stored one.
            Ok(handle) => {
                let fresh = GetLastError() != ERROR_ALREADY_EXISTS;
                if fresh {
                    // Keep this handle for the life of the process so the
                    // mutex object stays alive; closing it would let a later
                    // launch think it is the first copy.
                    INSTANCE_MUTEX.store(handle.0 as isize, Ordering::Relaxed);
                } else {
                    // Someone else owns it. Do NOT keep this handle: holding a
                    // handle ourselves would keep the mutex object alive and
                    // make every retry report "already exists" even after the
                    // other copy has exited.
                    let _ = CloseHandle(handle);
                }
                fresh
            }
            Err(_) => true,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_quoted_exe_and_keeps_arguments() {
        assert_eq!(
            args_from_command_line(
                r#""C:\Program Files\App\app.exe" --tray --minimized"#,
                r"C:\Program Files\App\app.exe"
            ),
            "--tray --minimized"
        );
    }

    #[test]
    fn strips_bare_exe_and_keeps_arguments() {
        assert_eq!(
            args_from_command_line(r"C:\app.exe --flag", r"C:\app.exe"),
            "--flag"
        );
    }

    #[test]
    fn handles_a_command_line_with_no_arguments() {
        assert_eq!(args_from_command_line(r#""C:\app.exe""#, r"C:\app.exe"), "");
        assert_eq!(args_from_command_line(r"C:\app.exe", r"C:\app.exe"), "");
        assert_eq!(args_from_command_line("", r"C:\app.exe"), "");
    }

    #[test]
    fn keeps_quoted_arguments_intact() {
        assert_eq!(
            args_from_command_line(
                r#""C:\a b\c.exe" --path "C:\Some Dir""#,
                r"C:\a b\c.exe"
            ),
            r#"--path "C:\Some Dir""#
        );
    }

    #[test]
    fn unquoted_path_with_spaces_keeps_its_arguments() {
        // The old parser cut at the first space and returned "Files\App\app.exe
        // --tray" as the arguments, so the app was restored with garbage.
        assert_eq!(
            args_from_command_line(
                r"C:\Program Files\App\app.exe --tray --minimized",
                r"C:\Program Files\App\app.exe"
            ),
            "--tray --minimized"
        );
    }

    #[test]
    fn unquoted_path_with_spaces_compares_separator_style() {
        assert_eq!(
            args_from_command_line(
                r"C:/Program Files/App/app.exe /background",
                r"C:\Program Files\App\app.exe"
            ),
            "/background"
        );
    }

    #[test]
    fn normalizes_a_short_path_to_its_long_form() {
        // GetLongPathNameW resolves 8.3 names on a real machine; a path that
        // does not exist must come back untouched rather than mangled.
        let missing = r"C:\definitely-not-a-real-folder-xyz\app.exe";
        assert_eq!(normalize_exe_path(missing), missing);
        assert_eq!(
            normalize_exe_path(r"C:/Program Files/App/app.exe"),
            r"C:\Program Files\App\app.exe"
        );
    }

    #[test]
    fn default_cwd_is_the_executable_folder() {
        assert_eq!(
            default_cwd(r"C:\Program Files\App\app.exe"),
            r"C:\Program Files\App"
        );
    }

    #[test]
    fn command_line_quoting_survives_spaces() {
        let spec = super::super::model::LaunchSpec {
            exe: r"C:\Program Files\App\app.exe".into(),
            args: "--tray".into(),
            cwd: String::new(),
            hidden: true,
            aumid: None,
        };
        assert_eq!(
            spec.command_line(),
            r#""C:\Program Files\App\app.exe" --tray"#
        );
    }

    #[test]
    fn packaged_app_paths_match_across_version_updates() {
        let old = r"C:\Program Files\WindowsApps\5319275A.WhatsAppDesktop_2.2647.101.0_x64__cv1g1gvanyjgm\WhatsApp.Root.exe";
        let new = r"C:\Program Files\WindowsApps\5319275A.WhatsAppDesktop_2.2649.103.0_x64__cv1g1gvanyjgm\WhatsApp.Root.exe";
        assert!(super::super::model::same_exe(old, new));
        assert_eq!(
            super::super::model::winapps_family(new).as_deref(),
            Some("5319275a.whatsappdesktop_cv1g1gvanyjgm")
        );
        // A different app inside the same package is not the same app.
        let other = r"C:\Program Files\WindowsApps\5319275A.WhatsAppDesktop_2.2649.103.0_x64__cv1g1gvanyjgm\Other.exe";
        assert!(!super::super::model::same_exe(new, other));
    }

    #[test]
    fn tray_icon_registry_returns_something_parseable() {
        // The registry is real machine state; the call must never panic and
        // every path it returns must be absolute after known-folder expansion.
        for exe in tray_icon_apps() {
            assert!(
                exe.starts_with(r"C:\") || exe.starts_with(r"\\"),
                "unexpected tray path: {exe}"
            );
        }
    }
}