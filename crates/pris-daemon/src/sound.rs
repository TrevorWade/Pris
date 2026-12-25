use std::path::Path;
use tracing::debug;

/// Play a lightweight, non-blocking audio cue indicating a clip was saved.
///
/// Uses `PlaySoundW` asynchronously (`SND_ASYNC | SND_NODEFAULT`). If a custom
/// `.wav` file is provided and exists, it is played; otherwise the Windows
/// `"SystemNotification"` alias is used, falling back to `MessageBeep(MB_OK)`.
pub fn play_clip_saved_cue(custom_wav: Option<&Path>) {
    #[cfg(windows)]
    {
        use std::ffi::OsStr;
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::Media::Audio::{
            PlaySoundW, SND_ALIAS, SND_ASYNC, SND_FILENAME, SND_NODEFAULT,
        };
        use windows::Win32::System::Diagnostics::Debug::MessageBeep;
        use windows::Win32::UI::WindowsAndMessaging::MB_OK;

        let played = if let Some(path) = custom_wav.filter(|p| p.is_file()) {
            let wide: Vec<u16> = path
                .as_os_str()
                .encode_wide()
                .chain(std::iter::once(0))
                .collect();
            unsafe {
                PlaySoundW(
                    PCWSTR(wide.as_ptr()),
                    None,
                    SND_FILENAME | SND_ASYNC | SND_NODEFAULT,
                )
                .as_bool()
            }
        } else {
            false
        };

        if played {
            debug!("Played custom clip-saved WAV cue");
            return;
        }

        let alias: Vec<u16> = OsStr::new("SystemNotification")
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        let alias_ok = unsafe {
            PlaySoundW(
                PCWSTR(alias.as_ptr()),
                None,
                SND_ALIAS | SND_ASYNC | SND_NODEFAULT,
            )
            .as_bool()
        };

        if alias_ok {
            debug!("Played SystemNotification clip-saved cue");
            return;
        }

        unsafe {
            let _ = MessageBeep(MB_OK);
        }
        debug!("Played MessageBeep fallback clip-saved cue");
    }

    #[cfg(not(windows))]
    {
        let _ = custom_wav;
        debug!("Audio cue skipped on non-Windows platform");
    }
}

pub fn play_clip_saved_cue_default() {
    play_clip_saved_cue(None);
}
