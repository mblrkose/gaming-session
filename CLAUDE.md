# CLAUDE.md

This file provides guidance to Claude Code (claude.ai/code) when working with code in this repository.

## What this is

A Windows desktop app that closes a chosen set of background programs before a gaming session and relaunches them afterwards without showing windows. Single binary, no installer, no runtime to ship alongside it.

Two input paths: an egui window with a searchable list of running processes, and a tray icon plus a global hotkey (default `Ctrl+Alt+G`) for once the list is set up.

## Build and test

The project is pinned to the GNU toolchain via `rustup override`. MinGW-w64 must be on PATH, because `rustc` needs a linker and GCC rejects the space in this user's home directory:

```powershell
$env:Path = "C:\mingw64\bin;$env:USERPROFILE\.cargo\bin;$env:Path"
```

Then:

```powershell
cargo build --release      # ~5.8 MB exe in target\release\
cargo test                 # 33 unit tests, no GUI needed
cargo check                # fast feedback loop
```

The app must not carry a `requireAdministrator` manifest: `cargo test` then builds an elevated test harness and cargo fails with OS error 740. Elevation is done at runtime instead — see `main.rs`.

Diagnostics that run headless and exit before elevation (useful when the live desktop can't be clicked):
`--capture <exe>` (prints what the process scan sees for that exe), `--do close|open <exe>` (runs one close or reopen through the real session code), `--list-startup`, `--selftest <exe>`.

`C:\mingw64` is a copy of the WinLibs install, made deliberately because the original winget path contains a space in the user's home directory, which breaks `ld`. If Rust is ever reinstalled from scratch, the toolchain setup is: `winget install Rustlang.Rustup`, `winget install BrechtSanders.WinLibs.POSIX.UCRT`, copy `mingw64` to `C:\mingw64`, `rustup toolchain install stable-x86_64-pc-windows-gnu`, then `rustup override set stable-x86_64-pc-windows-gnu` in the repo.

### The self-test matters more than the unit tests

Unit tests only cover string parsing. The risky behaviour — capturing a real command line, killing a process tree, relaunching hidden — is verified by `--selftest`, which drives the real code path against a named executable:

```powershell
.\target\release\gaming-session.exe --selftest "C:\Program Files\WindowsApps\Raycast...\Raycast.exe"
```

It starts the app, captures its launch record, closes it, checks for orphaned children, restores it hidden, and confirms no window appeared. Run it against a real app after any change to `src/win/`. `tools\testapp\testapp.exe` is a minimal windowed program built with plain `rustc` for exactly this; rebuild it with `rustc tools/testapp/testapp.rs -o tools/testapp/testapp.exe` if needed.

### Screenshotting the window

This machine runs at 125% scaling, and a screenshot taken from a non-DPI-aware helper captures a crop of the top-left corner, not the window. It looks exactly like a layout bug — controls apparently off the edge, rows missing — so check the capture before "fixing" anything. Make the helper per-monitor DPI aware (call `SetProcessDpiAwareness(2)` **after** the P/Invoke type is loaded; loading it inside a `try`/`catch` around a `[Win32x]` call silently swallows the error). At this scale the 980×620 logical window is 1243×822 physical pixels.

## Architecture

`src/win/mod.rs` is the whole platform layer and the only file with `unsafe` Win32. Everything above it is ordinary Rust. If a change touches process handling, it belongs there, not in the UI.

Five modules, in dependency order:

- **`win/`** — process enumeration (`Toolhelp32`), command-line capture (`NtQueryInformationProcess` with `ProcessCommandLineInformation`), tree termination, `CreateProcessW` relaunch, window hiding via `EnumWindows`, single-instance mutex, tray-icon detection (`HKCU\Control Panel\NotifyIconSettings`, `IsPromoted`), packaged-app activation (`IApplicationActivationManager::ActivateApplication` with an AUMID), and self-elevation (`ShellExecuteExW` with the `runas` verb).
- **`model.rs`** — `LaunchSpec` (what is needed to restart one app, including optional `aumid`), `Config`, `ActiveSession`, and the long-term `known.json` memory. `same_exe` compares packaged apps by package family plus relative path, ignoring the version folder, so an app that updates in place still matches. All persistence is atomic: write to a `.tmp` then rename.
- **`startup.rs`** — the programs Windows launches at logon, from the two `Run` registry keys and the two Startup folders. Registry values are already command lines; `.lnk` files are resolved through COM `IShellLinkW` (`GetPath` with `SLGP_RAWPATH`, plus `GetArguments`). This exists because a startup app that has been closed is not running, so the process scan alone can never offer it — without this list it stays unreachable until the next reboot. Each entry carries a `tray` flag from the NotifyIconSettings check.
- **`session.rs`** — sequences a session. Captures and persists each spec **before** closing that app, so a crash mid-session cannot lose the restore list. On next launch `recover_if_needed` restores anything stranded. `open_selected` reopens only the selected apps that are not running, looking the spec up in the active session first, then `known.json`, then startup entries.
- **`app.rs` / `tray.rs` / `hotkey.rs`** — front end. Closing and relaunching run on worker threads and report results over a channel; the UI polls and never blocks. Closing the window hides to the tray; only Quit exits.

Ordering: one list rebuilt by `App::rebuild_list` with five priority groups (`Kind` in `src/app.rs`), shown in this order: **Tray** (running with a promoted tray icon, blue), **StartupRunning** (startup program running now, green), **Open** (other running apps, default colour), **StartupClosed** (startup program not running, amber), **Closed** (selected or remembered app not running, amber). Each row gets a coloured dot (tray icon) or square (has a window) and the panel draws a heading at each group boundary in Priority sort. The Sort box switches to Name (A-Z) or Running first. `rebuild_rows` still computes `background`/`others` for the classification hint, but the panel renders `rows`. A process counts as background only when it has no visible titled window. Rows show **Close** on every row, dimmed when the app is not running or cannot be closed (protected name or another session); **Open** is shown when the app is not running and dimmed when it is. The header's **Open apps** is enabled whenever any selected app is closed, even if others are open.

### Idle memory while hidden in the tray

The app trims its own working set when the window hides to the tray (forced or heavy closes). `win::trim_working_set()` calls `SetProcessWorkingSetSize(GetCurrentProcess(), usize::MAX, usize::MAX)` and `win::set_memory_priority_low()` lowers `ProcessMemoryPriority`. The periodic process scan is paused while `App::window_asleep` is true, and a hidden window is checked on a 1.5 s `logic()` heartbeat (`App::sleep_heartbeat`) only to notice whether it was shown again from outside. `win::main_window_visible()` is the source of truth for hidden state, because egui's `ViewportInfo::visible()` does not flip on a `ShowWindow(SW_HIDE)` hide and egui-winit never sets `ViewportInfo::visible` from occlusion on Windows. Raising a hidden instance from a second launch needs `runas` elevation (UIPI blocks an unelevated `ShowWindow` from showing an elevated window), and `focus_existing_instance` does a `ShowWindow(SW_HIDE)` then `ShowWindow(SW_SHOWNOACTIVATE)` pair because winit's own hide only clears its `WindowFlags::VISIBLE` bit and leaves `WS_VISIBLE` set on the window.

### Startup activity outside Run keys

`win::shortcut_targets()` walks desktop and Start Menu `.lnk` files so the `shortcut` flag on a row can mark a process as an app the user chose to install.

### Reopening apps whose window is genuinely hidden

For apps like MultiPath that keep a hidden window in the tray when started with `--autostart`, the captured args (`--autostart`) are what the app expects for a silent start. If a reopened app's window stays invisible or clicking its icon does nothing, the app's own single-instance logic is the cause and cannot be fixed from outside.

Some Windows behaviours that look like mistakes without context:

- **Packaged (Store) apps can't be relaunched with `CreateProcessW` reliably** — they go through `IApplicationActivationManager::ActivateApplication` using the AUMID captured from the running process (or derived from the package family for a non-running app). WhatsApp, Raycast and similar apps rely on this.
- **Self-elevation happens in `main.rs`, not the manifest.** A non-elevated launch claims the single-instance mutex briefly, spawns itself with `runas`, and exits. The elevated child retries the mutex because the parent may still hold it for a moment. If the user declines UAC the app runs unelevated rather than refusing to start.

`--list-startup` prints what the startup reader found, including which entries the process scan can currently see. Use it when the list looks wrong; the three sources fail independently and silently.

### Decisions that look odd unless you know why

- **Terminate, not graceful close.** `WM_CLOSE` can raise a "save changes?" dialog, and a dialog is the popup this app exists to prevent. Background tray apps have no unsaved state. There is deliberately no graceful option.
- **Hidden restore uses two mechanisms.** `SW_HIDE` in `STARTUPINFO` handles well-behaved apps; `hide_windows_for` runs a watcher thread for `hide_window_secs` after launch for apps that create their window late. Both are needed — apps like Raycast ignore the first.
- **Whole process tree is killed.** App-framework programs spawn helpers (Raycast runs a `node.exe` child). Killing only the parent orphans them. `with_descendants` collects the subtree but deliberately not ancestors: a shared runtime that an app merely uses is a parent, not a child.
- **No low-level keyboard hook.** `RegisterHotKey` instead. A hook sees every keystroke machine-wide and is a known anti-cheat trigger.
- **Working directory defaults to the executable's folder**, not the original process cwd. Reading the real cwd means walking another process's PEB, which fails on elevated apps for no practical gain.
- **egui 0.38 has an unusual API.** `eframe::App` implements `logic()` and `ui(&mut self, ui, frame)` — not the older `update(ctx, frame)`. Panels are `egui::Panel::top(id).show(ui, ..)`, not `TopBottomPanel`; side columns are `Panel::left(id).exact_size(w)` with a `CentralPanel` after them. Style changes go through `ctx.all_styles_mut`. Check the crate source before writing UI code against remembered APIs; this version differs substantially from older ones.
- **A scroll area's inner width is unbounded.** `ui.available_width()` inside `ScrollArea::show_rows` reports the whole virtual content width, not the visible column. Measure before opening the scroll area and pass the number in, or right-aligned buttons land off the side of the window.
- **Static text needs a wake-up, not just the result.** An idle egui window stops drawing frames. If a worker's result arrives after the frame that started it, nothing redraws and the UI shows stale state — a row can read "not running" seconds after the app was launched. Request a repaint while a scan is in flight.

### State on disk

`%APPDATA%\GamingSession\` holds `config.json` (app list and settings), `session.json` (in-flight session, deleted when it ends), and `known.json` (every launch spec ever captured, so an app can be reopened later even without an active session). Deleting `session.json` while a session is running strands the apps it describes; delete `config.json` instead to reset only preferences.

## Conventions

- Release profile is tuned for size and startup (`lto = "fat"`, `panic = "abort"`, `strip`). Adding a dependency has a real weight cost — the tree is six crates deep on purpose. Hand-roll small Win32 work rather than pulling a crate for it.
- Windows 10 and 11 are both targets. Avoid Win 11-only APIs.
- Keep prose comments explaining *why*; there are several non-obvious Windows behaviours here that look like mistakes without context.