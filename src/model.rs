//! Data model and on-disk persistence.
//!
//! Everything the app remembers between runs lives in `%APPDATA%\GamingSession\`:
//!
//! * `config.json`   — the user's chosen apps and settings.
//! * `session.json`  — the in-flight gaming session, written *before* the first
//!                     process is killed so a crash mid-session cannot lose the
//!                     information needed to bring the apps back.
//! * `session.lock`  — single-instance mutex file.

use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};

/// Everything needed to start a program again the way it was running.
///
/// Captured from the live process immediately before it is closed, so arguments
/// and working directory are the real ones rather than a guess from a shortcut.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
pub struct LaunchSpec {
    /// Absolute path to the executable.
    pub exe: String,
    /// Raw argument string, exactly as the process was started with it.
    pub args: String,
    /// Working directory the process was started in.
    pub cwd: String,
    /// Restore without showing a window (tray-only, no popup stealing focus).
    pub hidden: bool,
    /// Application User Model ID for packaged (Microsoft Store / MSIX) apps.
    /// Those cannot be started by exe path, only through the shell's app
    /// activation manager, and the id is the only stable name they have.
    #[serde(default)]
    pub aumid: Option<String>,
}

impl LaunchSpec {
    /// The command line to hand to `CreateProcessW`, with the exe quoted so
    /// paths containing spaces survive argument parsing.
    pub fn command_line(&self) -> String {
        if self.args.trim().is_empty() {
            format!("\"{}\"", self.exe)
        } else {
            format!("\"{}\" {}", self.exe, self.args)
        }
    }
}

/// An app the user has put in the "close before gaming" set.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct TrackedApp {
    /// Executable path. Doubles as the identity key (compared case-insensitively).
    pub exe: String,
    /// Friendly name shown in the list.
    pub display: String,
    /// Whether this app takes part in sessions.
    pub enabled: bool,
}

impl TrackedApp {
    pub fn new(exe: impl Into<String>, display: impl Into<String>) -> Self {
        Self {
            exe: exe.into(),
            display: display.into(),
            enabled: true,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Settings {
    /// Global hotkey that toggles a session, e.g. `Ctrl+Alt+G`.
    pub hotkey: String,
    /// Restore apps without showing their windows.
    pub restore_hidden: bool,
    /// How long to wait for a closed app to actually disappear before
    /// terminating it a second time.
    pub close_timeout_ms: u64,
    /// How long to keep hiding windows an app pops up while it starts.
    pub hide_window_secs: u64,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            hotkey: "Ctrl+Alt+G".to_string(),
            restore_hidden: true,
            close_timeout_ms: 2500,
            hide_window_secs: 6,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Config {
    pub tracked: Vec<TrackedApp>,
    #[serde(default)]
    pub settings: Settings,
}

/// A session that is currently running: apps were closed, and these are the
/// specs needed to bring them back.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveSession {
    /// Unix seconds when the session started.
    pub started_at: u64,
    /// One entry per app that was actually closed.
    pub specs: Vec<LaunchSpec>,
}

/// Root of the app's own data directory, created on demand.
pub fn data_dir() -> PathBuf {
    let base = std::env::var_os("APPDATA")
        .map(PathBuf::from)
        .unwrap_or_else(std::env::temp_dir);
    let dir = base.join("GamingSession");
    let _ = std::fs::create_dir_all(&dir);
    dir
}

fn read_json<T: for<'de> Deserialize<'de>>(path: &Path) -> Option<T> {
    let text = std::fs::read_to_string(path).ok()?;
    serde_json::from_str(&text).ok()
}

/// Write via a temp file plus rename, so an interrupted write can never leave a
/// half-written file where the next run expects valid JSON.
fn write_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    let text = serde_json::to_string_pretty(value)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))?;
    // Temp next to the target with a distinct suffix, so config and session do
    // not share a temp file when two worker threads save at once.
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    std::fs::write(&tmp, text)?;
    std::fs::rename(&tmp, path)
}

impl Config {
    pub fn load() -> Self {
        read_json(&data_dir().join("config.json")).unwrap_or_default()
    }

    pub fn save(&self) {
        let _ = write_json(&data_dir().join("config.json"), self);
    }

    /// Index of a tracked app by executable path, compared the same way as
    /// everywhere else (case-insensitive, separators normalised).
    pub fn index_of(&self, exe: &str) -> Option<usize> {
        self.tracked.iter().position(|a| same_exe(&a.exe, exe))
    }

    pub fn is_tracked(&self, exe: &str) -> bool {
        self.index_of(exe).is_some()
    }
}

impl ActiveSession {
    /// Record one app's launch spec, replacing any earlier record for it.
    pub fn remember_spec(spec: &LaunchSpec) {
        let mut session = Self::load().unwrap_or(Self {
            started_at: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_secs())
                .unwrap_or(0),
            specs: Vec::new(),
        });
        // Replace an older record for the same exe rather than duplicating it.
        session.specs.retain(|s| !same_exe(&s.exe, &spec.exe));
        session.specs.push(spec.clone());
        session.save();
    }

    /// Forget one app, used after reopening just that app.
    pub fn forget_one(exe: &str) {
        let Some(mut session) = Self::load() else {
            return;
        };
        session.specs.retain(|s| !same_exe(&s.exe, exe));
        if session.specs.is_empty() {
            Self::clear();
        } else {
            session.save();
        }
    }

    /// Persist if anything is left; clear the file when the list is empty.
    pub fn save_if_any(&mut self) {
        if self.specs.is_empty() {
            Self::clear();
        } else {
            self.save();
        }
    }

    pub fn load() -> Option<Self> {
        read_json(&data_dir().join("session.json"))
    }

    pub fn save(&self) {
        let _ = write_json(&data_dir().join("session.json"), self);
    }

    pub fn clear() {
        let _ = std::fs::remove_file(data_dir().join("session.json"));
    }
}

/// Case-insensitive executable-path comparison, treating `/` and `\` as equal so
/// the same app never appears twice under two spellings of its path.
///
/// Packaged apps live under a folder named after their exact version
/// (`WindowsApps\Vendor.App_2.2649.103.0_x64__hash\App.exe`), so an update moves
/// the executable while the app is the same. Those paths are compared by package
/// family plus the path inside the package instead, or every update silently
/// broke the link to a tracked app.
pub fn same_exe(a: &str, b: &str) -> bool {
    exe_key(a) == exe_key(b)
}

/// One canonical identity string for an executable path: the lowercased path,
/// or for a packaged app the package family plus the path inside the package.
///
/// `same_exe` is `exe_key(a) == exe_key(b)`. Calling this once per path and
/// comparing keys is how the UI checks hundreds of paths per frame without
/// re-normalising the same strings over and over.
pub fn exe_key(exe: &str) -> String {
    let lower = exe.replace('/', "\\").to_lowercase();
    winapps_key(&lower).unwrap_or(lower)
}

/// Package family name of a packaged app's executable path, e.g.
/// `5319275A.WhatsAppDesktop_cv1g1gvanyjgm` for
/// `...\WindowsApps\5319275A.WhatsAppDesktop_2.2649.103.0_x64__cv1g1gvanyjgm\WhatsApp.Root.exe`.
pub fn winapps_family(exe: &str) -> Option<String> {
    let norm = exe.replace('/', "\\").to_lowercase();
    let (family, _) = winapps_parts(&norm)?;
    Some(family)
}

/// Split a lowercased WindowsApps path into (package family, relative path).
fn winapps_parts(lower: &str) -> Option<(String, String)> {
    let marker = "\\program files\\windowsapps\\";
    let at = lower.find(marker)?;
    let rest = &lower[at + marker.len()..];
    let (pkg, tail) = rest.split_once('\\')?;
    // Name_Version_Arch__PublisherId. Only the name and the publisher id are
    // stable across updates; the version and architecture change.
    let parts: Vec<&str> = pkg.split('_').collect();
    if parts.len() < 5 || parts[0].is_empty() || parts[4].is_empty() {
        return None;
    }
    Some((format!("{}_{}", parts[0], parts[4]), tail.to_string()))
}

fn winapps_key(lower: &str) -> Option<String> {
    let (family, tail) = winapps_parts(lower)?;
    Some(format!("winapps:{family}\\{tail}"))
}

/// Launch records remembered for apps that have been seen running.
///
/// The in-flight `session.json` only exists while a session is open; this file
/// keeps the last known way to start each app (real arguments, working
/// directory, packaged-app id) across restarts, so reopening a tracked app works
/// even after the session was finished or the app updated itself.
pub fn remembered_load() -> Vec<LaunchSpec> {
    read_json(&data_dir().join("known.json")).unwrap_or_default()
}

pub fn remembered_remember(spec: &LaunchSpec) {
    let mut all = remembered_load();
    all.retain(|s| !same_exe(&s.exe, &spec.exe));
    all.push(spec.clone());
    let _ = write_json(&data_dir().join("known.json"), &all);
}

pub fn remembered_lookup(exe: &str) -> Option<LaunchSpec> {
    remembered_load().into_iter().find(|s| same_exe(&s.exe, exe))
}
