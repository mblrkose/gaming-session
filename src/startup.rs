//! Programs that start with Windows.
//!
//! These are what the user means by "the apps that come back when you restart
//! the PC". They are read once at startup and pinned to the top of the list,
//! because a startup program that has been closed is no longer running — the
//! live process scan cannot see it, so without this list it would be
//! unreachable until the next reboot.
//!
//! Sources, all of them things Windows itself runs at logon:
//!
//! * `HKCU\Software\Microsoft\Windows\CurrentVersion\Run` — this user
//! * `HKLM\Software\Microsoft\Windows\CurrentVersion\Run` — all users
//! * the `WOW6432Node` mirror of both, where 32-bit installers write
//! * `.lnk` shortcuts in the per-user and machine Startup folders
//!
//! Registry values are already command lines. Shortcuts are resolved through
//! `IShellLinkW`, the same COM interface Explorer uses, so a target stored with
//! an environment variable or awkward quoting still comes back as a real path.
//!
//! Reading the list touches the registry, the filesystem and COM, so it belongs
//! on a worker thread like the process scan.

use std::path::{Path, PathBuf};

use windows::core::{PCWSTR, PWSTR};

/// One startup entry, with everything needed to launch it again.
#[derive(Debug, Clone)]
pub struct StartupApp {
    /// Friendly name: the registry value name, or the shortcut's file name.
    pub name: String,
    /// Executable the entry runs.
    pub exe: String,
    /// Arguments the entry passes, exactly as stored.
    pub args: String,
    /// Working directory the shortcut names, or empty for "the exe's folder".
    pub cwd: String,
    /// Where the entry came from, shown as a tooltip.
    pub source: String,
    /// The app is running right now.
    pub running: bool,
    /// A tray icon for this app is visible in the taskbar notification area.
    pub tray: bool,
}

/// Every program Windows would launch at logon.
///
/// Does real I/O (registry, filesystem, COM) and probes each entry with a
/// process lookup, so callers should run it off the UI thread.
pub fn list_startup_apps() -> Vec<StartupApp> {
    let mut apps = Vec::new();

    read_run_key(Hive::CurrentUser, &mut apps);
    read_run_key(Hive::LocalMachine, &mut apps);
    // 32-bit installers register here; Windows runs both on a 64-bit box.
    read_run_key(Hive::CurrentUserWow, &mut apps);
    read_run_key(Hive::LocalMachineWow, &mut apps);

    if let Some(appdata) = std::env::var_os("APPDATA") {
        let dir = PathBuf::from(appdata).join(r"Microsoft\Windows\Start Menu\Programs\Startup");
        read_shortcuts(&dir, "Startup folder (this user)", &mut apps);
    }
    if let Some(programdata) = std::env::var_os("PROGRAMDATA") {
        let dir = PathBuf::from(programdata).join(r"Microsoft\Windows\Start Menu\Programs\Startup");
        read_shortcuts(&dir, "Startup folder (all users)", &mut apps);
    }

    // Normalise before de-duplicating: one source can store an 8.3 path or a
    // forward slash while another stores the long path, and without this the
    // same program appears twice.
    for app in &mut apps {
        let resolved = resolve_exe(&app.exe);
        if !resolved.is_empty() {
            app.exe = resolved;
        }
    }

    // The same program can be listed twice — a Run key and a shortcut, say — and
    // to the person reading the list that is one app.
    apps.sort_by_key(|a| a.name.to_lowercase());
    let mut seen: Vec<String> = Vec::new();
    apps.retain(|a| {
        let key = a.exe.replace('/', "\\").to_lowercase();
        if seen.contains(&key) {
            false
        } else {
            seen.push(key);
            true
        }
    });

    // Deliberately left at `false`: the caller fills this in from the process
    // scan it already has. Probing each entry here would mean one full process
    // enumeration per startup program, which is the kind of thing that made the
    // earlier version stutter.
    apps
}

/// Expand `%VAR%` and resolve an 8.3 path for a single executable.
///
/// Returns the trimmed path unchanged when it holds no variables or the file
/// does not exist, so a broken entry is still visible in the list rather than
/// silently dropped.
fn resolve_exe(exe: &str) -> String {
    let expanded = expand_env(exe);
    let normal = crate::win::normalize_exe_path(&expanded);
    let trimmed = normal.trim().trim_matches('"').to_string();
    trimmed
}

/// Expand `%VAR%` references in a string with `ExpandEnvironmentStringsW`.
fn expand_env(text: &str) -> String {
    if !text.contains('%') {
        return text.to_string();
    }
    use windows::Win32::System::Environment::ExpandEnvironmentStringsW;
    use windows::core::PCWSTR;

    let wide = wide(text);
    // First call returns the required length including the NUL.
    let needed = unsafe { ExpandEnvironmentStringsW(PCWSTR(wide.as_ptr()), None) };
    if needed == 0 {
        return text.to_string();
    }
    let mut buf = vec![0u16; needed as usize];
    let written = unsafe { ExpandEnvironmentStringsW(PCWSTR(wide.as_ptr()), Some(&mut buf)) };
    if written == 0 || written > buf.len() as u32 {
        return text.to_string();
    }
    string_from(&buf)
}

#[derive(Clone, Copy)]
enum Hive {
    CurrentUser,
    LocalMachine,
    CurrentUserWow,
    LocalMachineWow,
}

impl Hive {
    fn label(self) -> &'static str {
        match self {
            Hive::CurrentUser => "this user",
            Hive::LocalMachine => "all users",
            Hive::CurrentUserWow => "this user (32-bit)",
            Hive::LocalMachineWow => "all users (32-bit)",
        }
    }

    fn root(self) -> windows::Win32::System::Registry::HKEY {
        use windows::Win32::System::Registry::{HKEY_CURRENT_USER, HKEY_LOCAL_MACHINE};
        match self {
            Hive::CurrentUser | Hive::CurrentUserWow => HKEY_CURRENT_USER,
            Hive::LocalMachine | Hive::LocalMachineWow => HKEY_LOCAL_MACHINE,
        }
    }

    fn subkey(self) -> &'static str {
        match self {
            Hive::CurrentUser | Hive::LocalMachine => {
                r"Software\Microsoft\Windows\CurrentVersion\Run"
            }
            Hive::CurrentUserWow | Hive::LocalMachineWow => {
                r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Run"
            }
        }
    }
}

/// Read one `Run` key and append what it holds.
fn read_run_key(hive: Hive, out: &mut Vec<StartupApp>) {
    use windows::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
    use windows::Win32::System::Registry::{
        HKEY, KEY_READ, REG_EXPAND_SZ, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegEnumValueW,
        RegOpenKeyExW, RegQueryValueExW,
    };

    let hkey: HKEY = hive.root();

    unsafe {
        let mut key = HKEY::default();
        let subkey = wide(hive.subkey());
        if RegOpenKeyExW(hkey, PCWSTR(subkey.as_ptr()), None, KEY_READ, &mut key) != ERROR_SUCCESS {
            return;
        }

        let mut index = 0u32;
        loop {
            // The name buffer's capacity is given in characters, not bytes.
            let mut name_buf = vec![0u16; 512];
            let mut name_len = name_buf.len() as u32;
            let mut value_type = REG_VALUE_TYPE::default();
            let mut data_len = 0u32;

            let status = RegEnumValueW(
                key,
                index,
                Some(PWSTR(name_buf.as_mut_ptr())),
                &mut name_len,
                None,
                // REG_VALUE_TYPE is repr(transparent) over u32, so this pointer
                // is the same address the API expects.
                Some(&mut value_type.0 as *mut u32),
                None,
                Some(&mut data_len),
            );
            // ERROR_MORE_DATA is the documented "buffer too small" signal for a
            // name we only need the type and length of.
            if status != ERROR_SUCCESS && status != ERROR_MORE_DATA {
                break;
            }
            index += 1;

            // Only the two string types hold command lines; the rest are numbers
            // or blobs that no launcher can use.
            if value_type != REG_SZ && value_type != REG_EXPAND_SZ {
                continue;
            }

            // One spare unit so the terminating NUL always fits.
            let mut data = vec![0u16; data_len as usize / 2 + 2];
            let mut real_len = data_len;
            if RegQueryValueExW(
                key,
                PCWSTR(name_buf.as_ptr()),
                None,
                None,
                Some(data.as_mut_ptr() as *mut u8),
                Some(&mut real_len),
            ) != ERROR_SUCCESS
            {
                continue;
            }

            let mut command = string_from(&data);
            // REG_EXPAND_SZ stores a template such as `%LOCALAPPDATA%\App\app.exe`.
            // Run values that use it are common; left unexpanded the app can
            // never be found or launched.
            if value_type == REG_EXPAND_SZ {
                command = expand_env(&command);
            }
            if command.is_empty() {
                continue;
            }

            if let Some((exe, args)) = split_command(&command) {
                out.push(StartupApp {
                    name: string_from(&name_buf[..name_len as usize]),
                    exe,
                    args,
                    cwd: String::new(),
                    source: format!("Registry Run ({})", hive.label()),
                    running: false,
                    tray: false,
                });
            }
        }
        let _ = RegCloseKey(key);
    }
}

/// Walk a Startup folder and resolve every shortcut in it.
fn read_shortcuts(dir: &Path, source: &str, out: &mut Vec<StartupApp>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        // A missing Startup folder is normal, not an error worth reporting.
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        let is_shortcut = path
            .extension()
            .map(|e| e.eq_ignore_ascii_case("lnk"))
            .unwrap_or(false);
        if !is_shortcut {
            continue;
        }
        let Some(link) = resolve_shortcut(&path) else {
            continue;
        };
        out.push(StartupApp {
            name: path
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| "Startup shortcut".into()),
            exe: link.exe,
            args: link.args,
            cwd: link.cwd,
            source: source.to_string(),
            running: false,
            tray: false,
        });
    }
}

struct ResolvedLink {
    exe: String,
    args: String,
    cwd: String,
}

/// Ask the shell what a `.lnk` points at.
///
/// COM is per thread, so this initialises and uninitialises around the work.
/// `RPC_E_CHANGED_MODE` means the thread already lives in a different apartment,
/// which is harmless — the existing apartment still serves the call.
fn resolve_shortcut(path: &Path) -> Option<ResolvedLink> {
    use windows::Win32::System::Com::{
        CLSCTX_INPROC_SERVER, COINIT_APARTMENTTHREADED, CoCreateInstance, CoInitializeEx,
        CoUninitialize, IPersistFile, STGM_READ,
    };
    use windows::Win32::UI::Shell::{IShellLinkW, SLGP_RAWPATH, ShellLink};
    use windows::core::{HSTRING, IUnknown, Interface};

    unsafe {
        let hr = CoInitializeEx(None, COINIT_APARTMENTTHREADED);
        let we_initialised = hr.is_ok();

        let result = (|| -> windows::core::Result<ResolvedLink> {
            let link: IShellLinkW =
                CoCreateInstance(&ShellLink, None::<&IUnknown>, CLSCTX_INPROC_SERVER)?;
            let file: IPersistFile = link.cast()?;
            file.Load(&HSTRING::from(path.as_os_str()), STGM_READ)?;

            // SLGP_RAWPATH: give back the stored path, not a resolved one, so the
            // exe we relaunch is the one the shortcut actually names.
            let mut path_buf = [0u16; 1024];
            link.GetPath(&mut path_buf, std::ptr::null_mut(), SLGP_RAWPATH.0 as u32)?;
            let exe = string_from(&path_buf);

            let mut arg_buf = [0u16; 1024];
            let args = if link.GetArguments(&mut arg_buf).is_ok() {
                string_from(&arg_buf)
            } else {
                String::new()
            };

            let mut cwd_buf = [0u16; 1024];
            let cwd = if link.GetWorkingDirectory(&mut cwd_buf).is_ok() {
                string_from(&cwd_buf)
            } else {
                String::new()
            };

            Ok(ResolvedLink { exe, args, cwd })
        })();

        if we_initialised {
            CoUninitialize();
        }

        let link = result.ok()?;
        // A shortcut pointing at something that is no longer installed is not
        // something this app can offer to open.
        if link.exe.is_empty() || !Path::new(&link.exe).exists() {
            return None;
        }
        Some(link)
    }
}

/// Split a command line into the executable and the arguments after it.
///
/// `Run` values come in four shapes and all of them appear in the wild: quoted
/// path with arguments, quoted path alone, bare path alone, and bare path with
/// arguments. For the bare forms, everything up to and including the first
/// `.exe` is the executable — a path cannot contain `.exe` in the middle and
/// still be a path — which is what makes the spaced-path case tractable.
pub fn split_command(command: &str) -> Option<(String, String)> {
    let trimmed = command.trim();
    if trimmed.is_empty() {
        return None;
    }

    if let Some(rest) = trimmed.strip_prefix('"') {
        let (exe, tail) = match rest.find('"') {
            Some(i) => (&rest[..i], &rest[i + 1..]),
            None => (rest, ""),
        };
        let exe = exe.trim();
        if exe.is_empty() {
            return None;
        }
        return Some((exe.to_string(), tail.trim().to_string()));
    }

    // ASCII-only lowering keeps byte offsets identical to `trimmed`; full
    // Unicode lowercase can change the length (e.g. 'İ' → "i̇") and slicing
    // with the shifted index would panic on a path that contains one.
    let lower = trimmed.to_ascii_lowercase();
    if let Some(i) = lower.find(".exe") {
        let end = i + 4;
        let candidate = trimmed[..end].trim();
        // A folder can itself be named `something.exe`, in which case the first
        // `.exe` is not the executable. When the first candidate does not exist
        // but a later `.exe` does, take the later one. If neither exists (a
        // missing program, or a unit test with made-up paths) keep the first.
        let chosen = if Path::new(candidate).exists() {
            candidate
        } else {
            let mut pick = candidate;
            let mut search = end;
            while let Some(rel) = lower[search..].find(".exe") {
                let next_end = search + rel + 4;
                let next = trimmed[..next_end].trim();
                if Path::new(next).exists() {
                    pick = next;
                    break;
                }
                search = next_end;
            }
            pick
        };
        let end = chosen.len();
        return Some((
            chosen.to_string(),
            trimmed[end..].trim().to_string(),
        ));
    }

    Some((trimmed.to_string(), String::new()))
}

/// A NUL-terminated UTF-16 buffer as a trimmed `String`.
fn string_from(units: &[u16]) -> String {
    let end = units.iter().position(|c| *c == 0).unwrap_or(units.len());
    String::from_utf16_lossy(&units[..end]).trim().to_string()
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn splits_quoted_command_with_arguments() {
        let (exe, args) = split_command(r#""C:\Program Files\App\app.exe" --tray -x"#).unwrap();
        assert_eq!(exe, r"C:\Program Files\App\app.exe");
        assert_eq!(args, "--tray -x");
    }

    #[test]
    fn splits_quoted_command_without_arguments() {
        let (exe, args) = split_command(r#""C:\Program Files\App\app.exe""#).unwrap();
        assert_eq!(exe, r"C:\Program Files\App\app.exe");
        assert_eq!(args, "");
    }

    #[test]
    fn splits_bare_path_only() {
        let (exe, args) = split_command(r"C:\Tools\thing.exe").unwrap();
        assert_eq!(exe, r"C:\Tools\thing.exe");
        assert_eq!(args, "");
    }

    #[test]
    fn splits_bare_path_containing_spaces() {
        let (exe, args) = split_command(r"C:\Program Files\My App\thing.exe -silent").unwrap();
        assert_eq!(exe, r"C:\Program Files\My App\thing.exe");
        assert_eq!(args, "-silent");
    }

    #[test]
    fn splits_bare_path_with_slash_flag() {
        let (exe, args) = split_command(r"C:\Tools\thing.exe /background").unwrap();
        assert_eq!(exe, r"C:\Tools\thing.exe");
        assert_eq!(args, "/background");
    }

    #[test]
    fn keeps_an_uppercase_exe_suffix() {
        let (exe, args) = split_command(r"C:\Tools\THING.EXE /q").unwrap();
        assert_eq!(exe, r"C:\Tools\THING.EXE");
        assert_eq!(args, "/q");
    }

    #[test]
    fn rejects_an_empty_command() {
        assert!(split_command("").is_none());
        assert!(split_command("   ").is_none());
    }

    #[test]
    fn reads_a_nul_terminated_buffer() {
        let mut buf = [0u16; 16];
        for (i, c) in "Spotify".encode_utf16().enumerate() {
            buf[i] = c;
        }
        assert_eq!(string_from(&buf), "Spotify");
    }

    #[test]
    fn ignores_units_after_the_first_nul() {
        let mut buf = [0u16; 8];
        for (i, c) in "ab".encode_utf16().enumerate() {
            buf[i] = c;
        }
        buf[3] = b'z' as u16;
        assert_eq!(string_from(&buf), "ab");
    }

    #[test]
    fn trims_a_padded_buffer() {
        let mut buf = [0u16; 8];
        buf[0] = b' ' as u16;
        for (i, c) in "Hi".encode_utf16().enumerate() {
            buf[i + 1] = c;
        }
        assert_eq!(string_from(&buf), "Hi");
    }

    #[test]
    fn expands_percent_variables_in_a_path() {
        // %WINDIR% is always set on Windows; the expanded string must contain
        // the full Windows directory rather than the literal placeholder.
        let expanded = expand_env(r"%WINDIR%\System32\notepad.exe");
        assert!(!expanded.contains('%'), "left unexpanded: {expanded}");
        assert!(expanded.to_lowercase().ends_with(r"\system32\notepad.exe"));

        // Text without a placeholder is returned untouched.
        assert_eq!(expand_env(r"C:\Tools\app.exe"), r"C:\Tools\app.exe");
    }

    #[test]
    fn split_falls_back_when_a_folder_is_named_dot_exe() {
        // Neither made-up path exists, so the parser keeps the first `.exe` as
        // the boundary — the documented fallback.
        let (exe, _) = split_command(r"C:\Program Files\Tool.exe\bin\tool.exe --x").unwrap();
        assert_eq!(exe, r"C:\Program Files\Tool.exe");
    }
}
