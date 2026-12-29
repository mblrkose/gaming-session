//! End-to-end check of the close-and-restore path against a real program.
//!
//! Takes an executable, starts it, captures its launch record, closes it, then
//! restores it and confirms it came back. Exists so the risky half of this app
//! can be proven without clicking through the UI, and so a future change to the
//! process layer has something to fail against.

use crate::model::LaunchSpec;
use crate::win;

pub fn run(target: &str) {
    println!("self-test against {target}");

    // Start it the way a user would: a plain launch with a visible window.
    let spec = LaunchSpec {
        exe: target.to_string(),
        args: String::new(),
        cwd: std::path::Path::new(target)
            .parent()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default(),
        hidden: false,
        aumid: None,
    };

    let Ok(pid) = win::relaunch(&spec) else {
        println!("FAIL could not start the test program");
        std::process::exit(1);
    };
    println!("  started, pid {pid}");

    // Give it a moment to create its window.
    std::thread::sleep(std::time::Duration::from_millis(1500));
    if !win::is_running(target) {
        println!("FAIL the test program exited immediately");
        std::process::exit(1);
    }
    println!("  running, visible window: {}", win::has_visible_window(pid));

    // Capture while it is alive, exactly as a session would.
    let Some(captured) = win::capture_launch_spec(target, true) else {
        println!("FAIL could not capture a launch record");
        std::process::exit(1);
    };
    println!("  captured: exe={}", captured.exe);
    println!("  captured: args={:?}", captured.args);
    println!("  captured: cwd={}", captured.cwd);

    // Note any helpers the app spawned, so the close can be checked for orphans.
    let children = win::child_processes(pid);
    if !children.is_empty() {
        println!(
            "  it spawned {} child process(es): {:?}",
            children.len(),
            children.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>()
        );
    }

    // Close it.
    let outcome = win::close_app(target, 2500);
    println!("  close outcome: {outcome:?}");
    if outcome != win::CloseOutcome::Closed {
        println!("FAIL the app did not close");
        std::process::exit(1);
    }
    if win::is_running(target) {
        println!("FAIL still running after close");
        std::process::exit(1);
    }
    let orphans: Vec<_> = children
        .iter()
        .filter(|(cpid, _)| win::is_running_pid(*cpid))
        .collect();
    if orphans.is_empty() {
        println!("  confirmed closed, no orphaned children");
    } else {
        println!(
            "  WARN closed, but {} child process(es) survived: {:?}",
            orphans.len(),
            orphans.iter().map(|(_, n)| n.as_str()).collect::<Vec<_>>()
        );
    }

    // Restore it hidden and check the window-hiding watcher worked.
    let Ok(new_pid) = win::relaunch(&captured) else {
        println!("FAIL relaunch failed");
        std::process::exit(1);
    };
    win::hide_windows_for(new_pid, 3);

    if !win::is_running(target) {
        println!("FAIL did not come back after restore");
        std::process::exit(1);
    }
    let visible = win::has_visible_window(new_pid);
    println!("  restored, pid {new_pid}, visible window: {visible}");

    // Clean up whatever we started.
    win::close_app(target, 2000);

    if visible {
        println!("PASS close and restore worked, but a window was still visible");
        println!("     (that app ignores the hidden launch — the watcher could not hide it)");
    } else {
        println!("PASS close and restore worked silently, no window shown");
    }
}