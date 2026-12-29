//! Gaming Session — close a set of background apps before you play, and bring
//! them back the way they were afterwards, without windows popping up.
//!
//! Two ways to drive it: the window, or the tray icon and a global hotkey once
//! you have your list set up.

// Keep the console window from flashing when the app is launched normally; a
// console is still attached when run from a terminal for `--help`.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

mod app;
mod hotkey;
mod model;
mod screenshot;
mod selftest;
mod session;
mod startup;
mod tray;
mod win;

fn main() -> eframe::Result {
    let args: Vec<String> = std::env::args().skip(1).collect();

    if args.iter().any(|a| a == "--help" || a == "-h") {
        print_help();
        return Ok(());
    }
    if args.iter().any(|a| a == "--version" || a == "-V") {
        println!("gaming-session {}", env!("CARGO_PKG_VERSION"));
        return Ok(());
    }
    if args.iter().any(|a| a == "--list-startup") {
        // Diagnostic: show what the startup reader found, without opening a
        // window. Handy because the list is built from three sources that can
        // each fail quietly.
        let apps = startup::list_startup_apps();
        println!("{} startup entries", apps.len());
        // One process scan for the whole list, not one per entry.
        let running: Vec<String> = win::list_processes().iter().map(|p| p.exe_str()).collect();
        let is_running = |exe: &str| running.iter().any(|r| model::same_exe(r, exe));
        for app in &apps {
            let live = is_running(&app.exe);
            println!(
                "  {:<28} {}{}",
                app.name,
                app.exe,
                if live { "   [running]" } else { "" }
            );
            if !app.args.is_empty() {
                println!("  {:<28}   args: {}", "", app.args);
            }
            if !app.cwd.is_empty() {
                println!("  {:<28}   cwd:  {}", "", app.cwd);
            }
            println!("  {:<28}   from: {}", "", app.source);
        }
        return Ok(());
    }
    if let Some(path) = args.iter().position(|a| a == "--capture") {
        // Diagnostic: show the launch record captured for a running app,
        // without closing anything. Verifies path matching and packaged-app
        // AUMID detection on the real machine.
        let target = args.get(path + 1).cloned().unwrap_or_default();
        if target.is_empty() {
            eprintln!("usage: gaming-session --capture <exe>");
            return Ok(());
        }
        match win::capture_launch_spec(&target, true) {
            Some(spec) => {
                println!("running: yes");
                println!("exe:   {}", spec.exe);
                println!("args:  {:?}", spec.args);
                println!("cwd:   {}", spec.cwd);
                println!("aumid: {:?}", spec.aumid);
            }
            None => println!("running: no (nothing matched {target})"),
        }
        return Ok(());
    }
    if let Some(path) = args.iter().position(|a| a == "--do") {
        // Diagnostic: run the same single-app close/open the row buttons run,
        // headless, so the real session layer can be tested without the GUI.
        let verb = args.get(path + 1).cloned().unwrap_or_default();
        let target = args.get(path + 2).cloned().unwrap_or_default();
        if target.is_empty() || (verb != "close" && verb != "open") {
            eprintln!("usage: gaming-session --do close|open <exe>");
            return Ok(());
        }
        let config = model::Config::load();
        let message = if verb == "close" {
            session::close_one(&target, &config.settings)
        } else {
            let fallback = startup::list_startup_apps()
                .into_iter()
                .find(|a| model::same_exe(&a.exe, &target))
                .map(|a| model::LaunchSpec {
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
                    hidden: config.settings.restore_hidden,
                    aumid: None,
                });
            session::open_one(&target, &config.settings, fallback.as_ref())
        };
        println!("{message}");
        return Ok(());
    }
    if let Some(path) = args.iter().position(|a| a == "--screenshot") {
        // Render the window off-screen and save a PNG, then exit. Used to
        // refresh the README image without a window appearing on screen.
        let out = args.get(path + 1).cloned().unwrap_or_default();
        if out.is_empty() {
            eprintln!("usage: gaming-session --screenshot <file.png>");
            return Ok(());
        }
        return screenshot::run(&out);
    }
    if let Some(path) = args.iter().position(|a| a == "--selftest") {
        // Exercise the real close-and-restore path against a throwaway process.
        let target = args.get(path + 1).cloned().unwrap_or_default();
        if target.is_empty() {
            eprintln!("usage: gaming-session --selftest <path to an exe>");
            return Ok(());
        }
        selftest::run(&target);
        return Ok(());
    }

    // The app is meant to run as administrator: closing elevated apps and
    // system services needs it, and "always as admin" is the expected
    // behaviour. When started unelevated it hands over to an elevated copy
    // through the normal UAC prompt and exits. If the user declines, it carries
    // on unelevated rather than refusing to run; rows that need elevation then
    // show Close dimmed.
    if !win::is_elevated() {
        let claimed = win::claim_single_instance();
        // Hand over to an elevated copy in both cases. If another copy was
        // already running it is elevated too, and Windows blocks a lower
        // integrity process from showing that one's window (UIPI) — so a
        // second double-click only manages to raise the running instance when
        // the raise comes from an equally elevated process.
        match win::relaunch_elevated() {
            Ok(()) => return Ok(()),
            Err(_) => {
                // UAC was declined: carry on unelevated unless another copy
                // already owns the mutex.
                if !claimed {
                    if !win::focus_existing_instance() {
                        eprintln!("Gaming Session is already running — look for it in the tray.");
                    }
                    return Ok(());
                }
            }
        }
    } else {
        // The elevated copy is the real one. A short wait covers the moment
        // the unelevated launcher still holds the mutex while it exits.
        let mut claimed = win::claim_single_instance();
        for _ in 0..20 {
            if claimed {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(100));
            claimed = win::claim_single_instance();
        }
        if !claimed {
            if !win::focus_existing_instance() {
                eprintln!("Gaming Session is already running — look for it in the tray.");
            }
            return Ok(());
        }
    }

    let config = model::Config::load();

    // Any session left on disk means a previous run was killed before it could
    // restore. Bring those apps back now, so they are not stranded.
    if let Some(messages) = session::recover_if_needed(&config.settings) {
        eprintln!("Recovered an interrupted session:");
        for line in messages {
            eprintln!("  {line}");
        }
    }

    let options = eframe::NativeOptions {
        viewport: eframe::egui::ViewportBuilder::default()
            .with_inner_size([980.0, 620.0])
            .with_min_inner_size([720.0, 460.0])
            .with_title("Gaming Session")
            .with_app_id("gaming-session"),
        ..Default::default()
    };

    eframe::run_native(
        "Gaming Session",
        options,
        Box::new(|cc| Ok(Box::new(app::App::new(cc)))),
    )
}

fn print_help() {
    println!(
        "gaming-session {}\n\
         \n\
         Close chosen background apps before gaming and restore them afterwards.\n\
         \n\
         Run it with no arguments to open the window. Settings, the app list and\n\
         the in-flight session live in %APPDATA%\\GamingSession\\.\n\
         \n\
         Usage: gaming-session [options]\n\
         \n\
         Options:\n\
           -h, --help       Show this help\n\
           -V, --version    Show the version\n\
           --list-startup   Print the startup programs found, without opening a window\n\
           --capture <exe>  Show the launch record captured for a running app\n\
           --do close|open <exe>  Run the single-app close or open headless\n\
           --screenshot <png>  Render the window off-screen to a PNG and exit\n\
           --selftest <exe> Close/restore test against a real executable\n",
        env!("CARGO_PKG_VERSION")
    );
}
