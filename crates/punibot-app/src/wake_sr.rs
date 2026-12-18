//! Hears the words "Hey PUNI" in a piece of speech, on this PC alone.
//!
//! Windows brings a speech recognizer (SAPI, "Microsoft Speech Recognizer 8.0
//! for Windows"). It knows no Vietnamese, but here it only has to tell one
//! phrase, given by its sounds, from others that sound alike: the grammar holds
//! "hey puni" in a few pronunciations, and decoys ("hey bunny", "hey puli",
//! "okay puni" …) that compete with it. A decoy that fits better wins, and
//! nothing happens. The audio is handed over from memory, so nothing leaves
//! the PC and the recognizer never opens the microphone.

use windows::core::{Interface, GUID, HSTRING, PCWSTR};
use windows::Win32::Media::Speech::{
    ISpObjectToken, ISpRecoContext, ISpRecoGrammar, ISpRecoResult, ISpRecognizer, ISpStream, SpInprocRecognizer, SpObjectToken, SpStream,
    SPEI_END_SR_STREAM, SPEI_FALSE_RECOGNITION, SPEI_RECOGNITION, SPEVENT, SPPHRASEELEMENT, SPRAF_Active, SPRAF_TopLevel, SPRS_ACTIVE,
    SPSTATEHANDLE, SPWT_LEXICAL,
};
use windows::Win32::Media::Audio::WAVEFORMATEX;
use windows::Win32::System::Com::{CoCreateInstance, CoInitializeEx, CoTaskMemFree, CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED};
use windows::Win32::UI::Shell::SHCreateMemStream;

/// `SPDFID_WaveFormatEx`
const WAVE_FORMAT: GUID = GUID::from_u128(0xc31adbae_527f_4ff5_a230_f62bb61ff70c);
/// `SPRULETRANS_WILDCARD`: any speech.
const WILDCARD: SPSTATEHANDLE = SPSTATEHANDLE(-2isize as *mut _);
const TOKENS: &str = r"SOFTWARE\Microsoft\Speech\Recognizers\Tokens";

/// "Hey PUNI", as English and Vietnamese speakers say it (SAPI phones).
const HEY: &[&str] = &["h ey", "h eh", "h ax ih"];
const PUNI: &[&str] = &["p uw n iy", "b uw n iy"];

/// What must not be taken for it: the second half of "hey …", by its sounds …
const DECOY_NAMES: &[(&str, &str)] = &[
    ("tuni", "t uw n iy"),
    ("luni", "l uw n iy"),
    ("runi", "r uw n iy"),
    ("muni", "m uw n iy"),
    ("suni", "s uw n iy"),
    ("puli", "p uw l iy"),
    ("puti", "p uw t iy"),
    ("puri", "p uw r iy"),
    ("pumi", "p uw m iy"),
    ("puna", "p uw n aa"),
    ("puno", "p uw n ow"),
    ("pino", "p iy n ow"),
    ("pini", "p iy n iy"),
    ("pani", "p aa n iy"),
    ("pony", "p ow n iy"),
    ("bunny", "b ah n iy"),
    ("penny", "p eh n iy"),
    ("bony", "b ow n iy"),
    ("johnny", "jh aa n iy"),
    ("tony", "t ow n iy"),
    ("siri", "s ih r iy"),
    ("puma", "p uw m ax"),
    ("pupil", "p y uw p ax l"),
    ("you", "y uw"),
    ("pu", "p uw"),
    ("puny", "p y uw n iy"),
];
/// … the first half of "… puni" (none with the vowel of "hey": in a noisy room
/// those cannot be told apart) …
const DECOY_CALLS: &[(&str, &str)] = &[
    ("okay", "ow k ey"),
    ("chao", "ch aw"),
    ("may", "m ay"),
    ("la", "l aa"),
    ("cho", "ch aa"),
    ("co", "k ow"),
    ("bo", "b aa"),
    ("no", "n ow"),
    ("the", "dh ax"),
    ("to", "t uw"),
    ("in", "ih n"),
];
/// … and whole words.
const DECOY_WORDS: &[&str] = &["hey", "puni", "hello", "opening", "community", "unique", "he is unique", "okay google", "alexa"];

/// What was heard in a piece of audio.
#[derive(Debug, Clone, PartialEq)]
pub struct Heard {
    /// "hey puni", or the decoy that fitted best.
    pub phrase: String,
    /// 0..1, the recognizer's own.
    pub confidence: f32,
    /// Where its words are (samples, from and to).
    pub words: Vec<(usize, usize)>,
    /// Where the phrase ends (samples).
    pub end: usize,
}

impl Heard {
    pub fn is_wake(&self) -> bool {
        self.phrase == WAKE
    }
}

pub const WAKE: &str = "hey puni";

pub struct WakeRecognizer {
    recognizer: ISpRecognizer,
    context: ISpRecoContext,
    /// Keeps its rules active.
    _grammar: ISpRecoGrammar,
}

/// The registry id of an English recognizer, if Windows has one.
fn english_token() -> Option<String> {
    use windows_sys::Win32::System::Registry::{RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ};
    let path: Vec<u16> = TOKENS.encode_utf16().chain(Some(0)).collect();
    let mut key: HKEY = std::ptr::null_mut();
    unsafe {
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &mut key) != 0 {
            return None;
        }
        let mut found = None;
        for i in 0.. {
            let mut name = [0u16; 256];
            let mut len = name.len() as u32;
            if RegEnumKeyExW(key, i, name.as_mut_ptr(), &mut len, std::ptr::null(), std::ptr::null_mut(), std::ptr::null_mut(), std::ptr::null_mut()) != 0 {
                break;
            }
            let name = String::from_utf16_lossy(&name[..len as usize]);
            // MS-1033-… is American, MS-2057-… British English.
            if name.contains("1033") || (found.is_none() && name.contains("2057")) {
                found = Some(name);
            }
        }
        RegCloseKey(key);
        found.map(|n| format!(r"HKEY_LOCAL_MACHINE\{TOKENS}\{n}"))
    }
}

/// Whether this PC has what [`WakeRecognizer`] needs.
pub fn available() -> bool {
    static HAS: std::sync::OnceLock<bool> = std::sync::OnceLock::new();
    *HAS.get_or_init(|| english_token().is_some())
}

/// The way through a rule: each word with its sounds, then the end or any speech.
unsafe fn add_path(g: &ISpRecoGrammar, start: SPSTATEHANDLE, words: &[(&str, &str)], weight: f32) -> windows::core::Result<()> {
    let end = SPSTATEHANDLE::default();
    let mut from = start;
    for (i, (word, phones)) in words.iter().enumerate() {
        let mut to = SPSTATEHANDLE::default();
        g.CreateNewState(start, &mut to)?;
        let w = if i == 0 { weight } else { 1.0 };
        g.AddWordTransition(from, to, &HSTRING::from(format!("/{word}/{word}/{phones};")), PCWSTR::null(), SPWT_LEXICAL, w, std::ptr::null())?;
        from = to;
    }
    g.AddWordTransition(from, end, PCWSTR::null(), PCWSTR::null(), SPWT_LEXICAL, 1.0, std::ptr::null())?;
    g.AddRuleTransition(from, end, WILDCARD, 1.0, std::ptr::null())
}

impl WakeRecognizer {
    /// Use it only on the thread that made it.
    pub fn new() -> Result<Self, String> {
        let token = english_token().ok_or("Windows has no English speech recognizer.")?;
        unsafe { Self::open(&token) }.map_err(|e| format!("Windows speech recognizer: {e}"))
    }

    unsafe fn open(token: &str) -> windows::core::Result<Self> {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        let recognizer: ISpRecognizer = CoCreateInstance(&SpInprocRecognizer, None, CLSCTX_INPROC_SERVER)?;
        let engine: ISpObjectToken = CoCreateInstance(&SpObjectToken, None, CLSCTX_INPROC_SERVER)?;
        engine.SetId(PCWSTR::null(), &HSTRING::from(token), false)?;
        recognizer.SetRecognizer(&engine)?;
        let context = recognizer.CreateRecoContext()?;
        context.SetNotifyWin32Event()?;
        // The event bits, with the two that SAPI wants always set.
        let events = [SPEI_RECOGNITION, SPEI_FALSE_RECOGNITION, SPEI_END_SR_STREAM].iter().fold((1u64 << 30) | (1u64 << 33), |a, e| a | (1u64 << e.0));
        context.SetInterest(events, events)?;
        let grammar = context.CreateGrammar(1)?;
        let top = (SPRAF_TopLevel.0 | SPRAF_Active.0) as u32;
        let mut wake = SPSTATEHANDLE::default();
        grammar.GetRule(&HSTRING::from("wake"), 1, top, true, &mut wake)?;
        for hey in HEY {
            for puni in PUNI {
                add_path(&grammar, wake, &[("hey", hey), ("puni", puni)], 1.0)?;
            }
        }
        let mut decoy = SPSTATEHANDLE::default();
        grammar.GetRule(&HSTRING::from("decoy"), 2, top, true, &mut decoy)?;
        for &(name, phones) in DECOY_NAMES {
            add_path(&grammar, decoy, &[("hey", "h ey"), (name, phones)], 1.0)?;
        }
        for &(call, phones) in DECOY_CALLS {
            add_path(&grammar, decoy, &[(call, phones), ("puni", "p uw n iy")], 0.1)?;
        }
        for words in DECOY_WORDS {
            let pronounced = if *words == "puni" { "/puni/puni/p uw n iy;" } else { words };
            let separators = if *words == "puni" { HSTRING::new() } else { HSTRING::from(" ") };
            let sep = if *words == "puni" { PCWSTR::null() } else { PCWSTR(separators.as_ptr()) };
            let mut to = SPSTATEHANDLE::default();
            grammar.CreateNewState(decoy, &mut to)?;
            grammar.AddWordTransition(decoy, to, &HSTRING::from(pronounced), sep, SPWT_LEXICAL, 1.0, std::ptr::null())?;
            grammar.AddWordTransition(to, SPSTATEHANDLE::default(), PCWSTR::null(), PCWSTR::null(), SPWT_LEXICAL, 1.0, std::ptr::null())?;
            // "Hey" begins the call itself: with any speech behind it, it would always fit.
            if *words != "hey" {
                grammar.AddRuleTransition(to, SPSTATEHANDLE::default(), WILDCARD, 1.0, std::ptr::null())?;
            }
        }
        grammar.Commit(0)?;
        grammar.SetRuleState(PCWSTR::null(), std::ptr::null_mut(), SPRS_ACTIVE)?;
        Ok(Self { recognizer, context, _grammar: grammar })
    }

    /// What is said in 16 kHz mono speech, as far as this grammar goes. Give it
    /// cleaned sound (`crate::clean`) with about a quarter of a second of the
    /// room before the voice.
    pub fn hear(&self, samples: &[i16]) -> Option<Heard> {
        unsafe { self.run(samples) }.ok().flatten()
    }

    unsafe fn run(&self, samples: &[i16]) -> windows::core::Result<Option<Heard>> {
        // Some silence after it, so the recognizer sees the end. None before it: it
        // measures the room's noise there, and must get the real thing.
        let mut padded = samples.to_vec();
        padded.resize(samples.len() + 8000, 0);
        let bytes = std::slice::from_raw_parts(padded.as_ptr() as *const u8, padded.len() * 2);
        let Some(memory) = SHCreateMemStream(Some(bytes)) else { return Ok(None) };
        let stream: ISpStream = CoCreateInstance(&SpStream, None, CLSCTX_INPROC_SERVER)?;
        let format = WAVEFORMATEX { wFormatTag: 1, nChannels: 1, nSamplesPerSec: 16_000, nAvgBytesPerSec: 32_000, nBlockAlign: 2, wBitsPerSample: 16, cbSize: 0 };
        stream.SetBaseStream(&memory, &WAVE_FORMAT, &format)?;
        self.recognizer.SetInput(&stream, true)?;
        let mut first: Option<Heard> = None;
        let began = std::time::Instant::now();
        'stream: while began.elapsed().as_secs() < 5 {
            let _ = self.context.WaitForNotifyEvent(200);
            loop {
                let mut event = SPEVENT::default();
                let mut n = 0u32;
                if self.context.GetEvents(1, &mut event, &mut n).is_err() || n == 0 {
                    break;
                }
                let id = event._bitfield & 0xffff;
                if id == SPEI_END_SR_STREAM.0 {
                    break 'stream;
                }
                if id != SPEI_RECOGNITION.0 && id != SPEI_FALSE_RECOGNITION.0 {
                    continue;
                }
                let result = ISpRecoResult::from_raw(event.lParam.0 as *mut _);
                let phrase = result.GetPhrase()?;
                let base = &(*phrase).Base;
                if !base.pElements.is_null() && base.Rule.ulCountOfElements > 0 {
                    let words: &[SPPHRASEELEMENT] = std::slice::from_raw_parts(base.pElements, base.Rule.ulCountOfElements as usize);
                    let named: Vec<(String, &SPPHRASEELEMENT)> = words
                        .iter()
                        .map(|w| (w.pszDisplayText.to_string().unwrap_or_default(), w))
                        .filter(|(t, _)| !t.is_empty() && t != "...")
                        .collect();
                    if let Some((_, last)) = named.last() {
                        let at = |bytes: u32| (bytes as usize + base.ullAudioStreamPosition as usize) / 2;
                        let end = at(last.ulAudioStreamOffset + last.ulAudioSizeBytes);
                        let heard = Heard {
                            phrase: named.iter().map(|(t, _)| t.as_str()).collect::<Vec<_>>().join(" "),
                            // The weakest word decides: "hey" alone is in many sentences.
                            confidence: named.iter().map(|(_, w)| w.SREngineConfidence).fold(1.0, f32::min).max(0.0),
                            words: named.iter().map(|(_, w)| (at(w.ulAudioStreamOffset).min(samples.len()), at(w.ulAudioStreamOffset + w.ulAudioSizeBytes).min(samples.len()))).collect(),
                            end: end.min(samples.len()),
                        };
                        // The call may come after other talk: it counts wherever it is.
                        let better = match &first {
                            None => true,
                            Some(f) => heard.is_wake() && (!f.is_wake() || heard.confidence > f.confidence),
                        };
                        if better {
                            first = Some(heard);
                        }
                    }
                }
                CoTaskMemFree(Some(phrase as *const _));
            }
        }
        Ok(first)
    }
}
