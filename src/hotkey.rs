//! Global hotkey, registered directly with `RegisterHotKey`.
//!
//! Deliberately not a low-level keyboard hook: a hook sees every keystroke on the
//! machine and is a known trigger for anti-cheat software. `RegisterHotKey` asks
//! the OS to for a specific combination and nothing more, which is both lighter
//! and far less likely to look suspicious while a game is running.

use std::sync::mpsc::{Receiver, channel};

use windows::Win32::UI::Input::KeyboardAndMouse::{
    HOT_KEY_MODIFIERS, MOD_ALT, MOD_CONTROL, MOD_NOREPEAT, MOD_SHIFT, MOD_WIN, RegisterHotKey,
    UnregisterHotKey,
};
use windows::Win32::System::Threading::GetCurrentThreadId;
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, GetMessageW, MSG, PM_NOREMOVE, PeekMessageW, PostThreadMessageW,
    TranslateMessage, WM_HOTKEY, WM_QUIT,
};

/// Hotkey id. Any value works as long as it is unique within this thread.
const HOTKEY_ID: i32 = 0x5E55;

/// Parse a combination like `Ctrl+Alt+G` into modifiers and a virtual key.
///
/// Accepts the spellings a user is likely to type: `Ctrl`/`Control`, `Alt`,
/// `Shift`, `Win`/`Super`/`Meta`, joined by `+`, with a final key that is either
/// a single character (`G`), `F1`-`F24`, or a named key like `Space`.
pub fn parse_hotkey(text: &str) -> Option<(HOT_KEY_MODIFIERS, u32, String)> {
    let parts: Vec<&str> = text.split('+').map(|p| p.trim()).filter(|p| !p.is_empty()).collect();
    if parts.len() < 2 {
        return None;
    }

    let mut mods = MOD_NOREPEAT;
    let mut key: Option<u32> = None;

    for (i, part) in parts.iter().enumerate() {
        let lower = part.to_lowercase();
        let is_last = i == parts.len() - 1;

        match lower.as_str() {
            "ctrl" | "control" if !is_last => mods |= MOD_CONTROL,
            "alt" if !is_last => mods |= MOD_ALT,
            "shift" if !is_last => mods |= MOD_SHIFT,
            "win" | "super" | "meta" | "cmd" if !is_last => mods |= MOD_WIN,
            _ if is_last => key = virtual_key(&lower),
            _ => return None,
        }
    }

    let key = key?;
    Some((mods, key, canonical(text, mods, key)))
}

fn virtual_key(token: &str) -> Option<u32> {
    // F1..F24
    if let Some(rest) = token.strip_prefix('f')
        && let Ok(n) = rest.parse::<u32>()
        && (1..=24).contains(&n)
    {
        return Some(0x70 + (n - 1)); // VK_F1 == 0x70
    }

    match token {
        "space" => Some(0x20),
        "tab" => Some(0x09),
        "enter" | "return" => Some(0x0D),
        "esc" | "escape" => Some(0x1B),
        "insert" => Some(0x2D),
        "delete" | "del" => Some(0x2E),
        "home" => Some(0x24),
        "end" => Some(0x23),
        "pageup" | "pgup" => Some(0x21),
        "pagedown" | "pgdn" => Some(0x22),
        "up" => Some(0x26),
        "down" => Some(0x28),
        "left" => Some(0x25),
        "right" => Some(0x27),
        "`" | "backquote" => Some(0xC0),
        // A single ASCII letter or digit maps straight onto its virtual key.
        _ => {
            let mut chars = token.chars();
            let c = chars.next()?;
            if chars.next().is_some() || !c.is_ascii_alphanumeric() {
                return None;
            }
            let upper = c.to_ascii_uppercase();
            Some(upper as u32)
        }
    }
}

/// Normalise a parsed combination into the spelling shown in the UI.
fn canonical(_text: &str, mods: HOT_KEY_MODIFIERS, key: u32) -> String {
    let mut out = Vec::new();
    if mods & MOD_CONTROL != HOT_KEY_MODIFIERS(0) {
        out.push("Ctrl".to_string());
    }
    if mods & MOD_ALT != HOT_KEY_MODIFIERS(0) {
        out.push("Alt".to_string());
    }
    if mods & MOD_SHIFT != HOT_KEY_MODIFIERS(0) {
        out.push("Shift".to_string());
    }
    if mods & MOD_WIN != HOT_KEY_MODIFIERS(0) {
        out.push("Win".to_string());
    }

    let name = if (0x70..=0x87).contains(&key) {
        format!("F{}", key - 0x70 + 1)
    } else {
        match key {
            0x20 => "Space".to_string(),
            0x09 => "Tab".to_string(),
            0x0D => "Enter".to_string(),
            0x1B => "Esc".to_string(),
            0xC0 => "`".to_string(),
            k if (0x30..=0x5A).contains(&k) => char::from_u32(k).map(|c| c.to_string()).unwrap_or_default(),
            k => format!("0x{k:X}"),
        }
    };
    out.push(name);
    out.join("+")
}

/// A registered hotkey that can be shut down again.
///
/// Holding this keeps the hotkey alive; calling [`Hotkey::stop`] unregisters it
/// and ends its thread. Replacing the hotkey in Settings drops the old handle
/// first, so the thread and the registration are not leaked.
pub struct Hotkey {
    rx: Receiver<()>,
    thread_id: u32,
}

impl Hotkey {
    /// Presses since the last check.
    pub fn receiver(&self) -> &Receiver<()> {
        &self.rx
    }
}

impl Drop for Hotkey {
    fn drop(&mut self) {
        // WM_QUIT makes the blocking GetMessageW in the worker return 0, which
        // ends the loop and runs UnregisterHotKey on the owning thread.
        unsafe {
            let _ = PostThreadMessageW(
                self.thread_id,
                WM_QUIT,
                windows::Win32::Foundation::WPARAM(0),
                windows::Win32::Foundation::LPARAM(0),
            );
        }
    }
}

/// Register the hotkey and report presses on the returned handle.
///
/// The hotkey is owned by the thread that registers it, so this spawns a thread
/// that registers, then waits in `GetMessageW` for `WM_HOTKEY` messages until
/// stopped. Registration is acknowledged synchronously: a caller that gets
/// `None` knows the combination was refused (usually another app holds it), and
/// a caller that gets `Some` can immediately replace it.
pub fn spawn(text: String, ctx: eframe::egui::Context) -> Option<Hotkey> {
    let (mods, key, _) = parse_hotkey(&text)?;
    let (tx, rx) = channel::<()>();

    // The worker reports (thread id, registered) once registration is done, so
    // `spawn` can return the right answer without a race.
    let (ready_tx, ready_rx) = std::sync::mpsc::channel::<(u32, bool)>();

    std::thread::Builder::new()
        .name("hotkey".into())
        .spawn(move || unsafe {
            if RegisterHotKey(None, HOTKEY_ID, mods, key).is_err() {
                let _ = ready_tx.send((0, false));
                return;
            }
            // Force the thread's message queue into existence before handing
            // the thread id out, so a later PostThreadMessageW cannot be lost.
            let mut msg = MSG::default();
            let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);
            let _ = ready_tx.send((GetCurrentThreadId(), true));

            // Block in GetMessageW: no polling when idle, and the message queue
            // wakes the thread the instant the key is pressed.
            loop {
                let got = GetMessageW(&mut msg, None, 0, 0);
                if got.0 == 0 || got.0 == -1 {
                    // WM_QUIT (or a read error) — the handle was stopped.
                    break;
                }
                if msg.message == WM_HOTKEY && msg.wParam.0 as i32 == HOTKEY_ID {
                    if tx.send(()).is_err() {
                        // The UI side is gone; the app is shutting down.
                        break;
                    }
                    ctx.request_repaint();
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = UnregisterHotKey(None, HOTKEY_ID);
        })
        .ok()?;

    match ready_rx.recv() {
        Ok((thread_id, true)) => Some(Hotkey { rx, thread_id }),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_ctrl_alt_g() {
        let (mods, key, canon) = parse_hotkey("Ctrl+Alt+G").expect("should parse");
        assert_eq!(key, 'G' as u32);
        assert_ne!(mods & MOD_CONTROL, HOT_KEY_MODIFIERS(0));
        assert_ne!(mods & MOD_ALT, HOT_KEY_MODIFIERS(0));
        assert_eq!(canon, "Ctrl+Alt+G");
    }

    #[test]
    fn parses_function_keys_and_names() {
        let (_, key, canon) = parse_hotkey("Ctrl+Shift+F5").unwrap();
        assert_eq!(key, 0x74);
        assert_eq!(canon, "Ctrl+Shift+F5");

        let (_, key, _) = parse_hotkey("Alt+Space").unwrap();
        assert_eq!(key, 0x20);
    }

    #[test]
    fn accepts_modifier_spelling_variants() {
        assert!(parse_hotkey("Control+Win+J").is_some());
        assert!(parse_hotkey("shift+meta+K").is_some());
    }

    #[test]
    fn rejects_incomplete_or_nonsense_combinations() {
        assert!(parse_hotkey("").is_none());
        assert!(parse_hotkey("G").is_none(), "a bare key is not a hotkey");
        assert!(parse_hotkey("Ctrl+").is_none());
        assert!(parse_hotkey("Ctrl+Alt").is_none(), "no key");
        assert!(parse_hotkey("Ctrl+Alt+NotAKey").is_none());
        assert!(parse_hotkey("Ctrl+Alt+GG").is_none(), "two characters");
    }

    #[test]
    fn modifier_only_in_last_position_is_rejected() {
        // "Ctrl" as the final token is not a key we can bind.
        assert!(parse_hotkey("Alt+Ctrl").is_none());
    }
}
