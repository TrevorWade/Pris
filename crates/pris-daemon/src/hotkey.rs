use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use thiserror::Error;
use tracing::{debug, info, warn};

#[derive(Debug, Error)]
pub enum HotkeyError {
    #[error("Invalid keybind string '{0}': {1}")]
    InvalidKeybind(String, &'static str),
    #[error("Failed to register global hotkey '{keybind}': {reason}")]
    RegisterFailed { keybind: String, reason: String },
    #[error("Hotkey listener thread stopped unexpectedly")]
    ThreadExited,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ParsedKeybind {
    pub modifiers: u32,
    pub vk: u32,
}

// Win32 modifier flag bit values (match windows::Win32::UI::Input::KeyboardAndMouse)
pub const MOD_ALT_BIT: u32 = 0x0001;
pub const MOD_CONTROL_BIT: u32 = 0x0002;
pub const MOD_SHIFT_BIT: u32 = 0x0004;
pub const MOD_WIN_BIT: u32 = 0x0008;
pub const MOD_NOREPEAT_BIT: u32 = 0x4000;

pub const DEFAULT_CLIP_KEYBIND: &str = "F8";

pub fn parse_keybind(spec: &str) -> Result<ParsedKeybind, HotkeyError> {
    let trimmed = spec.trim();
    if trimmed.is_empty() {
        return Err(HotkeyError::InvalidKeybind(
            spec.to_string(),
            "keybind cannot be empty",
        ));
    }

    let mut modifiers = MOD_NOREPEAT_BIT;
    let mut key_part: Option<&str> = None;

    for raw_token in trimmed.split('+') {
        let token = raw_token.trim();
        if token.is_empty() {
            return Err(HotkeyError::InvalidKeybind(
                spec.to_string(),
                "empty token in keybind",
            ));
        }
        match token.to_ascii_uppercase().as_str() {
            "CTRL" | "CONTROL" => modifiers |= MOD_CONTROL_BIT,
            "ALT" => modifiers |= MOD_ALT_BIT,
            "SHIFT" => modifiers |= MOD_SHIFT_BIT,
            "WIN" | "META" | "SUPER" => modifiers |= MOD_WIN_BIT,
            _ => {
                if key_part.is_some() {
                    return Err(HotkeyError::InvalidKeybind(
                        spec.to_string(),
                        "multiple primary keys specified",
                    ));
                }
                key_part = Some(token);
            }
        }
    }

    let key = key_part.ok_or_else(|| {
        HotkeyError::InvalidKeybind(spec.to_string(), "missing primary key")
    })?;
    let vk = parse_virtual_key(key).ok_or_else(|| {
        HotkeyError::InvalidKeybind(spec.to_string(), "unsupported key name")
    })?;

    Ok(ParsedKeybind { modifiers, vk })
}

fn parse_virtual_key(key: &str) -> Option<u32> {
    let upper = key.to_ascii_uppercase();
    if let Some(num) = upper.strip_prefix('F') {
        if let Ok(n) = num.parse::<u32>() {
            if (1..=24).contains(&n) {
                // VK_F1 = 0x70
                return Some(0x70 + (n - 1));
            }
        }
    }
    if upper.len() == 1 {
        let b = upper.as_bytes()[0];
        if b.is_ascii_uppercase() || b.is_ascii_digit() {
            return Some(u32::from(b));
        }
    }
    match upper.as_str() {
        "SPACE" => Some(0x20),
        "INSERT" | "INS" => Some(0x2D),
        "DELETE" | "DEL" => Some(0x2E),
        "HOME" => Some(0x24),
        "END" => Some(0x23),
        "PGUP" | "PAGEUP" => Some(0x21),
        "PGDN" | "PAGEDOWN" => Some(0x22),
        "PAUSE" => Some(0x13),
        "PRINTSCREEN" | "PRTSC" => Some(0x2C),
        "SCROLLLOCK" => Some(0x91),
        "TILDE" | "`" | "OEM3" => Some(0xC0),
        _ => None,
    }
}

pub struct HotkeyManager {
    keybind: String,
    #[cfg(windows)]
    thread_id: u32,
    join_handle: Mutex<Option<JoinHandle<()>>>,
}

impl HotkeyManager {
    pub fn keybind(&self) -> &str {
        &self.keybind
    }

    pub fn spawn<F>(keybind: impl Into<String>, on_trigger: F) -> Result<Self, HotkeyError>
    where
        F: Fn() + Send + Sync + 'static,
    {
        let keybind = keybind.into();
        let parsed = parse_keybind(&keybind)?;
        Self::spawn_parsed(keybind, parsed, Arc::new(on_trigger))
    }

    #[cfg(windows)]
    fn spawn_parsed(
        keybind: String,
        parsed: ParsedKeybind,
        on_trigger: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, HotkeyError> {
        use std::sync::mpsc;
        use windows::Win32::System::Threading::GetCurrentThreadId;
        use windows::Win32::UI::Input::KeyboardAndMouse::{
            RegisterHotKey, UnregisterHotKey, HOT_KEY_MODIFIERS,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            GetMessageW, PeekMessageW, MSG, PM_NOREMOVE, WM_HOTKEY,
        };

        const HOTKEY_ID: i32 = 0x5052_0001; // "PR" + 1

        let (ready_tx, ready_rx) = mpsc::sync_channel::<Result<u32, String>>(1);
        let kb_label = keybind.clone();

        let handle = thread::Builder::new()
            .name("pris-hotkey".to_string())
            .spawn(move || unsafe {
                // Force creation of the thread's message queue before signaling ready
                let mut msg = MSG::default();
                let _ = PeekMessageW(&mut msg, None, 0, 0, PM_NOREMOVE);

                let tid = GetCurrentThreadId();
                if let Err(err) = RegisterHotKey(
                    None,
                    HOTKEY_ID,
                    HOT_KEY_MODIFIERS(parsed.modifiers),
                    parsed.vk,
                ) {
                    let _ = ready_tx.send(Err(err.to_string()));
                    return;
                }

                info!(keybind = %kb_label, vk = parsed.vk, "Global clip hotkey registered");
                let _ = ready_tx.send(Ok(tid));

                loop {
                    let ret = GetMessageW(&mut msg, None, 0, 0);
                    if ret.0 == -1 {
                        let err = std::io::Error::last_os_error();
                        warn!(keybind = %kb_label, "GetMessageW failed with -1: {err}");
                        break;
                    }
                    if ret.0 == 0 {
                        // WM_QUIT
                        break;
                    }
                    if msg.message == WM_HOTKEY && msg.wParam.0 as i32 == HOTKEY_ID {
                        debug!(keybind = %kb_label, "Global clip hotkey pressed");
                        on_trigger();
                    }
                }

                if let Err(err) = UnregisterHotKey(None, HOTKEY_ID) {
                    warn!(keybind = %kb_label, "Failed to unregister hotkey cleanly: {err}");
                } else {
                    debug!(keybind = %kb_label, "Global clip hotkey unregistered");
                }
            })
            .map_err(|e| HotkeyError::RegisterFailed {
                keybind: keybind.clone(),
                reason: e.to_string(),
            })?;

        let thread_id = ready_rx
            .recv()
            .map_err(|_| HotkeyError::ThreadExited)?
            .map_err(|reason| HotkeyError::RegisterFailed {
                keybind: keybind.clone(),
                reason,
            })?;

        Ok(Self {
            keybind,
            thread_id,
            join_handle: Mutex::new(Some(handle)),
        })
    }

    #[cfg(not(windows))]
    fn spawn_parsed(
        keybind: String,
        _parsed: ParsedKeybind,
        _on_trigger: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, HotkeyError> {
        let _ = &thread::current();
        warn!(keybind = %keybind, "Global hotkeys are only supported on Windows");
        Ok(Self {
            keybind,
            join_handle: Mutex::new(None),
        })
    }

    pub fn shutdown(&self) {
        let handle = match self.join_handle.lock() {
            Ok(mut guard) => guard.take(),
            Err(err) => {
                warn!(keybind = %self.keybind, "Hotkey join_handle mutex poisoned during shutdown: {err}");
                return;
            }
        };
        if let Some(handle) = handle {
            #[cfg(windows)]
            unsafe {
                use windows::Win32::Foundation::{LPARAM, WPARAM};
                use windows::Win32::UI::WindowsAndMessaging::{PostThreadMessageW, WM_QUIT};

                if let Err(err) =
                    PostThreadMessageW(self.thread_id, WM_QUIT, WPARAM(0), LPARAM(0))
                {
                    warn!("Failed to post WM_QUIT to hotkey thread: {err}");
                }
            }
            if let Err(payload) = handle.join() {
                warn!(keybind = %self.keybind, ?payload, "Hotkey thread panicked during shutdown");
            }
        }
    }
}

impl Drop for HotkeyManager {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_default_f8() {
        let kb = parse_keybind(DEFAULT_CLIP_KEYBIND).unwrap();
        assert_eq!(kb.vk, 0x77); // VK_F8
        assert_eq!(kb.modifiers, MOD_NOREPEAT_BIT);
    }

    #[test]
    fn parse_modifiers_and_case_insensitive() {
        let kb = parse_keybind("ctrl+shift+f10").unwrap();
        assert_eq!(kb.vk, 0x79); // VK_F10
        assert_eq!(
            kb.modifiers,
            MOD_NOREPEAT_BIT | MOD_CONTROL_BIT | MOD_SHIFT_BIT
        );

        let kb2 = parse_keybind("Alt + c").unwrap();
        assert_eq!(kb2.vk, u32::from(b'C'));
        assert_eq!(kb2.modifiers, MOD_NOREPEAT_BIT | MOD_ALT_BIT);
    }

    #[test]
    fn parse_rejects_invalid_keybinds() {
        assert!(parse_keybind("").is_err());
        assert!(parse_keybind("Ctrl+Shift").is_err());
        assert!(parse_keybind("F25").is_err());
        assert!(parse_keybind("A+B").is_err());
        assert!(parse_keybind("Ctrl++F8").is_err());
    }
}
