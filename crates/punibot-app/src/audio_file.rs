//! Plays audio files that appear in a chat, with what Windows has (MCI): one at
//! a time. Only for the UI thread, which MCI wants to see again each time.

use std::cell::RefCell;

thread_local! {
    static PLAYING: RefCell<Option<String>> = const { RefCell::new(None) };
}

/// Whether the file is something to listen to.
pub fn is_audio(path: &str) -> bool {
    let ext = std::path::Path::new(path).extension().map(|e| e.to_string_lossy().to_ascii_lowercase()).unwrap_or_default();
    matches!(ext.as_str(), "mp3" | "wav" | "m4a" | "wma" | "aac" | "flac")
}

#[cfg(windows)]
fn mci(command: &str) -> Option<String> {
    use windows_sys::Win32::Media::Multimedia::mciSendStringW;
    let wide: Vec<u16> = command.encode_utf16().chain(Some(0)).collect();
    let mut out = [0u16; 128];
    let r = unsafe { mciSendStringW(wide.as_ptr(), out.as_mut_ptr(), out.len() as u32, std::ptr::null_mut()) };
    (r == 0).then(|| String::from_utf16_lossy(&out[..out.iter().position(|c| *c == 0).unwrap_or(0)]))
}

#[cfg(not(windows))]
fn mci(_: &str) -> Option<String> {
    None
}

/// Starts the file (and stops another). `false`: Windows cannot play it.
pub fn play(path: &str) -> bool {
    stop();
    // A quote cannot be in a Windows file name, but it could end the command's.
    if path.contains('"') || mci(&format!("open \"{path}\" type mpegvideo alias puni_file")).is_none() {
        return false;
    }
    if mci("play puni_file").is_none() {
        mci("close puni_file");
        return false;
    }
    PLAYING.with_borrow_mut(|p| *p = Some(path.to_string()));
    true
}

pub fn stop() {
    if PLAYING.take().is_some() {
        mci("close puni_file");
    }
}

/// Whether this file plays now; one that came to its end is closed.
pub fn is_playing(path: &str) -> bool {
    if !PLAYING.with_borrow(|p| p.as_deref() == Some(path)) {
        return false;
    }
    if mci("status puni_file mode").is_some_and(|m| m != "stopped") {
        return true;
    }
    stop();
    false
}

/// Whether any file plays now.
pub fn plays() -> bool {
    PLAYING.with_borrow(|p| p.clone()).is_some_and(|p| is_playing(&p))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn audio_is_known_by_its_name() {
        assert!(is_audio(r"C:\a b\Chuyện cười.MP3") && is_audio("x.wav"));
        assert!(!is_audio("x.exe") && !is_audio("mp3"));
    }

    /// `PUNI_PLAY=<file>`: plays it for real, silently.
    #[test]
    #[ignore]
    fn play_a_file() {
        let Ok(f) = std::env::var("PUNI_PLAY") else { return println!("skipped: set PUNI_PLAY") };
        assert!(play(&f) && is_playing(&f));
        // The test need not be heard.
        mci("setaudio puni_file volume to 0");
        let t = std::time::Instant::now();
        while is_playing(&f) && t.elapsed().as_secs() < 20 {
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        println!("played for {:?}", t.elapsed());
        assert!(t.elapsed().as_millis() > 300 && !is_playing(&f));
        assert!(!play(r"C:\not\there.mp3"));
    }
}
