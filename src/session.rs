//! The gaming session itself: close the chosen apps, then bring them back.
//!
//! The ordering here is the part that matters. Specs are captured and written to
//! disk *before* the first process is touched, so a crash or a power cut in the
//! middle of a session still leaves everything needed to restore on the next run.

use crate::model::{ActiveSession, Config, LaunchSpec, Settings, same_exe};
use crate::win::{self, CloseOutcome};

/// What one app did during the close phase.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AppResult {
    Closed,
    NotRunning,
    Failed(String),
}

#[derive(Debug, Clone, Default)]
pub struct StartReport {
    pub results: Vec<(String, AppResult)>,
}

impl StartReport {
    /// One line summarising the close phase, for the status bar.
    pub fn summary(&self) -> String {
        let closed = self
            .results
            .iter()
            .filter(|(_, r)| *r == AppResult::Closed)
            .count();
        let failed = self
            .results
            .iter()
            .filter(|(_, r)| matches!(r, AppResult::Failed(_)))
            .count();
        let skipped = self
            .results
            .iter()
            .filter(|(_, r)| *r == AppResult::NotRunning)
            .count();

        let mut parts = vec![format!("{closed} closed")];
        if skipped > 0 {
            parts.push(format!("{skipped} not running"));
        }
        if failed > 0 {
            parts.push(format!("{failed} failed"));
        }
        parts.join(", ")
    }

    pub fn failures(&self) -> Vec<String> {
        self.results
            .iter()
            .filter_map(|(name, r)| match r {
                AppResult::Failed(e) => Some(format!("{name}: {e}")),
                _ => None,
            })
            .collect()
    }
}

/// Close every enabled app, capturing how to start each one first.
///
/// Runs on a worker thread: it blocks on process teardown, and the UI must stay
/// responsive while it does.
pub fn start_session(config: &Config, hidden: bool) -> StartReport {
    let mut report = StartReport::default();

    // Start from whatever the active session already holds: pressing Close apps
    // a second time must not wipe the restore list for apps closed by the first
    // press. Without this, an app that is already closed came back as
    // "not running" and the saved spec for it was discarded.
    let mut session = ActiveSession::load().unwrap_or(ActiveSession {
        started_at: now_secs(),
        specs: Vec::new(),
    });

    for app in config.tracked.iter().filter(|a| a.enabled) {
        if !win::is_running(&app.exe) {
            report
                .results
                .push((app.display.clone(), AppResult::NotRunning));
            continue;
        }

        // Capture before closing, while the process is still alive to be asked.
        let Some(spec) = win::capture_launch_spec(&app.exe, hidden) else {
            report.results.push((
                app.display.clone(),
                AppResult::Failed(
                    "could not read its command line (try running as administrator)".into(),
                ),
            ));
            continue;
        };

        // Persist before touching the process, so a crash mid-session cannot
        // lose the record needed to bring it back. The same record is also kept
        // in the long-term "known" list, so reopening the app later still has
        // its real arguments and packaged-app id even after the session ends.
        crate::model::remembered_remember(&spec);
        session.specs.retain(|s| !same_exe(&s.exe, &app.exe));
        session.specs.push(spec);
        session.save();

        match win::close_app(&app.exe, config.settings.close_timeout_ms) {
            CloseOutcome::Closed => {
                report.results.push((app.display.clone(), AppResult::Closed));
            }
            CloseOutcome::NotRunning => {
                report
                    .results
                    .push((app.display.clone(), AppResult::NotRunning));
            }
            CloseOutcome::AccessDenied => {
                // Still running, so a restore record for it does not belong here.
                session.specs.retain(|s| !same_exe(&s.exe, &app.exe));
                session.save_if_any();
                report.results.push((
                    app.display.clone(),
                    AppResult::Failed(
                        "runs as administrator — run this app as administrator to close it".into(),
                    ),
                ));
            }
            CloseOutcome::Failed => {
                session.specs.retain(|s| !same_exe(&s.exe, &app.exe));
                session.save_if_any();
                report.results.push((
                    app.display.clone(),
                    AppResult::Failed("it refused to close".into()),
                ));
            }
        }
    }

    report
}

/// Bring every app from the saved session back.
pub fn end_session(settings: &Settings) -> Vec<String> {
    let Some(session) = ActiveSession::load() else {
        return vec!["No open session to restore.".to_string()];
    };

    let mut messages = Vec::new();
    // Specs that failed to start stay in the session so the user can try again
    // instead of losing the only copy of how to launch them.
    let mut remaining: Vec<LaunchSpec> = Vec::new();

    for spec in &session.specs {
        if win::is_running(&spec.exe) {
            messages.push(format!("{} was already running", short_name(&spec.exe)));
            continue;
        }

        // The settings take precedence over what was recorded, so toggling
        // "restore hidden" affects sessions that are already in flight.
        if launch(spec, settings) {
            messages.push(format!("{} restored", short_name(&spec.exe)));
        } else {
            messages.push(format!("{} failed to start", short_name(&spec.exe)));
            remaining.push(spec.clone());
        }

        // Stagger starts slightly: launching ten apps in the same millisecond
        // makes them all fight for disk at once and looks like a hang.
        std::thread::sleep(std::time::Duration::from_millis(120));
    }

    if remaining.is_empty() {
        ActiveSession::clear();
    } else {
        ActiveSession {
            started_at: session.started_at,
            specs: remaining,
        }
        .save();
    }
    messages
}

/// Reopen a single app.
///
/// The launch record saved when it was closed wins, because it holds the real
/// arguments from the live process. `fallback` is used when there is no saved
/// record — a startup entry knows its own arguments from the registry or
/// shortcut. Returns the status line to show.
pub fn open_one(exe: &str, settings: &Settings, fallback: Option<&LaunchSpec>) -> String {
    let name = short_name(exe);
    if win::is_running(exe) {
        return format!("{name} is already running.");
    }

    let saved = ActiveSession::load()
        .and_then(|s| s.specs.into_iter().find(|spec| same_exe(&spec.exe, exe)))
        .or_else(|| crate::model::remembered_lookup(exe));

    let spec = saved
        .or_else(|| fallback.cloned())
        .unwrap_or_else(|| LaunchSpec {
            exe: exe.to_string(),
            args: String::new(),
            cwd: std::path::Path::new(exe)
                .parent()
                .map(|p| p.to_string_lossy().into_owned())
                .unwrap_or_default(),
            hidden: settings.restore_hidden,
            aumid: None,
        });

    if launch(&spec, settings) {
        // It is running again, so it is no longer waiting to be restored.
        ActiveSession::forget_one(exe);
        format!("{name} opened.")
    } else {
        format!("{name} could not be started.")
    }
}

/// Close a single app from its row button. Returns the status line to show.
pub fn close_one(exe: &str, settings: &Settings) -> String {
    let name = short_name(exe);
    if !win::is_running(exe) {
        return format!("{name} is not running.");
    }

    let Some(spec) = win::capture_launch_spec(exe, settings.restore_hidden) else {
        return format!(
            "{name} could not be closed — its command line could not be read (try running as administrator)."
        );
    };

    // Persist before closing, exactly as the session path does. The known list
    // keeps it for good; the active session only until it is reopened.
    crate::model::remembered_remember(&spec);
    ActiveSession::remember_spec(&spec);

    let outcome = win::close_app(exe, settings.close_timeout_ms);
    match outcome {
        CloseOutcome::Closed => format!("{name} closed."),
        CloseOutcome::NotRunning => {
            ActiveSession::forget_one(exe);
            format!("{name} was not running.")
        }
        CloseOutcome::AccessDenied => {
            // It never closed, so it is not waiting to be restored.
            ActiveSession::forget_one(exe);
            format!(
                "{name} runs as administrator — run this app as administrator to close it."
            )
        }
        CloseOutcome::Failed => {
            ActiveSession::forget_one(exe);
            format!("{name} refused to close.")
        }
    }
}

/// Start one process and hide its window if that is what the settings ask for.
fn launch(spec: &LaunchSpec, settings: &Settings) -> bool {
    let mut spec = spec.clone();
    // The settings win over whatever was recorded, so toggling "reopen hidden"
    // also affects a spec that was captured before the change.
    spec.hidden = settings.restore_hidden;

    match win::relaunch(&spec) {
        Ok(pid) => {
            if spec.hidden && pid != 0 {
                let secs = settings.hide_window_secs;
                std::thread::spawn(move || win::hide_windows_for(pid, secs));
            }
            true
        }
        Err(_) => false,
    }
}

/// Open every selected app that is not currently running, whether or not a
/// session is in flight. Used by the header "Open apps" button: the selected
/// apps that are closed come back, and the ones already open are left alone.
///
/// The remembered launch records (active session first, then the long-term
/// known list) provide the real arguments and packaged-app ids; startup
/// entries provide a fallback for apps never closed through this tool.
pub fn open_selected(
    tracked: &[crate::model::TrackedApp],
    settings: &Settings,
    startup_fallback: &dyn Fn(&str) -> Option<LaunchSpec>,
) -> Vec<String> {
    let mut messages = Vec::new();
    let session_specs = ActiveSession::load().map(|s| s.specs).unwrap_or_default();
    for app in tracked {
        let name = short_name(&app.exe);
        if win::is_running(&app.exe) {
            continue;
        }
        let spec = session_specs
            .iter()
            .find(|s| same_exe(&s.exe, &app.exe))
            .cloned()
            .or_else(|| crate::model::remembered_lookup(&app.exe))
            .or_else(|| startup_fallback(&app.exe))
            .unwrap_or_else(|| LaunchSpec {
                exe: app.exe.clone(),
                args: String::new(),
                cwd: std::path::Path::new(&app.exe)
                    .parent()
                    .map(|p| p.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                hidden: settings.restore_hidden,
                aumid: None,
            });
        if launch(&spec, settings) {
            ActiveSession::forget_one(&app.exe);
            messages.push(format!("{name} opened"));
        } else {
            messages.push(format!("{name} could not be started"));
        }
        std::thread::sleep(std::time::Duration::from_millis(120));
    }
    if messages.is_empty() {
        messages.push("Every selected app is already open.".to_string());
    }
    messages
}

/// Bring back apps left over from a previous run that ended unexpectedly.
pub fn recover_if_needed(settings: &Settings) -> Option<Vec<String>> {
    ActiveSession::load().map(|_| end_session(settings))
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// File name without extension, for messages that stay readable.
pub fn short_name(exe: &str) -> String {
    std::path::Path::new(exe)
        .file_stem()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| exe.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_name_drops_path_and_extension() {
        assert_eq!(short_name(r"C:\Program Files\Foo\bar.exe"), "bar");
        assert_eq!(short_name("baz"), "baz");
    }

    #[test]
    fn summary_counts_each_outcome() {
        let report = StartReport {
            results: vec![
                ("a".into(), AppResult::Closed),
                ("b".into(), AppResult::Closed),
                ("c".into(), AppResult::NotRunning),
                ("d".into(), AppResult::Failed("nope".into())),
            ],
        };
        let s = report.summary();
        assert!(s.contains("2 closed"));
        assert!(s.contains("1 not running"));
        assert!(s.contains("1 failed"));
        assert_eq!(report.failures().len(), 1);
    }

    #[test]
    fn empty_report_still_summarises() {
        let report = StartReport::default();
        assert_eq!(report.summary(), "0 closed");
        assert!(report.failures().is_empty());
    }
}
