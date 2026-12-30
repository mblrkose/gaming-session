//! The egui front end: pick apps, then close or reopen them in one press.
//!
//! Nothing slow runs on the UI thread. The process scan, closing and reopening all
//! run on worker threads and report through channels the UI drains each frame.
//! That is deliberate: an earlier version scanned processes and polled handles
//! inline, which made the window stutter whenever it refreshed.

use std::sync::mpsc::{Receiver, Sender, TryRecvError, channel};

use eframe::egui;

use crate::hotkey;
use crate::model::{Config, LaunchSpec, TrackedApp, exe_key, same_exe};
use crate::session::{self, StartReport};
use crate::startup::{self, StartupApp};
use crate::tray::{self, TrayEvent};
use crate::win::{self, ProcInfo};

/// One app offered in the picker.
#[derive(Clone)]
struct Row {
    exe: String,
    display: String,
    /// Launch arguments, when the source knows them. Startup entries do; a live
    /// process's arguments are captured at close time instead.
    args: String,
    /// Working directory for the entry; empty means "the exe's own folder".
    cwd: String,
    /// Where the row came from, shown on hover.
    source: String,
    /// Currently running.
    running: bool,
    /// Running in this user's session and safe to terminate. Close is shown
    /// dimmed when this is false (a system service or another session's app).
    closable: bool,
    /// An icon for this app is shown in the system tray.
    tray: bool,
    /// Owns a visible titled window right now (and is not just a tray app).
    has_window: bool,
    /// A desktop or Start-menu shortcut points at this executable.
    shortcut: bool,
    /// Which priority group the row is shown in.
    kind: Kind,
    /// Canonical identity (`model::exe_key`) of `exe`, precomputed so the
    /// per-frame membership checks are plain string comparisons.
    key: String,
}

/// Which part of the priority order a row belongs to. The order of the
/// variants is the display order: tray icons on the taskbar first, then
/// startup programs, then other open apps, then everything closed.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Debug)]
enum Kind {
    /// Running with a promoted tray icon: the ones the user can click right now.
    Tray,
    /// A startup program that is running.
    StartupRunning,
    /// Any other running app.
    Open,
    /// A startup program that is not running.
    StartupClosed,
    /// A known app (selected or remembered) that is not running.
    Closed,
}

impl Kind {
    fn color(self, visuals: &egui::Visuals) -> egui::Color32 {
        let dark = visuals.dark_mode;
        match self {
            Kind::Tray => {
                if dark { egui::Color32::from_rgb(120, 185, 255) } else { egui::Color32::from_rgb(20, 100, 200) }
            }
            Kind::StartupRunning => {
                if dark { egui::Color32::from_rgb(140, 215, 160) } else { egui::Color32::from_rgb(20, 130, 60) }
            }
            Kind::Open => visuals.text_color(),
            Kind::StartupClosed => {
                if dark { egui::Color32::from_rgb(225, 180, 110) } else { egui::Color32::from_rgb(160, 100, 10) }
            }
            Kind::Closed => {
                if dark { egui::Color32::from_rgb(200, 160, 120) } else { egui::Color32::from_rgb(130, 85, 30) }
            }
        }
    }

    fn dot(self, visuals: &egui::Visuals) -> egui::Color32 {
        let c = self.color(visuals);
        if matches!(self, Kind::StartupClosed | Kind::Closed) {
            c.gamma_multiply(0.75)
        } else {
            c
        }
    }

    fn hover(self) -> &'static str {
        match self {
            Kind::Tray => "Shown in the system tray right now",
            Kind::StartupRunning => "Startup program, running now",
            Kind::Open => "Running now",
            Kind::StartupClosed => "Startup program, not running",
            Kind::Closed => "Not running — press Open to start it",
        }
    }
}

/// The formatted parts of one row that stay the same between scans: the
/// lowercase name and path for searching, and the hover text. Recomputing
/// these on every frame (every keystroke in the search box) was wasted work;
/// and the per-frame clone is gone too — rows are borrowed, not copied.
#[derive(Clone)]
struct RowText {
    display_lower: String,
    exe_lower: String,
    hover: String,
}

impl RowText {
    fn of(row: &Row) -> Self {
        Self {
            display_lower: row.display.to_lowercase(),
            exe_lower: row.exe.to_lowercase(),
            hover: if row.source.is_empty() {
                row.exe.clone()
            } else {
                format!("{}\n{}", row.exe, row.source)
            },
        }
    }
}

impl Row {
    /// A startup entry can be launched straight away using its stored
    /// arguments, which is the whole point of listing it even when it is not
    /// running.
    fn to_spec(&self, hidden: bool) -> LaunchSpec {
        let cwd = if self.cwd.is_empty() {
            std::path::Path::new(&self.exe)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            self.cwd.clone()
        };
        LaunchSpec {
            exe: self.exe.clone(),
            args: self.args.clone(),
            cwd,
            hidden,
            aumid: None,
        }
    }
}

/// Results of a background job, delivered back to the UI thread.
enum Job {
    Started(StartReport),
    Ended(Vec<String>),
    /// A single-app operation finished; the string is the status line to show.
    Done(String),
    /// The startup list finished being read: the entries plus the executables
    /// that have a desktop/Start-menu shortcut (a cheap "app I chose" signal).
    Startup {
        apps: Vec<StartupApp>,
        shortcuts: Vec<String>,
    },
}

/// How the main list is ordered: priority first (the default) or by name.
#[derive(Clone, Copy, PartialEq, Eq)]
enum SortMode {
    /// Tray icons first, then windows, shortcuts, utilities, everything else.
    Priority,
    /// A–Z by display name.
    Name,
    /// Running apps at the top, closed known apps below.
    RunningFirst,
}

impl SortMode {
    fn label(self) -> &'static str {
        match self {
            SortMode::Priority => "Priority (tray, windows, startup, rest)",
            SortMode::Name => "Name (A to Z)",
            SortMode::RunningFirst => "Running first",
        }
    }
}

/// Startup: how long to keep nudging the window onto screen before giving up.
const STARTUP_WINDOW_HELP: std::time::Duration = std::time::Duration::from_secs(4);

/// One process scan's result: the live processes plus the executables that
/// currently show a promoted tray icon. Reading the tray list touches the
/// registry, so it happens on the scan worker, never on the UI thread.
struct Scan {
    procs: Vec<ProcInfo>,
    tray_exes: Vec<String>,
}

mod demo;
use demo::demo_config;

#[derive(Clone, Copy, PartialEq, Eq)]
enum Mode {
    Normal,
    /// `--screenshot`: fixed contents, no tray icon, no hotkey.
    Demo,
}

pub struct App {
    config: Config,
    procs: Vec<ProcInfo>,
    /// Executables with a visible (promoted) tray icon right now.
    tray_exes: Vec<String>,
    /// `.lnk` shortcuts pointing at the same executable, keyed by the
    /// lowercased exe path. A desktop shortcut is the closest cheap signal we
    /// have of "an app I use on purpose" (Chrome, WhatsApp) as opposed to a
    /// helper that happens to be running.
    shortcut_exes: Vec<String>,

    /// Programs that start with Windows. Always shown at the top: they are the
    /// ones a person means by "my apps", and a closed startup program is not
    /// running, so the process scan alone could never offer it.
    startup: Vec<StartupApp>,
    startup_loaded: bool,

    /// Background apps pulled out of `procs`, shown first because they are the
    /// ones this app is really for.
    background: Vec<Row>,
    /// Everything else, shown under a heading so it stays available.
    others: Vec<Row>,
    /// The whole list the main column shows in one place, already ordered by
    /// the chosen sort. Rebuilt whenever the scan, the startup list or the
    /// sort changes.
    rows: Vec<Row>,
    /// Per-row search text, same order as `rows`.
    row_texts: Vec<RowText>,

    search: String,
    /// Which list the main column shows: what is running now, or every known
    /// app including the ones that are closed.
    sort_mode: SortMode,
    status: String,
    detail: Vec<String>,
    /// Which operation is in flight, if any.
    busy: Option<String>,
    session_active: bool,

    /// True while the window is minimised or hidden in the tray. The periodic
    /// process scan is paused then, because nothing is on screen to show it
    /// and the scan is what keeps the app from settling to a few MB of RAM.
    /// The working set is also trimmed and the memory priority lowered; both
    /// are undone the moment the window shows again.
    window_asleep: bool,
    /// A working-set trim is owed once the window is actually off screen.
    trim_pending: bool,

    job_rx: Option<Receiver<Job>>,
    job_tx: Sender<Job>,
    scan_rx: Option<Receiver<Scan>>,
    scan_running: bool,
    /// A rescan was asked for while one was already in flight; run it again
    /// the moment the current one lands so a click refreshes the list at once.
    rescan_queued: bool,
    last_scan: std::time::Instant,
    scan_generation: u64,

    tray_rx: Option<Receiver<TrayEvent>>,
    hotkey: Option<hotkey::Hotkey>,
    hotkey_error: Option<String>,
    /// The hotkey text the running hotkey thread was registered with, so
    /// losing focus in the field without editing anything is not re-applied.
    applied_hotkey: String,
    show_settings: bool,

    started: std::time::Instant,
    window_helped: bool,
    /// Set when the user picked Quit. The close request from the header X is
    /// cancelled and hides to the tray; this one must actually exit.
    exiting: bool,
}

impl App {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        Self::build(cc, Mode::Normal)
    }

    /// A fixed, made-up list for `--screenshot`: no tray icon, no hotkey, and
    /// none of this machine's real programs.
    pub fn demo(cc: &eframe::CreationContext<'_>) -> Self {
        Self::build(cc, Mode::Demo)
    }

    fn build(cc: &eframe::CreationContext<'_>, mode: Mode) -> Self {
        let ctx = cc.egui_ctx.clone();
        ctx.all_styles_mut(|style| {
            style.spacing.item_spacing = egui::vec2(8.0, 6.0);
        });
        let demo = matches!(mode, Mode::Demo);

        let config = if demo { demo_config() } else { Config::load() };
        let session_active = !demo && crate::model::ActiveSession::load().is_some();
        if !demo {
            tray::set_session_active(session_active);
        }

        let (job_tx, job_rx) = channel();
        let hotkey = if demo {
            None
        } else {
            hotkey::spawn(config.settings.hotkey.clone(), ctx.clone())
        };
        let hotkey_error = if demo {
            None
        } else if hotkey.is_none() {
            Some(format!(
                "Could not register {} (another app may hold it)",
                config.settings.hotkey
            ))
        } else {
            None
        };

        let mut app = Self {
            applied_hotkey: config.settings.hotkey.clone(),
            config,
            procs: Vec::new(),
            tray_exes: Vec::new(),
            startup: Vec::new(),
            startup_loaded: false,
            background: Vec::new(),
            others: Vec::new(),
            rows: Vec::new(),
            row_texts: Vec::new(),
            shortcut_exes: Vec::new(),
            search: String::new(),
            sort_mode: SortMode::Priority,
            status: "Pick apps with +, then choose Close apps or Open apps.".into(),
            detail: Vec::new(),
            busy: None,
            session_active,
            job_rx: Some(job_rx),
            job_tx,
            scan_rx: None,
            scan_running: false,
            rescan_queued: false,
            last_scan: std::time::Instant::now() - std::time::Duration::from_secs(60),
            scan_generation: 0,
            tray_rx: if demo { None } else { tray::spawn(ctx.clone()) },
            hotkey,
            hotkey_error,
            show_settings: false,
            started: std::time::Instant::now(),
            window_helped: false,
            exiting: false,
            window_asleep: false,
            trim_pending: false,
        };
        if demo {
            app.fill_demo();
        } else {
            app.start_scan();
            app.start_startup_scan();
        }
        app
    }

    /// Made-up but realistic contents for the README screenshot.
    fn fill_demo(&mut self) {
        self.startup = demo::startup_apps();
        self.startup_loaded = true;
        self.tray_exes = demo::tray_exes();
        self.shortcut_exes = demo::shortcut_exes();
        self.procs = demo::procs();
        self.rebuild_rows();
    }

    /// Read the startup programs once, on a worker.
    ///
    /// This is slower than it looks — it opens the registry, walks two folders
    /// and spins up COM for each shortcut — so it must not happen on the UI
    /// thread, and it only needs doing once per run.
    fn start_startup_scan(&mut self) {
        let tx = self.job_tx.clone();
        std::thread::spawn(move || {
            let apps = startup::list_startup_apps();
            let shortcuts = win::shortcut_targets();
            let _ = tx.send(Job::Startup { apps, shortcuts });
        });
    }

    /// Ask a worker to scan processes. Never blocks the caller.
    ///
    /// If a scan is already in flight the request is remembered rather than
    /// dropped: the in-flight scan may have started before the app was closed
    /// or opened, and dropping the request left the list showing the state from
    /// before the click until the next periodic scan.
    fn start_scan(&mut self) {
        if self.scan_running {
            self.rescan_queued = true;
            return;
        }
        self.scan_running = true;
        self.last_scan = std::time::Instant::now();
        self.scan_generation += 1;

        let (tx, rx) = channel();
        self.scan_rx = Some(rx);
        // A fresh thread per scan is cheap (it ends with the scan); the scan
        // itself walks every process once and then sleeps until the next.
        // Nothing is kept alive between scans, which is why the idle footprint
        // is just the window, not a background poller.
        std::thread::Builder::new()
            .name("scan".into())
            .spawn(move || {
                let scan = Scan {
                    procs: win::list_processes(),
                    tray_exes: win::tray_icon_apps(),
                };
                let _ = tx.send(scan);
            })
            .ok();
    }

    fn drain_scan(&mut self) {
        let Some(rx) = self.scan_rx.take() else {
            return;
        };
        match rx.try_recv() {
            Ok(scan) => {
                self.procs = scan.procs;
                self.tray_exes = scan.tray_exes;
                self.scan_running = false;
                self.rebuild_rows();
                if self.rescan_queued {
                    self.rescan_queued = false;
                    self.start_scan();
                }
            }
            Err(TryRecvError::Empty) => self.scan_rx = Some(rx),
            Err(TryRecvError::Disconnected) => self.scan_running = false,
        }
    }

    /// Split the process list into background apps and everything else.
    fn rebuild_rows(&mut self) {
        let me = win::current_exe().to_string_lossy().into_owned();
        let mut background = Vec::new();
        let mut others = Vec::new();
        let tray = &self.tray_exes;

        for p in &self.procs {
            let exe = p.exe_str();
            // Never offer to close ourselves: that would leave nothing able to
            // bring the apps back.
            if same_exe(&exe, &me) {
                continue;
            }
            let display = p
                .exe
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.name.clone());
            let has_tray_icon = tray.iter().any(|t| same_exe(t, &exe));
            let key = exe_key(&exe);
            let row = Row {
                exe: exe.clone(),
                display,
                args: String::new(),
                cwd: String::new(),
                source: "running now".into(),
                running: true,
                closable: p.closable,
                tray: has_tray_icon,
                has_window: p.has_window && !has_tray_icon,
                shortcut: demo::has_shortcut(&self.shortcut_exes, &exe),
                kind: if has_tray_icon { Kind::Tray } else { Kind::Open },
                key,
            };
            // A tray app is the kind this tool exists for, whatever its name.
            // A named "background" app that currently shows a window (Firefox,
            // Zen, a browser with a tab open) is a foreground app to the user
            // and belongs under "Everything else", not "Background apps".
            if has_tray_icon || (win::is_background_app(&exe) && !p.has_window) {
                background.push(row);
            } else {
                others.push(row);
            }
        }

        // Startup entries get their running flag from the scan we already have,
        // rather than one process lookup per entry.
        let procs: Vec<String> = self.procs.iter().map(|p| p.exe_str()).collect();
        for app in &mut self.startup {
            app.running = procs.iter().any(|p| same_exe(p, &app.exe));
            app.tray = tray.iter().any(|t| same_exe(t, &app.exe));
        }

        // Priority order: the things a person actually sees and cares about
        // first. Tray icons (visible on the taskbar) top it, then apps with a
        // visible window, then things the user clearly chose to install (a
        // desktop/Start shortcut), then known background utilities. Names
        // break ties so the list is stable.
        let rank = |r: &Row| -> (u8, String) {
            let group = if r.tray {
                0
            } else if r.has_window {
                1
            } else if r.shortcut {
                2
            } else if win::is_background_app(&r.exe) {
                3
            } else {
                4
            };
            (group, r.display.to_lowercase())
        };
        background.sort_by_key(rank);
        others.sort_by_key(rank);

        self.background = background;
        self.others = others;
        self.rebuild_list();
    }

    /// Build the single ordered list the main column displays: every running
    /// app, every startup program (running or not) and every known app that is
    /// closed. Each row is tagged with its [`Kind`] so the UI can colour it and
    /// so the user can sort by priority, name, or running-first.
    fn rebuild_list(&mut self) {
        // Every identity check below compares precomputed keys; running
        // `same_exe` (which lowercases and allocates) hundreds of times here
        // and then again in every frame was a measurable slice of frame time.
        let tray_keys: Vec<String> = self.tray_exes.iter().map(|t| exe_key(t)).collect();
        let me_key = exe_key(&win::current_exe().to_string_lossy());
        let tracked: Vec<(String, String, String)> = self
            .config
            .tracked
            .iter()
            .filter(|a| a.enabled)
            .map(|a| (a.exe.clone(), a.display.clone(), exe_key(&a.exe)))
            .collect();
        let startup_keys: Vec<String> = self.startup.iter().map(|a| exe_key(&a.exe)).collect();
        let shortcut_keys: Vec<String> = self.shortcut_exes.iter().map(|s| exe_key(s)).collect();
        let remembered: Vec<LaunchSpec> = crate::model::remembered_load();

        let mut rows: Vec<Row> = Vec::new();
        let mut seen: Vec<String> = Vec::new();
        let push = |row: Row, seen: &mut Vec<String>, rows: &mut Vec<Row>| {
            if row.running && seen.contains(&row.key) {
                return;
            }
            if row.running {
                seen.push(row.key.clone());
            }
            rows.push(row);
        };

        // Running processes first: they become Tray / Open, or Startup for the
        // startup entries handled below.
        for p in &self.procs {
            let exe = p.exe_str();
            let key = exe_key(&exe);
            if key == me_key {
                continue;
            }
            let display = p
                .exe
                .file_stem()
                .map(|s| s.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.name.clone());
            let has_tray_icon = tray_keys.contains(&key);
            let is_startup = startup_keys.contains(&key);
            let kind = if has_tray_icon {
                Kind::Tray
            } else if is_startup {
                Kind::StartupRunning
            } else {
                Kind::Open
            };
            let shortcut = shortcut_keys.contains(&key);
            push(
                Row {
                    exe,
                    display,
                    args: String::new(),
                    cwd: String::new(),
                    source: if is_startup { "Startup program".into() } else { "running now".into() },
                    running: true,
                    closable: p.closable,
                    tray: has_tray_icon,
                    has_window: p.has_window && !has_tray_icon,
                    shortcut,
                    kind,
                    key,
                },
                &mut seen,
                &mut rows,
            );
        }

        // Startup programs that are not running (or that were shadowed above).
        for (a, key) in self.startup.iter().zip(startup_keys.iter()) {
            let running_row = seen.contains(key);
            if a.running && running_row {
                continue;
            }
            let closable = self
                .procs
                .iter()
                .any(|p| p.closable && exe_key(&p.exe_str()) == *key);
            rows.push(Row {
                exe: a.exe.clone(),
                display: a.name.clone(),
                args: a.args.clone(),
                cwd: a.cwd.clone(),
                source: a.source.clone(),
                running: a.running && running_row,
                closable,
                tray: a.tray,
                has_window: false,
                shortcut: shortcut_keys.contains(key),
                kind: if a.tray && running_row {
                    Kind::Tray
                } else if a.running && running_row {
                    Kind::StartupRunning
                } else {
                    Kind::StartupClosed
                },
                key: key.clone(),
            });
        }

        // Selected apps and remembered apps that are not running.
        let mut closed_candidates: Vec<(String, String, String)> = tracked.clone();
        for spec in &remembered {
            let key = exe_key(&spec.exe);
            if !closed_candidates.iter().any(|(_, _, k)| *k == key) {
                closed_candidates.push((spec.exe.clone(), session::short_name(&spec.exe), key));
            }
        }
        for (exe, display, key) in closed_candidates {
            if seen.contains(&key) {
                continue;
            }
            seen.push(key.clone());
            rows.push(Row {
                exe: exe.clone(),
                display,
                args: String::new(),
                cwd: String::new(),
                source: "selected or remembered earlier".into(),
                running: false,
                closable: false,
                tray: false,
                has_window: false,
                shortcut: shortcut_keys.contains(&key),
                kind: Kind::Closed,
                key,
            });
        }

        // Ordering. Priority is the default: tray, running startup, open,
        // closed startup, closed; name breaks ties. Other sorts keep the
        // running rows above closed ones so the list always reads naturally.
        match self.sort_mode {
            SortMode::Priority => rows.sort_by_cached_key(|r| (r.kind, r.display.to_lowercase())),
            SortMode::Name => rows.sort_by_cached_key(|r| (r.display.to_lowercase(), r.kind)),
            SortMode::RunningFirst => {
                rows.sort_by_cached_key(|r| (!r.running, r.display.to_lowercase()))
            }
        }
        self.rows = rows;
        self.row_texts = self.rows.iter().map(RowText::of).collect();
    }

    fn enabled_count(&self) -> usize {
        self.config.tracked.iter().filter(|a| a.enabled).count()
    }

    fn add_tracked(&mut self, exe: &str, display: &str) {
        if !self.config.is_tracked(exe) {
            self.config
                .tracked
                .push(TrackedApp::new(exe.to_string(), display.to_string()));
            self.config.save();
            self.rebuild_list();
        }
    }

    fn close_all(&mut self) {
        if self.busy.is_some() {
            return;
        }
        let enabled = self.enabled_count();
        if enabled == 0 {
            self.status = "Nothing selected yet. Add apps with + first.".into();
            return;
        }

        self.busy = Some("Closing".into());
        self.status = format!("Closing {enabled} apps…");
        self.detail.clear();
        self.config.save();

        let config = self.config.clone();
        let hidden = self.config.settings.restore_hidden;
        let tx = self.job_tx.clone();
        std::thread::spawn(move || {
            let report = session::start_session(&config, hidden);
            let _ = tx.send(Job::Started(report));
        });
    }

    /// Open every selected app that is closed: the ones a session closed, and
    /// any selected app that is simply not running right now. Apps already
    /// running are left alone.
    fn open_all(&mut self) {
        if self.busy.is_some() {
            return;
        }
        let tracked: Vec<TrackedApp> = self
            .config
            .tracked
            .iter()
            .filter(|a| a.enabled)
            .cloned()
            .collect();
        if tracked.is_empty() {
            self.status = "Nothing selected yet. Add apps with + first.".into();
            return;
        }
        self.busy = Some("Opening".into());
        self.status = "Bringing your apps back…".into();
        self.detail.clear();

        let settings = self.config.settings.clone();
        // Startup entries know their own arguments; captured/remembered specs
        // win over this in `open_selected`.
        let startup: Vec<(String, LaunchSpec)> = self
            .startup
            .iter()
            .map(|a| {
                (
                    a.exe.clone(),
                    LaunchSpec {
                        exe: a.exe.clone(),
                        args: a.args.clone(),
                        cwd: if a.cwd.is_empty() {
                            std::path::Path::new(&a.exe)
                                .parent()
                                .map(|p| p.to_string_lossy().into_owned())
                                .unwrap_or_default()
                        } else {
                            a.cwd.clone()
                        },
                        hidden: settings.restore_hidden,
                        aumid: None,
                    },
                )
            })
            .collect();
        let tx = self.job_tx.clone();
        std::thread::spawn(move || {
            let fallback = move |exe: &str| -> Option<LaunchSpec> {
                startup
                    .iter()
                    .find(|(e, _)| same_exe(e, exe))
                    .map(|(_, s)| s.clone())
            };
            let messages = session::open_selected(&tracked, &settings, &fallback);
            let _ = tx.send(Job::Ended(messages));
        });
    }

    /// Close or open one app from its own row, so a single stubborn app does not
    /// require running the whole set.
    fn one_app(&mut self, exe: String, close: bool) {
        if self.busy.is_some() {
            return;
        }
        let name = session::short_name(&exe);
        self.busy = Some(if close {
            format!("Closing {name}")
        } else {
            format!("Opening {name}")
        });
        self.status = format!(
            "{} {name}…",
            if close { "Closing" } else { "Opening" }
        );

        let settings = self.config.settings.clone();
        let tx = self.job_tx.clone();
        let fallback = self.startup.iter().find(|a| same_exe(&a.exe, &exe)).map(|a| {
            LaunchSpec {
                exe: a.exe.clone(),
                args: a.args.clone(),
                cwd: if a.cwd.is_empty() {
                    std::path::Path::new(&a.exe)
                        .parent()
                        .map(|p| p.to_string_lossy().into_owned())
                        .unwrap_or_default()
                } else {
                    a.cwd.clone()
                },
                hidden: settings.restore_hidden,
                aumid: None,
            }
        });
        std::thread::spawn(move || {
            let message = if close {
                session::close_one(&exe, &settings)
            } else {
                session::open_one(&exe, &settings, fallback.as_ref())
            };
            let _ = tx.send(Job::Done(message));
        });
    }

    /// Open one app from the list.
    fn open_row(&mut self, row: Row) {
        if self.busy.is_some() {
            return;
        }
        let name = session::short_name(&row.exe);
        self.busy = Some(format!("Opening {name}"));
        self.status = format!("Opening {name}…");

        let settings = self.config.settings.clone();
        let tx = self.job_tx.clone();
        // Startup entries know their own arguments; a live-only row has none
        // until it is closed once, so its fallback is None.
        let from_startup = self
            .startup
            .iter()
            .any(|a| same_exe(&a.exe, &row.exe));
        let fallback = if from_startup {
            Some(row.to_spec(settings.restore_hidden))
        } else {
            None
        };
        let exe = row.exe.clone();
        std::thread::spawn(move || {
            let message = session::open_one(&exe, &settings, fallback.as_ref());
            let _ = tx.send(Job::Done(message));
        });
    }

    fn poll_jobs(&mut self, ctx: &egui::Context) {
        self.drain_scan();

        if let Some(rx) = self.job_rx.take() {
            let mut keep = true;
            let mut changed = false;
            loop {
                match rx.try_recv() {
                    Ok(Job::Started(report)) => {
                        self.busy = None;
                        self.status = report.summary();
                        self.detail = report.failures();
                        self.refresh_session_state();
                        changed = true;
                    }
                    Ok(Job::Ended(messages)) => {
                        self.busy = None;
                        // The last line is the most useful one-liner; the full
                        // list stays under Details.
                        self.status = messages
                            .last()
                            .cloned()
                            .unwrap_or_else(|| "Done.".to_string());
                        self.detail = messages;
                        self.refresh_session_state();
                        changed = true;
                    }
                    Ok(Job::Done(message)) => {
                        self.busy = None;
                        self.status = message;
                        // A single-app close or open changes whether the
                        // restore list is empty, which drives the Open apps
                        // button and the tray label.
                        self.refresh_session_state();
                        changed = true;
                    }
                    Ok(Job::Startup { apps, shortcuts }) => {
                        self.startup = apps;
                        self.shortcut_exes = shortcuts;
                        self.startup_loaded = true;
                        // Fold the running flags in straight away, using the
                        // process list already in hand.
                        for app in &mut self.startup {
                            app.running = self
                                .procs
                                .iter()
                                .any(|p| same_exe(&p.exe_str(), &app.exe));
                            app.tray = self
                                .tray_exes
                                .iter()
                                .any(|t| same_exe(t, &app.exe));
                        }
                        self.rebuild_rows();
                        ctx.request_repaint();
                    }
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        keep = false;
                        break;
                    }
                }
            }
            if keep {
                self.job_rx = Some(rx);
            }
            if changed {
                // The set of running apps just changed; re-read it.
                self.start_scan();
                ctx.request_repaint();
            }
        }

        // Nothing visible, nothing to refresh: the scan pauses while the window
        // is minimised or hidden in the tray. The moment it comes back the
        // list is refreshed at once (see `watch_visibility`).
        if self.window_asleep {
            self.last_scan = std::time::Instant::now();
            if self.scan_running {
                ctx.request_repaint_after(std::time::Duration::from_millis(150));
            }
            return;
        }
        // Rescan periodically without ever blocking the frame. The interval is
        // longer than it needs to be for a click (clicks and job completions
        // rescan at once); this is only the background heartbeat.
        if self.last_scan.elapsed() > std::time::Duration::from_secs(6) {
            self.start_scan();
        }
        // While a scan is in flight, keep waking up to collect it. Without
        // this, an idle window stops drawing frames the moment the scan starts,
        // and the result sits in the channel unread — which is why a row could
        // still read as "not running" seconds after the app was launched.
        if self.scan_running {
            ctx.request_repaint_after(std::time::Duration::from_millis(150));
        }
        if self.busy.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(100));
        }
    }

    /// Pause the periodic scan while the window is hidden in the tray or
    /// minimised, and refresh straight away when it comes back.
    ///
    /// The scan walks every process on the machine and reads the registry for
    /// tray icons, allocating a fresh list each time. While the window is not
    /// on screen the result cannot be seen; pausing it is what lets the app
    /// settle to a few MB of memory and ~0% CPU when it is closed, instead of
    /// holding on to tens of MB for nothing.
    fn watch_visibility(&mut self, ctx: &egui::Context) {
        // Ask Windows directly: egui's viewport flag never flips for a window
        // hidden with ShowWindow(SW_HIDE), only for a minimised one.
        let asleep = !win::main_window_visible();
        if asleep == self.window_asleep {
            return;
        }
        self.window_asleep = asleep;
        if asleep {
            self.enter_sleep();
        } else {
            // The window came back by a route other than our tray click (a
            // second launch raising it, or the taskbar). Tell winit as well:
            // it hid the window through its own flag and does not see an
            // outside ShowWindow, so without this the next flag change would
            // hide the window again.
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
            self.leave_sleep(ctx);
        }
    }

    /// Hide to the tray: the window is about to be hidden (by the close
    /// handler), so go to sleep now instead of waiting for the next frame —
    /// there will not be one until something wakes the app again.
    fn enter_sleep(&mut self) {
        if self.window_asleep {
            return;
        }
        self.window_asleep = true;
        // Drop the scan that was in flight; its result is stale by the time
        // the window comes back.
        self.scan_running = false;
        self.scan_rx = None;
        self.rescan_queued = false;
        // The working-set trim is deferred to the next hidden wake-up: this
        // frame may still paint once after the hide request, and trimming
        // before that paint would just fault everything back in.
        self.trim_pending = true;
    }

    fn leave_sleep(&mut self, ctx: &egui::Context) {
        win::set_memory_priority_normal();
        self.trim_pending = false;
        if !self.window_asleep {
            return;
        }
        self.window_asleep = false;
        self.last_scan = std::time::Instant::now() - std::time::Duration::from_secs(60);
        self.start_scan();
        ctx.request_repaint();
    }

    /// While hidden, check every so often whether the window was shown again
    /// by something other than our own tray click (the taskbar button, Win+D).
    /// A hidden window's `logic()` wake does no painting and no scanning, so
    /// this costs effectively nothing; a visible window is not polled at all
    /// because every click already wakes it.
    fn sleep_heartbeat(&mut self, ctx: &egui::Context) {
        if self.window_asleep {
            if self.trim_pending && !win::main_window_visible() {
                self.trim_pending = false;
                // Give back everything the frames left resident (GPU/driver
                // mappings, atlas pages) and lower the memory priority so
                // Windows prefers to page this process out while it is hidden.
                win::trim_working_set();
                win::set_memory_priority_low();
            }
            ctx.request_repaint_after(std::time::Duration::from_millis(1500));
        }
    }

    fn poll_tray(&mut self, ctx: &egui::Context) {
        if let Some(rx) = self.tray_rx.take() {
            let mut events = Vec::new();
            let mut keep = true;
            loop {
                match rx.try_recv() {
                    Ok(e) => events.push(e),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => {
                        keep = false;
                        break;
                    }
                }
            }
            for e in events {
                match e {
                    TrayEvent::ToggleSession => self.toggle(),
                    TrayEvent::ShowWindow => {
                        // The window may have been hidden for a long time with
                        // its eframe/glow surface released or minimised; ask
                        // the window layer to restore it as well as telling
                        // egui to show it, or Focus alone can land on a
                        // still-invisible window.
                        win::force_show_main_window();
                        ctx.send_viewport_cmd(egui::ViewportCommand::Visible(true));
                        ctx.send_viewport_cmd(egui::ViewportCommand::Focus);
                        self.leave_sleep(ctx);
                        ctx.request_repaint();
                    }
                    TrayEvent::Quit => {
                        // The X in the title bar hides to tray; Quit must
                        // really exit. Setting this flag is what distinguishes
                        // the two close requests in `logic`.
                        self.exiting = true;
                        ctx.send_viewport_cmd(egui::ViewportCommand::Close);
                    }
                }
            }
            if keep {
                self.tray_rx = Some(rx);
            }
        }
    }

    fn poll_hotkey(&mut self, ctx: &egui::Context) {
        let Some(hotkey) = &self.hotkey else {
            return;
        };
        let mut fired = false;
        loop {
            match hotkey.receiver().try_recv() {
                Ok(()) => fired = true,
                Err(TryRecvError::Empty) => break,
                Err(TryRecvError::Disconnected) => break,
            }
        }
        if fired {
            self.toggle();
        }
        if self.busy.is_some() {
            ctx.request_repaint_after(std::time::Duration::from_millis(120));
        }
    }

    fn toggle(&mut self) {
        if self.session_active {
            self.open_all();
        } else {
            self.close_all();
        }
    }

    /// Re-read whether anything is waiting to be restored, and sync the tray
    /// label to match. Called after every job so single-app operations count.
    fn refresh_session_state(&mut self) {
        self.session_active = crate::model::ActiveSession::load().is_some();
        tray::set_session_active(self.session_active);
    }

    /// Nudge the window on screen for a few seconds after launch, then stop.
    ///
    /// Bounded on purpose. Running this every frame forever was the other source
    /// of lag: it enumerated windows and touched topmost state sixty times a
    /// second for as long as the app was open.
    fn startup_window_help(&mut self, ctx: &egui::Context) {
        if self.window_helped {
            return;
        }
        if self.started.elapsed() > STARTUP_WINDOW_HELP {
            self.window_helped = true;
            return;
        }
        // Only "minimised or parked off-screen" — never "hidden", because hidden
        // is the tray state the user asked for by closing the window. A window
        // hidden to the tray has a parked rect too, so check it is visible first.
        if win::main_window_visible() && win::main_window_needs_restore() {
            win::force_show_main_window();
        }
        ctx.request_repaint_after(std::time::Duration::from_millis(200));
    }

    /// How many enabled apps in the selected set are not running right now.
    ///
    /// Uses canonical keys computed once per call; with plain `same_exe` this
    /// ran a lowercase + replace per tracked app per process on every frame.
    fn closed_selected_count(&self) -> usize {
        let proc_keys: Vec<String> = self.procs.iter().map(|p| exe_key(&p.exe_str())).collect();
        self.config
            .tracked
            .iter()
            .filter(|a| a.enabled)
            .filter(|a| !proc_keys.contains(&exe_key(&a.exe)))
            .count()
    }

    fn header(&mut self, ui: &mut egui::Ui) {
        let busy = self.busy.clone();
        let selected = self.enabled_count();
        let closed = self.closed_selected_count();
        ui.horizontal(|ui| {
            let close_btn = egui::Button::new(egui::RichText::new("Close apps").size(15.0).strong());
            if ui
                .add_enabled(busy.is_none() && selected > 0, close_btn)
                .on_hover_text("Close every selected app that is running, and remember how to restart it")
                .clicked()
            {
                self.close_all();
            }

            let open_btn = egui::Button::new(egui::RichText::new("Open apps").size(15.0).strong());
            // Enabled whenever a selected app is closed, even if no session is
            // recorded: opening the selected apps that are not running is
            // always a meaningful action.
            if ui
                .add_enabled(busy.is_none() && closed > 0, open_btn)
                .on_hover_text("Open every selected app that is closed")
                .clicked()
            {
                self.open_all();
            }

            if let Some(label) = &busy {
                ui.spinner();
                ui.label(egui::RichText::new(label).weak());
            }

            if ui.button("Settings").clicked() {
                self.show_settings = !self.show_settings;
            }

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.label(egui::RichText::new(format!("{selected} selected")).weak());
            });
        });

        if closed > 0 {
            ui.label(
                egui::RichText::new(format!(
                    "{closed} selected app{} closed — press Open apps to bring {} back.",
                    if closed == 1 { "" } else { "s" },
                    if closed == 1 { "it" } else { "them" }
                ))
                .color(egui::Color32::from_rgb(240, 180, 80)),
            );
        }
        ui.add_space(2.0);
    }

    fn selected_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading("Selected");
        ui.label(
            egui::RichText::new("These close together and come back together.")
                .weak()
                .small(),
        );
        ui.add_space(4.0);

        if self.config.tracked.is_empty() {
            ui.label(egui::RichText::new("Nothing yet — press + next to an app.").weak());
            return;
        }

        let mut remove: Option<String> = None;
        let mut dirty = false;
        let mut toggle_one: Option<(String, bool)> = None;
        let busy = self.busy.is_some();
        let height = (ui.available_height() - 10.0).max(40.0);
        // Per selected app: is it running, and can it actually be closed?
        // Process keys are computed once for the whole frame.
        let proc_keys: Vec<(String, bool)> = self
            .procs
            .iter()
            .map(|p| (exe_key(&p.exe_str()), p.closable))
            .collect();
        let state = |key: &str| -> (bool, bool) {
            let mut up = false;
            let mut closable = false;
            for (k, can_close) in &proc_keys {
                if k == key {
                    up = true;
                    closable |= *can_close;
                }
            }
            (up, closable)
        };
        let tracked_keys: Vec<String> = self.config.tracked.iter().map(|a| exe_key(&a.exe)).collect();

        egui::ScrollArea::vertical()
            .id_salt("selected")
            .max_height(height)
            .show(ui, |ui| {
                for (app, key) in self.config.tracked.iter_mut().zip(tracked_keys.iter()) {
                    let (up, closable) = state(key);
                    ui.horizontal(|ui| {
                        if ui.checkbox(&mut app.enabled, "").changed() {
                            dirty = true;
                        }
                        // The name is clipped rather than allowed to push the
                        // buttons off the right of the narrow column.
                        ui.allocate_ui_with_layout(
                            egui::vec2((ui.available_width() - 112.0).max(50.0), 22.0),
                            egui::Layout::left_to_right(egui::Align::Center),
                            |ui| {
                                ui.add(egui::Label::new(&app.display).truncate())
                                    .on_hover_text(&app.exe);
                            },
                        );

                        ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                            if ui
                                .small_button("x")
                                .on_hover_text("Remove from the list")
                                .clicked()
                            {
                                remove = Some(app.exe.clone());
                            }
                            if up {
                                // Always shown; dimmed when the app cannot be
                                // closed from here (a service or another
                                // session), the same way Open dims when it is
                                // already running.
                                let close = ui
                                    .add_enabled(!busy && closable, egui::Button::new("Close").small())
                                    .on_hover_text(if closable {
                                        "Close just this app"
                                    } else {
                                        "Cannot close this: it is a system service or runs in another session"
                                    });
                                if close.clicked() {
                                    toggle_one = Some((app.exe.clone(), true));
                                }
                            } else if ui
                                .add_enabled(!busy, egui::Button::new("Open").small())
                                .on_hover_text("Start just this app now")
                                .clicked()
                            {
                                toggle_one = Some((app.exe.clone(), false));
                            }
                        });
                    });
                }
            });

        if dirty {
            self.config.save();
        }
        if let Some(exe) = remove {
            self.config.tracked.retain(|a| !same_exe(&a.exe, &exe));
            self.config.save();
            self.rebuild_list();
        }
        if let Some((exe, close)) = toggle_one {
            self.one_app(exe, close);
        }
    }

    fn running_panel(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            ui.heading("Apps");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let before = self.sort_mode;
                egui::ComboBox::from_id_salt("sort_mode")
                    .width(230.0)
                    .selected_text(self.sort_mode.label())
                    .show_ui(ui, |ui| {
                        for mode in [SortMode::Priority, SortMode::Name, SortMode::RunningFirst] {
                            ui.selectable_value(&mut self.sort_mode, mode, mode.label());
                        }
                    });
                ui.label(egui::RichText::new("Sort").weak());
                if self.sort_mode != before {
                    self.rebuild_list();
                }
            });
        });
        ui.label(
            egui::RichText::new(
                "Blue: tray icon. Green: startup, running. White: open. Amber: closed. Dot: tray, square: window.",
            )
            .weak()
            .small(),
        );
        ui.add_space(4.0);
        ui.add(
            egui::TextEdit::singleline(&mut self.search)
                .hint_text("Search apps…")
                .desired_width(f32::INFINITY),
        );
        ui.add_space(6.0);

        // The lowercase name and path of each row were computed when the list
        // was built; filtering is a plain substring test against them, so a
        // frame never re-lowercases the whole list while the user types.
        let needle = self.search.to_lowercase();
        let show_all = needle.is_empty();
        let mut visible: Vec<usize> = Vec::with_capacity(self.rows.len());
        for (i, t) in self.row_texts.iter().enumerate() {
            if show_all || t.display_lower.contains(&needle) || t.exe_lower.contains(&needle) {
                visible.push(i);
            }
        }
        if visible.is_empty() {
            ui.label(egui::RichText::new("No match.").weak());
            return;
        }

        // Collected first and applied after the closure ends: mutating `self`
        // inside the row loop would borrow it twice.
        let mut add: Option<(String, String)> = None;
        let mut toggle_one: Option<(String, bool)> = None;
        let mut open_row: Option<Row> = None;
        let busy = self.busy.is_some();
        // Canonical keys once per frame; the old `same_exe` per row per
        // tracked app allocated and lowercased every path, every frame.
        let tracked_keys: Vec<String> = self.config.tracked.iter().map(|a| exe_key(&a.exe)).collect();
        let is_tracked = |key: &str| tracked_keys.iter().any(|k| k == key);

        // Measured before the scroll area opens: inside it the width is
        // unbounded, so a row that right-aligned against "everything left over"
        // was laid out across the whole virtual content area and its buttons
        // landed far past the right edge of the window. Out here the column is
        // genuinely bounded, because a `Panel` set its exact width.
        let row_width = (ui.available_width() - 24.0).max(120.0);
        let mut last_kind: Option<Kind> = None;

        egui::ScrollArea::vertical()
            .id_salt("running")
            .auto_shrink([false, false])
            .show_rows(ui, ROW_HEIGHT, visible.len(), |ui, range| {
                for i in range {
                    let vi = visible[i];
                    let row = &self.rows[vi];
                    let text = &self.row_texts[vi];
                    let show_heading =
                        self.sort_mode == SortMode::Priority && last_kind != Some(row.kind);
                    last_kind = Some(row.kind);
                    if show_heading {
                        let title = match row.kind {
                            Kind::Tray => "In the tray (visible on the taskbar)",
                            Kind::StartupRunning => "Startup programs, running",
                            Kind::Open => "Other open apps",
                            Kind::StartupClosed => "Startup programs, closed",
                            Kind::Closed => "Closed (selected or remembered)",
                        };
                        ui.label(
                            egui::RichText::new(title)
                                .strong()
                                .color(row.kind.color(ui.visuals())),
                        );
                        ui.add_space(2.0);
                    }

                    let text_color = row.kind.color(ui.visuals());
                    let hover = &text.hover;
                    let can_close = row.running && row.closable;
                    let can_open = !row.running;

                    // The whole row is allocated at the column's width first.
                    // Right-to-left layout only lines up against the right edge
                    // when it is given a bounded width to fill; in an unbounded
                    // scroll area it does not, and the buttons run off screen.
                    ui.allocate_ui_with_layout(
                        egui::vec2(row_width, ROW_HEIGHT),
                        egui::Layout::left_to_right(egui::Align::Center),
                        |ui| {
                            // The name is clipped to its share, so a long one
                            // can never move the buttons.
                            ui.allocate_ui_with_layout(
                                egui::vec2((row_width - 160.0).max(80.0), ROW_HEIGHT),
                                egui::Layout::left_to_right(egui::Align::Center),
                                |ui| {
                                    // Painted rather than a glyph: the default
                                    // font has no ● and renders it as a box.
                                    let (rect, resp) = ui.allocate_exact_size(
                                        egui::vec2(10.0, 10.0),
                                        egui::Sense::hover(),
                                    );
                                    ui.painter().circle_filled(
                                        rect.center(),
                                        3.5,
                                        row.kind.dot(ui.visuals()),
                                    );
                                    resp.on_hover_text(row.kind.hover());
                                    if row.has_window && !row.tray {
                                        // A square marks an app with a real
                                        // visible window right now.
                                        let (r2, _) = ui.allocate_exact_size(
                                            egui::vec2(8.0, 8.0),
                                            egui::Sense::hover(),
                                        );
                                        ui.painter().rect_filled(
                                            r2.shrink(1.0),
                                            1.0,
                                            ui.visuals().weak_text_color(),
                                        );
                                    }
                                    let label = egui::Label::new(
                                        egui::RichText::new(&row.display).color(text_color),
                                    )
                                    .truncate();
                                    ui.add(label).on_hover_text(hover);
                                },
                            );

                            // Buttons, hard against the right edge of the row.
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    if is_tracked(&row.key) {
                                        ui.label(egui::RichText::new("in set").weak().small());
                                    } else if ui
                                        .small_button("+")
                                        .on_hover_text("Add to the selected set")
                                        .clicked()
                                    {
                                        add = Some((row.exe.clone(), row.display.clone()));
                                    }
                                    // Open: dimmed when already running.
                                    let open = ui
                                        .add_enabled(
                                            !busy && can_open,
                                            egui::Button::new("Open").small(),
                                        )
                                        .on_hover_text(if can_open {
                                            "Start this app now"
                                        } else {
                                            "Already running"
                                        });
                                    if open.clicked() {
                                        open_row = Some(row.clone());
                                    }
                                    // Close: always shown, dimmed when the app is
                                    // not running or cannot be terminated.
                                    let close_hint = if can_close {
                                        "Close this app now"
                                    } else if row.running {
                                        "Cannot close this: it is a system service or runs in another session"
                                    } else {
                                        "Not running"
                                    };
                                    let close = ui
                                        .add_enabled(
                                            !busy && can_close,
                                            egui::Button::new("Close").small(),
                                        )
                                        .on_hover_text(close_hint);
                                    if close.clicked() {
                                        toggle_one = Some((row.exe.clone(), true));
                                    }
                                },
                            );
                        },
                    );
                }
            });

        if let Some((exe, display)) = add {
            self.add_tracked(&exe, &display);
        }
        if let Some(row) = open_row {
            self.open_row(row);
        }
        if let Some((exe, close)) = toggle_one {
            self.one_app(exe, close);
        }
    }

    fn settings_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading("Settings");
        ui.add_space(4.0);

        ui.horizontal(|ui| {
            ui.label("Hotkey");
            let resp = ui.add(
                egui::TextEdit::singleline(&mut self.config.settings.hotkey).desired_width(160.0),
            );
            if resp.lost_focus() {
                let wanted = self.config.settings.hotkey.trim().to_string();
                if hotkey::parse_hotkey(&wanted).is_none() {
                    self.hotkey_error =
                        Some("Use a form like Ctrl+Alt+G, with at least one modifier.".into());
                } else if wanted.eq_ignore_ascii_case(self.applied_hotkey.trim()) {
                    // Focus left the field but the text did not change: keep
                    // the working registration rather than cycling it.
                    self.hotkey_error = None;
                } else {
                    // Drop the old registration before taking the new one; the
                    // previous version spawned a thread per edit and never
                    // stopped the old ones.
                    drop(self.hotkey.take());
                    let new = hotkey::spawn(wanted.clone(), ui.ctx().clone());
                    self.hotkey_error = if new.is_none() {
                        Some("That combination is taken by another app.".into())
                    } else {
                        self.applied_hotkey = wanted;
                        None
                    };
                    self.hotkey = new;
                }
                self.config.save();
            }
        });

        if ui
            .checkbox(
                &mut self.config.settings.restore_hidden,
                "Reopen apps without showing their windows",
            )
            .changed()
        {
            self.config.save();
        }

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label("Give up waiting after");
            if ui
                .add(
                    egui::DragValue::new(&mut self.config.settings.close_timeout_ms)
                        .range(500..=10000)
                        .suffix(" ms"),
                )
                .changed()
            {
                self.config.save();
            }
        });

        ui.add_space(6.0);
        ui.horizontal(|ui| {
            ui.label("Hide windows for");
            if ui
                .add(
                    egui::DragValue::new(&mut self.config.settings.hide_window_secs)
                        .range(0..=30)
                        .suffix(" s"),
                )
                .changed()
            {
                self.config.save();
            }
            ui.label("after reopening");
        });

        ui.add_space(8.0);
        ui.horizontal(|ui| {
            if ui.button("Open data folder").clicked() {
                let _ = std::process::Command::new("explorer")
                    .arg(crate::model::data_dir())
                    .spawn();
            }
            ui.label(
                egui::RichText::new(crate::model::data_dir().to_string_lossy())
                    .weak()
                    .small(),
            );
        });
    }

    fn status_panel(&mut self, ui: &mut egui::Ui) {
        ui.add_space(4.0);
        ui.horizontal_wrapped(|ui| {
            ui.label(&self.status);
        });
        if let Some(err) = &self.hotkey_error {
            ui.label(egui::RichText::new(err).color(egui::Color32::from_rgb(230, 120, 120)));
        }
        if !self.detail.is_empty() {
            egui::CollapsingHeader::new(format!("Details ({})", self.detail.len())).show(ui, |ui| {
                for line in &self.detail {
                    ui.label(egui::RichText::new(line).small());
                }
            });
        }
        ui.add_space(4.0);
    }
}

/// Fixed row height for the virtualized list. Every row must be exactly this tall
/// for `show_rows` to compute scroll offsets correctly, headings included.
const ROW_HEIGHT: f32 = 26.0;

impl eframe::App for App {
    fn logic(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.watch_visibility(ctx);
        self.startup_window_help(ctx);
        self.sleep_heartbeat(ctx);
        self.poll_jobs(ctx);
        self.poll_tray(ctx);
        self.poll_hotkey(ctx);

        if ctx.input(|i| i.viewport().close_requested()) && !self.exiting {
            ctx.send_viewport_cmd(egui::ViewportCommand::CancelClose);
            ctx.send_viewport_cmd(egui::ViewportCommand::Visible(false));
            self.enter_sleep();
            ctx.request_repaint_after(std::time::Duration::from_millis(1500));
        }
        if self.window_asleep && self.trim_pending {
            self.trim_pending = false;
            win::trim_working_set();
            win::set_memory_priority_low();
        }
    }

    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::Panel::top("header").show(ui, |ui| {
            ui.add_space(6.0);
            self.header(ui);
        });

        egui::Panel::bottom("status").show(ui, |ui| self.status_panel(ui));

        egui::CentralPanel::default_margins().show(ui, |ui| {
            if self.show_settings {
                self.settings_panel(ui);
                ui.separator();
            }

            // Side panels, not a horizontal row: a `Panel` is told its exact
            // width and hands the remainder to the content after it, so the two
            // columns cannot fight over space. A plain horizontal layout sizes
            // itself to its widest child, which is what pushed the right column's
            // buttons off the edge of the window.
            let width = ui.available_width();
            let left_width = (width * 0.34).clamp(250.0, 420.0);

            egui::Panel::left("selected_col")
                .exact_size(left_width)
                .resizable(false)
                .show(ui, |ui| self.selected_panel(ui));

            egui::CentralPanel::default_margins().show(ui, |ui| self.running_panel(ui));
        });
    }
}
#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kind_order_puts_tray_first_and_closed_last() {
        let mut kinds = vec![Kind::Closed, Kind::Open, Kind::StartupClosed, Kind::Tray, Kind::StartupRunning];
        kinds.sort();
        assert_eq!(
            kinds,
            vec![Kind::Tray, Kind::StartupRunning, Kind::Open, Kind::StartupClosed, Kind::Closed]
        );
    }

    #[test]
    fn sort_mode_labels_are_distinct() {
        let labels: Vec<&str> = [SortMode::Priority, SortMode::Name, SortMode::RunningFirst]
            .iter()
            .map(|m| m.label())
            .collect();
        let mut unique = labels.clone();
        unique.dedup();
        assert_eq!(unique.len(), labels.len());
    }
}
