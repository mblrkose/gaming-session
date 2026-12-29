# Gaming Session

![Gaming Session window](docs/screenshot.png)

Gaming Session closes the background apps you pick before you play, and brings them back afterwards without their windows popping up in your face.

Tray apps like Discord, ShareX, a clipboard manager or a couple of launchers sit in the background doing nothing useful while you game, and closing them by hand is a chore you have to undo by hand later. This does both ends of that job from one small window, a tray icon, or a single keyboard shortcut.

## What it does

- **Close apps** closes every app in your selected set and remembers how each one was started: its path, arguments, working directory, and - for Microsoft Store apps - its app identity. The record is written to disk before the first process is touched, so a crash or a power cut in the middle still leaves you able to restore everything.
- **Open apps** brings back only the selected apps that are closed. Ones that are still running are left alone. Restored apps start without showing their windows.
- **Close** and **Open** sit on every row, so you can close or reopen a single app without touching the rest of the set. Close is dimmed for things that cannot be closed from the desktop, like system services or apps running in another session. Open is dimmed for apps that are already running.
- **`Ctrl+Alt+G`** toggles the whole session from anywhere, including inside a fullscreen game.
- **Closing the window** hides it to the system tray instead of quitting. The tray menu has the same actions, and Quit is the only thing that exits.

The app starts itself as administrator, because closing elevated apps and services needs it. If another copy is already running, launching the exe again raises that one instead.

## How the list is organised

The main list is grouped by how likely an app is to matter to you, and colour-coded to match:

- **Blue - in the tray.** Running apps with an icon currently visible on the taskbar.
- **Green - startup programs, running.** Apps Windows launched at logon that are up right now.
- **White - other open apps.** Everything else that is running.
- **Amber - closed.** Startup programs that are not running, plus the apps you selected or that were closed earlier, ready to be opened again.

A small dot marks a tray icon; a square marks an app with a visible window. The **Sort** box in the corner switches the list between priority order, alphabetical, and running-first. The search box filters by name or path.

Startup programs come from the registry `Run` keys and the two Startup folders, so an app you closed earlier is still listed and can be opened again without waiting for the next reboot.

## What happens when an app is closed

Closing is a real close, not a suspend - the same thing that happens when you reboot. The app and everything it spawned (helper processes, backends, child renderers) is terminated, because killing only the parent leaves orphans holding memory.

Restoring starts the app again with the arguments it originally had, hidden. Two mechanisms keep it silent: the launch asks Windows for a hidden first window, and a watcher keeps hiding anything the app still shows for a few seconds after start. A few apps flash a splash screen nothing can suppress; raise **Hide windows for** in Settings if one is stubborn.

Store apps such as WhatsApp and Raycast cannot be started from their exe path, so they are activated through the shell by their app identity.

## Memory and CPU

The window is a plain egui/glow app, so while it is visible it holds the usual GPU and font resources for a desktop GUI. The moment it is hidden in the tray or minimised, the periodic process scan pauses, the working set is handed back to Windows and the process lowers its memory priority. In practice it drops from around 80 MB while open to roughly 15-25 MB of working set while hidden, and its CPU use falls to under one percent - the hidden window only wakes on a slow timer to notice if it was shown again.

While hidden, the app only wakes for the tray icon and the global hotkey.

## Settings

| Setting | What it does |
|---|---|
| Hotkey | Any `Ctrl`/`Alt`/`Shift`/`Win` combination with a letter, digit, `F1`-`F24` or a named key. |
| Reopen apps without showing their windows | The silent path. Turn off to have them open normally. |
| Give up waiting after | How long to wait for a closed app to exit before terminating it again. |
| Hide windows for | How long to keep hiding windows after a reopen. |

Everything the app remembers lives in `%APPDATA%\GamingSession\`: `config.json` for the selected set and settings, `session.json` for an in-flight session, and `known.json` for the launch records collected so far.

## Known limits

- **Windows only.** Built and tested on Windows 11. Windows 10 should work but has not been tested.
- **Some apps refuse to stay hidden.** Electron apps with custom launchers, and anything showing an update splash, may appear briefly.
- **Unsaved work is lost** when an app is closed, by design. Do not add an editor holding unsaved documents.
- **A few apps re-activate themselves.** If a restored app shows its window when you click its icon again, that is the app's own single-instance behaviour, not something this tool controls.

## Command line

The exe can be run headless for diagnostics:

```
gaming-session --list-startup          print the startup entries found
gaming-session --capture <exe>         show the launch record captured for a running app
gaming-session --do close|open <exe>   close or open one app without the window
gaming-session --screenshot <png>      render the window off-screen to a PNG
gaming-session --selftest <exe>        close and restore test against a real executable
```

## Building

Requires Rust (stable, GNU toolchain on Windows) and MinGW-w64 on PATH. The build notes in `CLAUDE.md` cover the exact setup, including the one gotcha: GCC has to live at a path without spaces.

```powershell
cargo build --release
cargo test
```

The release binary is a single exe of about 6 MB with no runtime to install beside it.
