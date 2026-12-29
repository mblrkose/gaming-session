//! Made-up but realistic contents for the README screenshot (`--screenshot`).
//!
//! Static on purpose: the screenshot must look the same on every machine and
//! must never depend on what happens to be running on the machine that builds
//! the docs.

use crate::model::{Config, Settings, TrackedApp, same_exe};
use crate::startup::StartupApp;
use crate::win::ProcInfo;

pub fn demo_config() -> Config {
    Config {
        tracked: vec![
            TrackedApp::new(r"C:\Users\you\AppData\Local\Discord\Discord.exe", "Discord"),
            TrackedApp::new(r"C:\Program Files\ShareX\ShareX.exe", "ShareX"),
            TrackedApp::new(r"C:\Users\you\AppData\Roaming\Spotify\Spotify.exe", "Spotify"),
            TrackedApp::new(r"C:\Program Files\Godot\godot.exe", "Godot"),
        ],
        settings: Settings::default(),
    }
}

pub fn startup_apps() -> Vec<StartupApp> {
    let app = |name: &str, exe: &str, running: bool, tray: bool| StartupApp {
        name: name.to_string(),
        exe: exe.to_string(),
        args: String::new(),
        cwd: String::new(),
        source: "Registry Run (this user)".to_string(),
        running,
        tray,
    };
    vec![
        app("Discord", r"C:\Users\you\AppData\Local\Discord\Discord.exe", true, true),
        app("ShareX", r"C:\Program Files\ShareX\ShareX.exe", true, true),
        app("Spotify", r"C:\Users\you\AppData\Roaming\Spotify\Spotify.exe", true, true),
        app("Steam", r"C:\Program Files (x86)\Steam\steam.exe", true, false),
        app("OneDrive", r"C:\Program Files\Microsoft OneDrive\OneDrive.exe", false, false),
        app("Godot", r"C:\Program Files\Godot\godot.exe", false, false),
    ]
}

pub fn tray_exes() -> Vec<String> {
    vec![
        r"C:\Users\you\AppData\Local\Discord\Discord.exe".into(),
        r"C:\Program Files\ShareX\ShareX.exe".into(),
        r"C:\Users\you\AppData\Roaming\Spotify\Spotify.exe".into(),
        r"C:\Users\you\AppData\Local\Programs\Raycast\Raycast.exe".into(),
    ]
}

pub fn procs() -> Vec<ProcInfo> {
    let proc = |exe: &str, has_window: bool, closable: bool| ProcInfo {
        exe: std::path::PathBuf::from(exe),
        name: std::path::Path::new(exe)
            .file_name()
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_default(),
        has_window,
        closable,
    };
    vec![
        proc(r"C:\Users\you\AppData\Local\Discord\Discord.exe", false, true),
        proc(r"C:\Program Files\ShareX\ShareX.exe", false, true),
        proc(r"C:\Users\you\AppData\Roaming\Spotify\Spotify.exe", false, true),
        proc(r"C:\Users\you\AppData\Local\Programs\Raycast\Raycast.exe", false, true),
        proc(r"C:\Program Files (x86)\Steam\steam.exe", false, true),
        proc(r"C:\Program Files\Google\Chrome\Application\chrome.exe", true, true),
        proc(r"C:\Program Files\WindowsApps\5319275A.WhatsAppDesktop_2.2649.103.0_x64__cv1g1gvanyjgm\WhatsApp.Root.exe", false, true),
        proc(r"C:\Windows\System32\notepad.exe", true, true),
    ]
}

/// Shortcuts that exist on the demo machine, used by the priority colouring.
pub fn shortcut_exes() -> Vec<String> {
    vec![
        r"C:\Program Files\Google\Chrome\Application\chrome.exe".into(),
        r"C:\Program Files\WindowsApps\5319275A.WhatsAppDesktop_2.2649.103.0_x64__cv1g1gvanyjgm\WhatsApp.Root.exe".into(),
    ]
}

/// A shortcut is on the desktop or Start menu for this executable.
pub fn has_shortcut(shortcuts: &[String], exe: &str) -> bool {
    shortcuts.iter().any(|s| same_exe(s, exe))
}
