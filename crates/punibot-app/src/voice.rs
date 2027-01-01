//! The microphone.
//!
//! [`Mic`] keeps the default microphone open (Win32 `waveIn`, 16 kHz, mono,
//! 16-bit PCM) on a worker thread and remembers the last seconds, so "Hey
//! PUNI" can be listened for all the time (`crate::wake`) and a recording can
//! begin a little before it was asked for: no first syllable is lost.
//! [`Recorder`] is a stretch of it with speech and quiet counted
//! ([`SpeechDetector`]); [`transcribe`] cleans a piece up and sends it to the
//! transcription provider chosen in the user's settings (`tools.transcription`).

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use punibot_core::state::AppState;

pub const SAMPLE_RATE: u32 = 16_000;
/// Recording stops by itself after this long; the audio so far is kept.
pub const MAX_DURATION: Duration = Duration::from_secs(300);
/// Sound remembered while nothing records.
const REMEMBER: usize = SAMPLE_RATE as usize * 12;
/// What recognizers get before and after the voice.
const EDGE: usize = SAMPLE_RATE as usize / 4;

/// Builds a canonical 44-byte-header PCM WAV file from 16-bit samples.
pub fn wav_from_pcm16(samples: &[i16], sample_rate: u32, channels: u16) -> Vec<u8> {
    let data_len = (samples.len() * 2) as u32;
    let block_align = channels * 2;
    let mut out = Vec::with_capacity(44 + data_len as usize);
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&(36 + data_len).to_le_bytes());
    out.extend_from_slice(b"WAVE");
    out.extend_from_slice(b"fmt ");
    out.extend_from_slice(&16u32.to_le_bytes()); // fmt chunk size
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&channels.to_le_bytes());
    out.extend_from_slice(&sample_rate.to_le_bytes());
    out.extend_from_slice(&(sample_rate * block_align as u32).to_le_bytes()); // byte rate
    out.extend_from_slice(&block_align.to_le_bytes());
    out.extend_from_slice(&16u16.to_le_bytes()); // bits per sample
    out.extend_from_slice(b"data");
    out.extend_from_slice(&data_len.to_le_bytes());
    for s in samples {
        out.extend_from_slice(&s.to_le_bytes());
    }
    out
}

/// Loudness of a block of samples for a live meter: RMS in dBFS mapped from
/// -60 dB (0.0) to 0 dB (1.0), so normal speech sits around the middle.
pub fn level_of(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
    let rms = (sum / samples.len() as f64).sqrt() / 32768.0;
    if rms <= 0.0 {
        return 0.0;
    }
    let db = 20.0 * rms.log10();
    ((db + 60.0) / 60.0).clamp(0.0, 1.0) as f32
}

/// Transcribes 16 kHz speech with the provider from the user's settings
/// (`tools.transcription`), or with ElevenLabs Scribe when that provider has no
/// key but an ElevenLabs sign-in is there. The sound is brought to a good level
/// first and silence at its ends is cut off. Call it from the Tokio runtime
/// (`rt.spawn`), never on the UI thread.
pub async fn transcribe(state: &AppState, samples: Vec<i16>) -> Result<String, String> {
    let wav = prepare(samples);
    let cfg = state.config.read().await.clone();
    let text = if punibot_core::media_ai::transcription_key_set(&cfg) || !punibot_core::tts::has_credentials(&cfg.tts) {
        punibot_core::media_ai::transcribe_audio_bytes(&state.http, &cfg, "voice.wav", "audio/wav", wav).await.map_err(|e| {
            if e.contains("no API key") {
                format!("{e} Add a key for it, or sign in to ElevenLabs in Settings, Voice.")
            } else {
                e
            }
        })?
    } else {
        // A few words are easily taken for another language: say which one it is.
        let chosen = cfg.tools.transcription.language.clone().filter(|l| !l.trim().is_empty());
        let language = chosen.or_else(|| punibot_core::island::ui_vi().then(|| "vi".to_string()));
        punibot_core::tts::transcribe(&state.http, &cfg.tts, wav, "voice.wav", "audio/wav", language.as_deref()).await?
    };
    Ok(text.trim().to_string())
}

/// Cuts silence off both ends, takes out rumble and steady noise when there is
/// a lot of it, and brings the voice to a good level.
fn prepare(samples: Vec<i16>) -> Vec<u8> {
    let frame = |c: &[i16]| (c.iter().map(|&s| (s as f32).powi(2)).sum::<f32>() / c.len().max(1) as f32).sqrt();
    let loud: Vec<f32> = samples.chunks(320).map(frame).collect();
    let mut sorted = loud.clone();
    sorted.sort_by(f32::total_cmp);
    let room = sorted.get(sorted.len() / 10).copied().unwrap_or(0.0);
    let voice = sorted.get(sorted.len() * 9 / 10).copied().unwrap_or(0.0);
    let gate = (room * 2.0).min(voice * 0.25).max(8.0);
    let first = loud.iter().position(|l| *l > gate).unwrap_or(0) * 320;
    let last = loud.iter().rposition(|l| *l > gate).map_or(samples.len(), |i| (i + 1) * 320);
    let (a, b) = (first.saturating_sub(EDGE), (last + EDGE).min(samples.len()));
    let mut kept = samples[a.min(b)..b].to_vec();
    // Recognizers cope with some noise better than with a filter; a lot of it they do not.
    if room > voice * 0.16 {
        kept = crate::clean::denoise(&kept);
    }
    crate::clean::set_level(&mut kept, 2800.0);
    wav_from_pcm16(&kept, SAMPLE_RATE, 1)
}

struct Kept {
    sound: VecDeque<i16>,
    /// The position of `sound`'s first sample since the microphone was opened.
    from: u64,
    /// A recording needs everything from here on.
    keep: Option<u64>,
}

struct Shared {
    /// `f32` bits of the latest block's [`level_of`].
    level: AtomicU32,
    /// Milliseconds of speech heard since a recording began, and of quiet since the last speech.
    voiced_ms: AtomicU32,
    quiet_ms: AtomicU32,
    stop: AtomicBool,
    kept: Mutex<Kept>,
    /// Why the microphone stopped.
    error: Mutex<Option<String>>,
    /// How loud the user speaks (dBFS, `f32` bits), for a recording that begins; NaN: not known.
    expect_db: AtomicU32,
    /// The device sent something else than pure zeros.
    alive: AtomicBool,
    /// Takes out the offset and rumble below a voice.
    high_pass: Mutex<crate::clean::HighPass>,
}

impl Shared {
    /// New sound from the device.
    fn take_in(&self, block: &[i16], vad: &mut SpeechDetector) {
        // Windows hands out pure zeros when microphone access is blocked.
        if block.iter().any(|&s| s != 0) {
            self.alive.store(true, Ordering::Relaxed);
        }
        let block = &self.high_pass.lock().unwrap().run(block)[..];
        self.level.store(level_of(block).to_bits(), Ordering::Relaxed);
        let expected = f32::from_bits(self.expect_db.swap(f32::NAN.to_bits(), Ordering::Relaxed));
        if !expected.is_nan() {
            vad.expect(expected);
        }
        vad.feed(block, |kind| count_frame(self, kind));
        let mut k = self.kept.lock().unwrap();
        k.sound.extend(block);
        let end = k.from + k.sound.len() as u64;
        let oldest = end.saturating_sub(REMEMBER as u64).min(k.keep.unwrap_or(u64::MAX));
        if oldest > k.from + SAMPLE_RATE as u64 {
            let n = (oldest - k.from) as usize;
            k.sound.drain(..n);
            k.from = oldest;
        }
    }
}

/// Tells speech from noise with Earshot (a small voice-activity network, any
/// language, robust to room noise), 16 ms at a time at 16 kHz.
pub struct SpeechDetector {
    vad: earshot::Detector,
    pending: Vec<i16>,
    /// The level of the voice heard so far (dBFS; follows its louder parts), `None` before any.
    voice_db: Option<f32>,
    /// The level of the room between words (dBFS), `None` before any.
    noise_db: Option<f32>,
    /// Milliseconds since the network last heard a voice.
    since_voice_ms: u32,
    /// Frames since the voice was last about as loud as it is.
    since_loud: u32,
}

/// What one 16 ms frame holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Frame {
    /// A voice, by the network.
    Voice,
    /// A voice, but much quieter than the one speaking to PUNI: a television,
    /// somebody else in the room. For PUNI that is a pause.
    Far,
    /// No voice by the network, but nearly as loud as the voice, shortly
    /// after it (a quiet word, the end of a sentence): not a pause yet.
    Sound,
    Quiet,
}

/// A voice this much quieter (at its loudest within `FAR_HOLD` frames) is another one.
const FAR_UNDER_VOICE_DB: f32 = 10.0;
const FAR_HOLD: u32 = 12;
/// Within this much of the voice's level keeps a sentence going …
const SOUND_UNDER_VOICE_DB: f32 = 12.0;
/// … when it is also this much louder than the room.
const SOUND_OVER_NOISE_DB: f32 = 6.0;
/// … for at most this long after the last voice (music or a TV must not keep it open).
const SOUND_KEEPS_MS: u32 = 1500;

impl SpeechDetector {
    pub fn new() -> Self {
        Self { vad: earshot::Detector::default(), pending: Vec::with_capacity(earshot::FRAME_SIZE * 2), voice_db: None, noise_db: None, since_voice_ms: u32::MAX / 2, since_loud: u32::MAX / 2 }
    }

    fn frame_db(frame: &[i16]) -> f32 {
        let sum: f64 = frame.iter().map(|&s| (s as f64) * (s as f64)).sum();
        let rms = (sum / frame.len().max(1) as f64).sqrt() / 32768.0;
        if rms <= 1e-7 { -140.0 } else { (20.0 * rms.log10()) as f32 }
    }

    /// A recording begins: the voice to listen to is about this loud (dBFS;
    /// infinite: not known), however loud others were before.
    pub fn expect(&mut self, db: f32) {
        self.voice_db = db.is_finite().then_some(db);
        self.since_loud = u32::MAX / 2;
        self.since_voice_ms = u32::MAX / 2;
    }

    /// Feeds 16 kHz samples and calls `on_frame` for each completed 16 ms
    /// frame (a partial frame waits for the next call).
    pub fn feed(&mut self, samples: &[i16], mut on_frame: impl FnMut(Frame)) {
        self.pending.extend_from_slice(samples);
        let mut start = 0;
        while self.pending.len() - start >= earshot::FRAME_SIZE {
            let frame = &self.pending[start..start + earshot::FRAME_SIZE];
            let db = Self::frame_db(frame);
            let heard = self.vad.predict(frame).is_voice();
            let loud = self.voice_db.is_none_or(|v| db > v - FAR_UNDER_VOICE_DB);
            self.since_loud = if heard && loud { 0 } else { self.since_loud.saturating_add(1) };
            let kind = if heard && self.since_loud > FAR_HOLD {
                self.since_voice_ms = self.since_voice_ms.saturating_add(FRAME_MS);
                Frame::Far
            } else if heard {
                self.since_voice_ms = 0;
                // The network also calls the silence right around words a voice: only frames
                // with sound in them tell how loud the voice is.
                if db > -65.0 {
                    self.voice_db = Some(match self.voice_db {
                        Some(v) if db > v => v + (db - v) * 0.2,
                        // Only the voice itself makes it lower, and slowly.
                        Some(v) if db > v - FAR_UNDER_VOICE_DB => v + (db - v) * 0.02,
                        Some(v) => v,
                        None => db,
                    });
                }
                Frame::Voice
            } else {
                self.since_voice_ms = self.since_voice_ms.saturating_add(FRAME_MS);
                // Digital silence (a muted line) says nothing about the room.
                if db > -90.0 {
                    self.noise_db = Some(match self.noise_db {
                        Some(n) => n + (db - n) * 0.05,
                        None => db,
                    });
                }
                let near_voice = self.voice_db.is_some_and(|v| db > v - SOUND_UNDER_VOICE_DB);
                let over_noise = self.noise_db.is_none_or(|n| db > n + SOUND_OVER_NOISE_DB);
                if self.since_voice_ms <= SOUND_KEEPS_MS && near_voice && over_noise {
                    Frame::Sound
                } else {
                    Frame::Quiet
                }
            };
            on_frame(kind);
            start += earshot::FRAME_SIZE;
        }
        self.pending.drain(..start);
    }
}

/// Counts a frame into the recorder's speech and quiet times.
fn count_frame(shared: &Shared, kind: Frame) {
    match kind {
        Frame::Voice => {
            shared.voiced_ms.fetch_add(FRAME_MS, Ordering::Relaxed);
            shared.quiet_ms.store(0, Ordering::Relaxed);
        }
        Frame::Sound => shared.quiet_ms.store(0, Ordering::Relaxed),
        Frame::Quiet | Frame::Far => {
            shared.quiet_ms.fetch_add(FRAME_MS, Ordering::Relaxed);
        }
    }
}

/// Milliseconds in one [`SpeechDetector`] frame.
const FRAME_MS: u32 = (earshot::FRAME_SIZE as u32 * 1000) / SAMPLE_RATE;

/// The open microphone. Dropping the last `Arc` of it lets the device go.
pub struct Mic {
    shared: Arc<Shared>,
}

impl Mic {
    /// Opens the default microphone. Fails at once with a readable message when
    /// there is none or it cannot be opened.
    pub fn open() -> Result<Arc<Mic>, String> {
        let shared = Arc::new(Shared {
            level: AtomicU32::new(0),
            voiced_ms: AtomicU32::new(0),
            quiet_ms: AtomicU32::new(0),
            stop: AtomicBool::new(false),
            kept: Mutex::new(Kept { sound: VecDeque::new(), from: 0, keep: None }),
            error: Mutex::new(None),
            expect_db: AtomicU32::new(f32::NAN.to_bits()),
            alive: AtomicBool::new(false),
            high_pass: Default::default(),
        });
        let (ready_tx, ready_rx) = std::sync::mpsc::channel();
        let worker = shared.clone();
        std::thread::Builder::new()
            .name("puni-mic".into())
            .spawn(move || {
                #[cfg(debug_assertions)]
                if let Ok(wav) = std::env::var("PUNIBOT_DEV_MIC_WAV") {
                    return fake_capture(&worker, ready_tx, &wav);
                }
                capture(&worker, ready_tx)
            })
            .map_err(|e| format!("Cannot start recording: {e}"))?;
        ready_rx.recv().unwrap_or_else(|_| Err("Cannot start recording.".into()))?;
        Ok(Arc::new(Mic { shared }))
    }

    /// Samples heard since it was opened.
    pub fn now(&self) -> u64 {
        let k = self.shared.kept.lock().unwrap();
        k.from + k.sound.len() as u64
    }

    /// The sound from a position on, with the position it really begins at
    /// (later than asked when it is no longer remembered).
    pub fn read(&self, from: u64) -> (u64, Vec<i16>) {
        let k = self.shared.kept.lock().unwrap();
        let a = (from.max(k.from) - k.from) as usize;
        (from.max(k.from), k.sound.range(a.min(k.sound.len())..).copied().collect())
    }

    /// Why it no longer hears anything, if so (it was unplugged …).
    pub fn error(&self) -> Option<String> {
        self.shared.error.lock().unwrap().clone()
    }
}

#[cfg(test)]
impl Mic {
    /// A microphone without a device, for tests.
    pub fn pretend() -> Arc<Mic> {
        Arc::new(Mic {
            shared: Arc::new(Shared {
                level: AtomicU32::new(0),
                voiced_ms: AtomicU32::new(0),
                quiet_ms: AtomicU32::new(0),
                stop: AtomicBool::new(false),
                kept: Mutex::new(Kept { sound: VecDeque::new(), from: 0, keep: None }),
                error: Mutex::new(None),
                expect_db: AtomicU32::new(f32::NAN.to_bits()),
                alive: AtomicBool::new(false),
                high_pass: Default::default(),
            }),
        })
    }

    /// It hears `ms` of sound; speech and quiet are counted as told.
    pub fn hear(&self, ms: u32, voiced_ms: u32, quiet_ms: u32) {
        let block = vec![7i16; SAMPLE_RATE as usize / 1000 * ms as usize];
        for b in block.chunks(800) {
            self.shared.take_in(b, &mut SpeechDetector::new());
        }
        self.shared.voiced_ms.store(voiced_ms, Ordering::Relaxed);
        self.shared.quiet_ms.store(quiet_ms, Ordering::Relaxed);
    }

    /// It is unplugged, and there is no other one.
    pub fn unplug(&self) {
        *self.shared.error.lock().unwrap() = Some("No microphone found.".into());
    }
}

impl Drop for Mic {
    fn drop(&mut self) {
        // The worker notices within ~50 ms and releases the device.
        self.shared.stop.store(true, Ordering::SeqCst);
    }
}

/// A recording: the microphone's sound from some moment on.
pub struct Recorder {
    mic: Arc<Mic>,
    from: u64,
    started: Instant,
}

impl Recorder {
    /// Records from the position `from` of the microphone (now when `None`).
    /// `voice_db`: how loud the user speaks, when that is known.
    pub fn start(mic: Arc<Mic>, from: Option<u64>, voice_db: Option<f32>) -> Recorder {
        mic.shared.expect_db.store(voice_db.unwrap_or(f32::INFINITY).to_bits(), Ordering::Relaxed);
        let from = from.unwrap_or_else(|| mic.now());
        mic.shared.kept.lock().unwrap().keep = Some(from);
        mic.shared.voiced_ms.store(0, Ordering::Relaxed);
        mic.shared.quiet_ms.store(0, Ordering::Relaxed);
        Recorder { mic, from, started: Instant::now() }
    }

    /// Current input loudness, 0..1 (for a live meter; repaint ~10 times a second).
    pub fn level(&self) -> f32 {
        f32::from_bits(self.mic.shared.level.load(Ordering::Relaxed))
    }

    /// Time since recording started.
    pub fn elapsed(&self) -> Duration {
        self.started.elapsed()
    }

    /// Speech heard since the recording began.
    pub fn voiced(&self) -> Duration {
        Duration::from_millis(self.mic.shared.voiced_ms.load(Ordering::Relaxed) as u64)
    }

    /// Quiet since the last speech (or since the start).
    pub fn quiet(&self) -> Duration {
        Duration::from_millis(self.mic.shared.quiet_ms.load(Ordering::Relaxed) as u64)
    }

    /// `true` once [`MAX_DURATION`] is reached.
    pub fn is_full(&self) -> bool {
        self.started.elapsed() >= MAX_DURATION
    }

    /// Where the recording begins, in the microphone's positions.
    pub fn from(&self) -> u64 {
        self.from
    }

    /// Why the microphone hears nothing any more, if so: the counted quiet stands
    /// still then, and no pause ends the recording.
    pub fn error(&self) -> Option<String> {
        self.mic.error()
    }

    /// The sound from a position of the microphone until now, and where it ends.
    /// It is kept until it was [`Recorder::understood`]: a piece that could not
    /// be transcribed is asked for again. (Of a microphone that has gone it is
    /// what was heard before.)
    pub fn take(&self, from: u64) -> Result<(Vec<i16>, u64), String> {
        let (at, samples) = self.mic.read(from.max(self.from));
        let end = at + samples.len() as u64;
        if samples.len() >= SAMPLE_RATE as usize / 2 && !self.mic.shared.alive.load(Ordering::Relaxed) {
            return Err(PRIVACY_HINT_SILENT.into());
        }
        Ok((samples, end))
    }

    /// The words up to here are known: their sound is not needed any more.
    pub fn understood(&self, upto: u64) {
        self.mic.shared.kept.lock().unwrap().keep = Some(upto.saturating_sub(SAMPLE_RATE as u64));
    }
}

#[cfg(test)]
impl Recorder {
    /// As if it had run for as long as it may.
    pub fn fill(&mut self) {
        self.started = self.started.checked_sub(MAX_DURATION).expect("the PC has run for five minutes");
    }
}

impl Drop for Recorder {
    fn drop(&mut self) {
        self.mic.shared.kept.lock().unwrap().keep = None;
    }
}

const PRIVACY_HINT_SILENT: &str = "The microphone sent only silence. Check that it is not muted, and that \
    Windows Settings > Privacy > Microphone allows desktop apps to use it.";

/// Debug builds: `PUNIBOT_DEV_MIC_WAV=<16 kHz mono WAV>` stands in for the
/// microphone. The first one opened plays the file in real time, then it (and
/// every later one) hears silence; detectors and the level meter run as usual.
#[cfg(debug_assertions)]
fn fake_capture(shared: &Shared, ready: std::sync::mpsc::Sender<Result<(), String>>, wav: &str) {
    static PLAYED: AtomicBool = AtomicBool::new(false);
    let source: Vec<i16> = if PLAYED.swap(true, Ordering::SeqCst) {
        Vec::new()
    } else {
        std::fs::read(wav).map(|b| b.get(44..).unwrap_or_default().chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect()).unwrap_or_default()
    };
    let _ = ready.send(Ok(()));
    let mut vad = SpeechDetector::new();
    let block = SAMPLE_RATE as usize / 20;
    let mut pos = 0;
    let began = Instant::now();
    while !shared.stop.load(Ordering::SeqCst) {
        std::thread::sleep(Duration::from_millis(20));
        while pos < (began.elapsed().as_millis() as usize * SAMPLE_RATE as usize / 1000) {
            // The faintest noise: pure zeros would look like a blocked microphone.
            let chunk: Vec<i16> = (0..block).map(|i| source.get(pos + i).copied().unwrap_or(((pos + i) % 3) as i16 - 1)).collect();
            pos += block;
            shared.take_in(&chunk, &mut vad);
        }
    }
}

#[cfg(not(windows))]
fn capture(_shared: &Shared, ready: std::sync::mpsc::Sender<Result<(), String>>) {
    let _ = ready.send(Err("Voice input is only available on Windows.".to_string()));
}

#[cfg(windows)]
fn capture(shared: &Shared, ready: std::sync::mpsc::Sender<Result<(), String>>) {
    let mut vad = SpeechDetector::new();
    match win::Device::open() {
        Ok(dev) => {
            let _ = ready.send(Ok(()));
            let mut left = dev.run(shared, &mut vad);
            // Opened again when it went silent, or now and then to follow the
            // default microphone (a headset was plugged in).
            while left != win::Left::Asked {
                let retry = win::Device::open();
                match retry {
                    Ok(dev) => left = dev.run(shared, &mut vad),
                    Err(e) => {
                        *shared.error.lock().unwrap() = Some(e);
                        return;
                    }
                }
            }
        }
        Err(e) => {
            let _ = ready.send(Err(e));
        }
    }
}

#[cfg(windows)]
mod win {
    use super::{Shared, SpeechDetector, SAMPLE_RATE};
    use std::sync::atomic::Ordering;
    use std::time::{Duration, Instant};
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Media::Audio::{
        waveInAddBuffer, waveInClose, waveInGetErrorTextW, waveInGetNumDevs, waveInOpen, waveInPrepareHeader,
        waveInReset, waveInStart, waveInUnprepareHeader, CALLBACK_EVENT, HWAVEIN, WAVEFORMATEX, WAVEHDR,
        WAVE_FORMAT_PCM, WAVE_MAPPER, WHDR_DONE,
    };
    use windows_sys::Win32::Media::{MMSYSERR_ALLOCATED, MMSYSERR_BADDEVICEID, MMSYSERR_NODRIVER, MMSYSERR_NOERROR};
    use windows_sys::Win32::System::Threading::{CreateEventW, WaitForSingleObject};

    const BUFFERS: usize = 8;
    /// 50 ms per buffer.
    const BUFFER_SAMPLES: usize = SAMPLE_RATE as usize / 20;
    /// A microphone that sends nothing for this long is gone (unplugged, or the PC slept).
    const STALLED: Duration = Duration::from_secs(3);
    /// How often the default microphone is looked up again while nobody speaks.
    const REOPEN: Duration = Duration::from_secs(600);

    /// Why [`Device::run`] ended.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum Left {
        Asked,
        Stalled,
        Reopen,
    }
    const HDR_SIZE: u32 = std::mem::size_of::<WAVEHDR>() as u32;

    const NO_MIC: &str = "No microphone found. Plug one in, or enable it in Windows Settings > System > Sound.";

    /// `WAVEHDR` is declared `packed(1)`; this wrapper keeps every field naturally
    /// aligned so the flags the driver writes can be read with `read_volatile`.
    #[repr(C, align(8))]
    struct Hdr(WAVEHDR);

    fn mm_error_text(code: u32) -> String {
        let mut buf = [0u16; 256];
        let r = unsafe { waveInGetErrorTextW(code, buf.as_mut_ptr(), buf.len() as u32) };
        if r == MMSYSERR_NOERROR {
            let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
            String::from_utf16_lossy(&buf[..end])
        } else {
            format!("error {code}")
        }
    }

    fn open_error(code: u32) -> String {
        match code {
            MMSYSERR_BADDEVICEID | MMSYSERR_NODRIVER => NO_MIC.into(),
            MMSYSERR_ALLOCATED => "The microphone is being used by another program.".into(),
            _ => format!(
                "Cannot open the microphone ({}). Check that Windows Settings > Privacy > Microphone \
                 allows desktop apps to use it.",
                mm_error_text(code)
            ),
        }
    }

    pub struct Device {
        handle: HWAVEIN,
        event: HANDLE,
        hdrs: Vec<Box<Hdr>>,
        bufs: Vec<Vec<i16>>,
    }

    impl Device {
        pub fn open() -> Result<Device, String> {
            unsafe {
                if waveInGetNumDevs() == 0 {
                    return Err(NO_MIC.into());
                }
                let event = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
                if event.is_null() {
                    return Err("Cannot start recording (CreateEvent failed).".into());
                }
                let fmt = WAVEFORMATEX {
                    wFormatTag: WAVE_FORMAT_PCM as u16,
                    nChannels: 1,
                    nSamplesPerSec: SAMPLE_RATE,
                    nAvgBytesPerSec: SAMPLE_RATE * 2,
                    nBlockAlign: 2,
                    wBitsPerSample: 16,
                    cbSize: 0,
                };
                let mut handle: HWAVEIN = std::ptr::null_mut();
                let r = waveInOpen(&mut handle, WAVE_MAPPER, &fmt, event as usize, 0, CALLBACK_EVENT);
                if r != MMSYSERR_NOERROR {
                    CloseHandle(event);
                    return Err(open_error(r));
                }
                let mut dev = Device { handle, event, hdrs: Vec::new(), bufs: Vec::new() };
                for _ in 0..BUFFERS {
                    let mut buf = vec![0i16; BUFFER_SAMPLES];
                    let mut hdr: Box<Hdr> = Box::new(Hdr(std::mem::zeroed()));
                    hdr.0.lpData = buf.as_mut_ptr() as *mut u8;
                    hdr.0.dwBufferLength = (BUFFER_SAMPLES * 2) as u32;
                    dev.bufs.push(buf); // moving the Vec keeps its heap buffer in place
                    let p = &mut hdr.0 as *mut WAVEHDR;
                    dev.hdrs.push(hdr);
                    let r = waveInPrepareHeader(handle, p, HDR_SIZE);
                    if r != MMSYSERR_NOERROR {
                        dev.hdrs.pop();
                        return Err(format!("Cannot start recording ({}).", mm_error_text(r)));
                    }
                    let r = waveInAddBuffer(handle, p, HDR_SIZE);
                    if r != MMSYSERR_NOERROR {
                        return Err(format!("Cannot start recording ({}).", mm_error_text(r)));
                    }
                }
                let r = waveInStart(handle);
                if r != MMSYSERR_NOERROR {
                    return Err(open_error(r));
                }
                Ok(dev)
            }
        }

        fn hdr_ptr(&mut self, i: usize) -> *mut WAVEHDR {
            &mut self.hdrs[i].0 as *mut WAVEHDR
        }

        /// Hands the sound over until `stop` is set or the device goes silent.
        pub fn run(mut self, shared: &Shared, vad: &mut SpeechDetector) -> Left {
            let mut next = 0usize;
            let mut outstanding = self.hdrs.len();
            let mut stopping_since: Option<Instant> = None;
            let mut left = Left::Asked;
            let opened = Instant::now();
            let mut heard = Instant::now();
            loop {
                unsafe { WaitForSingleObject(self.event, 50) };
                // Buffers come back in the order they were queued.
                while outstanding > 0 {
                    let p = self.hdr_ptr(next);
                    let flags = unsafe { std::ptr::read_volatile(std::ptr::addr_of!((*p).dwFlags)) };
                    if flags & WHDR_DONE == 0 {
                        break;
                    }
                    let recorded = unsafe { std::ptr::read_volatile(std::ptr::addr_of!((*p).dwBytesRecorded)) } as usize / 2;
                    let block = &self.bufs[next][..recorded.min(BUFFER_SAMPLES)];
                    if !block.is_empty() {
                        heard = Instant::now();
                        shared.take_in(block, vad);
                    }
                    if stopping_since.is_none() {
                        unsafe {
                            std::ptr::write_volatile(std::ptr::addr_of_mut!((*p).dwFlags), flags & !WHDR_DONE);
                            std::ptr::write_volatile(std::ptr::addr_of_mut!((*p).dwBytesRecorded), 0);
                            if waveInAddBuffer(self.handle, p, HDR_SIZE) != MMSYSERR_NOERROR {
                                outstanding -= 1;
                            }
                        }
                    } else {
                        outstanding -= 1;
                    }
                    next = (next + 1) % self.hdrs.len();
                }
                if stopping_since.is_none() {
                    let nobody = shared.kept.lock().unwrap().keep.is_none();
                    let quiet = shared.quiet_ms.load(Ordering::Relaxed) > 5000;
                    left = if shared.stop.load(Ordering::SeqCst) {
                        Left::Asked
                    } else if outstanding == 0 || heard.elapsed() > STALLED {
                        Left::Stalled
                    } else if nobody && quiet && opened.elapsed() > REOPEN {
                        Left::Reopen
                    } else {
                        continue;
                    };
                    stopping_since = Some(Instant::now());
                    // Returns every queued buffer, marked done, with what it holds so far.
                    unsafe { waveInReset(self.handle) };
                }
                if outstanding == 0 {
                    break;
                }
                if stopping_since.is_some_and(|t| t.elapsed() > Duration::from_secs(2)) {
                    // A driver that never returns its buffers: give up on them (leaked, never freed
                    // while the driver may still write to them).
                    std::mem::forget(std::mem::take(&mut self.hdrs));
                    std::mem::forget(std::mem::take(&mut self.bufs));
                    break;
                }
            }
            shared.level.store(0f32.to_bits(), Ordering::Relaxed);
            left
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            unsafe {
                waveInReset(self.handle);
                for i in 0..self.hdrs.len() {
                    let p = self.hdr_ptr(i);
                    waveInUnprepareHeader(self.handle, p, HDR_SIZE);
                }
                waveInClose(self.handle);
                CloseHandle(self.event);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wav_header_is_canonical() {
        let samples = [0i16, 1, -1, i16::MAX, i16::MIN];
        let wav = wav_from_pcm16(&samples, 16_000, 1);
        assert_eq!(wav.len(), 44 + samples.len() * 2);
        assert_eq!(&wav[0..4], b"RIFF");
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), (wav.len() - 8) as u32);
        assert_eq!(&wav[8..16], b"WAVEfmt ");
        assert_eq!(u32::from_le_bytes(wav[16..20].try_into().unwrap()), 16);
        assert_eq!(u16::from_le_bytes(wav[20..22].try_into().unwrap()), 1); // PCM
        assert_eq!(u16::from_le_bytes(wav[22..24].try_into().unwrap()), 1); // mono
        assert_eq!(u32::from_le_bytes(wav[24..28].try_into().unwrap()), 16_000);
        assert_eq!(u32::from_le_bytes(wav[28..32].try_into().unwrap()), 32_000); // byte rate
        assert_eq!(u16::from_le_bytes(wav[32..34].try_into().unwrap()), 2); // block align
        assert_eq!(u16::from_le_bytes(wav[34..36].try_into().unwrap()), 16);
        assert_eq!(&wav[36..40], b"data");
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 10);
        assert_eq!(&wav[44..], &[0, 0, 1, 0, 0xff, 0xff, 0xff, 0x7f, 0x00, 0x80]);
    }

    #[test]
    fn wav_header_stereo_and_empty() {
        let wav = wav_from_pcm16(&[], 44_100, 2);
        assert_eq!(wav.len(), 44);
        assert_eq!(u32::from_le_bytes(wav[4..8].try_into().unwrap()), 36);
        assert_eq!(u32::from_le_bytes(wav[28..32].try_into().unwrap()), 44_100 * 4);
        assert_eq!(u16::from_le_bytes(wav[32..34].try_into().unwrap()), 4);
        assert_eq!(u32::from_le_bytes(wav[40..44].try_into().unwrap()), 0);
    }

    #[test]
    fn detector_hears_voice_not_hum_or_silence() {
        let mut d = SpeechDetector::new();
        let mut frames = Vec::new();
        // Silence and a steady 50 Hz hum: never speech.
        d.feed(&vec![0i16; 16_000], |v| frames.push(v));
        let hum: Vec<i16> = (0..16_000).map(|i| ((i as f32 * 50.0 * std::f32::consts::TAU / 16_000.0).sin() * 3000.0) as i16).collect();
        d.feed(&hum, |v| frames.push(v));
        assert_eq!(frames.len(), 2 * 16_000 / earshot::FRAME_SIZE);
        let voiced = frames.iter().filter(|v| **v == Frame::Voice).count();
        assert!(voiced <= 2, "{voiced} voiced frames in silence and hum");
        // Loud sound keeps a sentence open only shortly after a voice.
        let keep = (SOUND_KEEPS_MS / FRAME_MS) as usize + 1;
        let mut last_voice = None;
        for (i, f) in frames.iter().enumerate() {
            match f {
                Frame::Voice => last_voice = Some(i),
                Frame::Sound => assert!(last_voice.is_some_and(|v| i - v <= keep), "sound kept frame {i} open"),
                Frame::Quiet | Frame::Far => {}
            }
        }
        // A word, then a louder tail without a voice: the tail is not a pause.
        let mut d = SpeechDetector::new();
        let mut kinds = Vec::new();
        d.feed(&vec![40i16; 8_000], |k| kinds.push(k));
        d.since_voice_ms = 0;
        d.voice_db = Some(-26.0);
        let tail: Vec<i16> = (0..4_000).map(|i| ((i as f32 * 300.0 * std::f32::consts::TAU / 16_000.0).sin() * 2000.0) as i16).collect();
        kinds.clear();
        d.feed(&tail, |k| kinds.push(k));
        assert!(kinds.iter().all(|k| *k != Frame::Quiet), "{kinds:?}");
        // Odd block sizes keep the remainder for the next call.
        let mut d = SpeechDetector::new();
        let mut n = 0;
        d.feed(&vec![0i16; 300], |_| n += 1);
        d.feed(&vec![0i16; 300], |_| n += 1);
        assert_eq!(n, 2);
    }

    /// Manual check on a real recording: `PUNIBOT_VAD_WAV=<16 kHz mono WAV>
    /// cargo test -p punibot --bin PUNI detector_on_a_recording -- --ignored --nocapture`.
    /// Prints when speech starts and ends, as the recorder would stop.
    #[test]
    #[ignore]
    fn detector_on_a_recording() {
        let Ok(path) = std::env::var("PUNIBOT_VAD_WAV") else {
            println!("skipped: set PUNIBOT_VAD_WAV");
            return;
        };
        let bytes = std::fs::read(path).unwrap();
        let samples: Vec<i16> = bytes[44..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        let mut d = SpeechDetector::new();
        let (mut voiced, mut quiet, mut first, mut stop_at) = (0u32, 0u32, None, None);
        for (i, block) in samples.chunks(1600).enumerate() {
            let mut line = String::new();
            d.feed(block, |v| {
                line.push(match v {
                    Frame::Voice => 'V',
                    Frame::Far => 'f',
                    Frame::Sound => 's',
                    Frame::Quiet => '.',
                });
                match v {
                    Frame::Voice => {
                        voiced += FRAME_MS;
                        quiet = 0;
                    }
                    Frame::Sound => quiet = 0,
                    Frame::Quiet | Frame::Far => quiet += FRAME_MS,
                }
            });
            if std::env::var("PUNIBOT_VAD_TRACE").is_ok() {
                println!("{:4.1} s {line:7} {:6.1} dB voice {:?}", i as f32 * 0.1, SpeechDetector::frame_db(block), d.voice_db.map(|v| (v * 10.0).round() / 10.0));
            }
            let t = (i + 1) as f32 * 0.1;
            if voiced > 0 && first.is_none() {
                first = Some(t);
            }
            if stop_at.is_none() && voiced >= 350 && quiet >= 1200 {
                stop_at = Some(t);
            }
        }
        println!("{:.1} s of audio: speech from {first:?} s, {voiced} ms voiced, the recorder would stop at {stop_at:?} s", samples.len() as f32 / 16_000.0);
        assert!(voiced >= 1000 && stop_at.is_some());
    }

    /// Manual check of the real microphone: plays `PUNIBOT_VAD_WAV` through the
    /// speakers and listens with the real microphone, the way a conversation
    /// does (nothing is kept). `cargo test -p punibot --bin PUNI mic_hears_the_speakers -- --ignored --nocapture`.
    #[cfg(windows)]
    #[test]
    #[ignore]
    fn mic_hears_the_speakers() {
        use windows_sys::Win32::Media::Audio::{PlaySoundW, SND_ASYNC, SND_FILENAME};
        let Ok(path) = std::env::var("PUNIBOT_VAD_WAV") else {
            println!("skipped: set PUNIBOT_VAD_WAV");
            return;
        };
        let rec = match Mic::open() {
            Ok(m) => Recorder::start(m, None, None),
            Err(e) => {
                println!("skipped: {e}");
                return;
            }
        };
        std::thread::sleep(Duration::from_millis(800));
        let wide: Vec<u16> = path.encode_utf16().chain(std::iter::once(0)).collect();
        unsafe { PlaySoundW(wide.as_ptr(), std::ptr::null_mut(), SND_FILENAME | SND_ASYNC) };
        let start = Instant::now();
        let (mut peak, mut first_voice, mut stop_at) = (0f32, None, None);
        while start.elapsed() < Duration::from_secs(12) {
            std::thread::sleep(Duration::from_millis(100));
            peak = peak.max(rec.level());
            if first_voice.is_none() && rec.voiced() > Duration::ZERO {
                first_voice = Some(start.elapsed());
            }
            if rec.voiced() >= Duration::from_millis(350) && rec.quiet() >= Duration::from_millis(1200) {
                stop_at = Some(start.elapsed());
                break;
            }
        }
        let voiced = rec.voiced();
        // Let the sentence finish, then look at the recording in memory (it is not kept):
        // how much of it each Earshot threshold calls speech.
        std::thread::sleep(Duration::from_millis(3000));
        if let Ok((samples, _)) = rec.take(rec.from()) {
            let mut vad = earshot::Detector::default();
            let scores: Vec<f32> = samples.chunks_exact(earshot::FRAME_SIZE).map(|f| vad.predict(f).as_f32()).collect();
            for th in [0.5f32, 0.35, 0.2] {
                let n = scores.iter().filter(|s| **s >= th).count();
                // The longest quiet run between the first and last speech frame (a pause that could cut a sentence).
                let first = scores.iter().position(|s| *s >= th);
                let last = scores.iter().rposition(|s| *s >= th);
                let mut gap = 0usize;
                if let (Some(a), Some(b)) = (first, last) {
                    let mut run = 0;
                    for s in &scores[a..=b] {
                        run = if *s < th { run + 1 } else { 0 };
                        gap = gap.max(run);
                    }
                }
                println!("threshold {th}: {} ms of speech, longest gap inside it {} ms", n as u32 * FRAME_MS, gap as u32 * FRAME_MS);
            }
        }
        println!("microphone peak level {peak:.2}, speech first heard after {first_voice:?}, {voiced:?} of speech, a conversation would stop listening after {stop_at:?}");
        assert!(stop_at.is_some(), "the recorder did not hear the end of the speech");
    }

    #[test]
    fn a_recording_begins_before_it_was_asked_for_and_loses_nothing() {
        let mic = Mic::pretend();
        mic.hear(20_000, 0, 0);
        let now = mic.now();
        assert_eq!(now, 320_000);
        // While nothing records, only the last seconds are kept.
        let (from, heard) = mic.read(0);
        assert!(from > 0 && from + heard.len() as u64 == now);
        assert!((REMEMBER..REMEMBER + 2 * SAMPLE_RATE as usize).contains(&heard.len()), "{}", heard.len());
        // "Hey PUNI" began two seconds ago; the request takes half a minute.
        let rec = Recorder::start(mic.clone(), Some(now - 32_000), None);
        mic.hear(30_000, 1000, 700);
        let (all, end) = rec.take(rec.from()).unwrap();
        assert_eq!(all.len(), 32_000 + 480_000);
        assert_eq!(end, mic.now());
        mic.hear(1_000, 1500, 0);
        assert_eq!(rec.take(end).unwrap().0.len(), 16_000);
        // Its transcription fails half a minute later: it can be asked for again.
        mic.hear(30_000, 1500, 0);
        assert_eq!(rec.take(end).unwrap().0.len(), 16_000 + 480_000);
        rec.understood(mic.now());
        mic.hear(2_000, 1500, 0);
        assert!(mic.read(0).0 > end, "what was understood is let go");
        drop(rec);
        mic.hear(20_000, 0, 0);
        assert!(mic.read(0).1.len() < REMEMBER + 2 * SAMPLE_RATE as usize);
    }

    #[test]
    fn what_is_sent_is_trimmed_and_loud_enough() {
        // Two seconds of a faint room, half a second of a quiet voice, three of the room.
        let mut x: Vec<i16> = (0..32_000).map(|i| (i % 5) as i16 - 2).collect();
        x.extend((0..8_000).map(|i| ((i as f32 * 0.15).sin() * 160.0) as i16));
        x.extend((0..48_000).map(|i| (i % 5) as i16 - 2));
        let wav = prepare(x);
        let y: Vec<i16> = wav[44..].chunks_exact(2).map(|b| i16::from_le_bytes([b[0], b[1]])).collect();
        assert!((12_000..18_000).contains(&y.len()), "{} samples are left", y.len());
        assert!(y.iter().map(|s| s.unsigned_abs()).max().unwrap() > 2500);
        assert_eq!(prepare(Vec::new()).len(), 44);
    }

    /// `PUNI_TALK_WAV`: a 16 kHz recording of one speaker. Somebody quieter is
    /// mixed in behind (the same voice, 14 dB lower, going on and on): the
    /// speaker's pauses must still be heard.
    #[test]
    #[ignore]
    fn a_television_does_not_keep_the_sentence_open() {
        let Ok(path) = std::env::var("PUNI_TALK_WAV") else { return println!("skipped: set PUNI_TALK_WAV") };
        let x: Vec<i16> = std::fs::read(path).unwrap()[44..].chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect();
        let speech = x.len().min(48_000);
        let total = speech + 64_000;
        let mixed: Vec<i16> = (0..total).map(|i| (if i < speech { x[i] as i32 } else { 0 } + x[(i + 9000) % speech] as i32 / 5).clamp(-32_000, 32_000) as i16).collect();
        let mut d = SpeechDetector::new();
        d.expect(20.0 * (crate::clean::speech_level(&x[..speech]) / 32_768.0).log10());
        let (mut quiet, mut longest) = (0, 0);
        let mut before = 0;
        d.feed(&mixed, |k| {
            quiet = if matches!(k, Frame::Quiet | Frame::Far) { quiet + FRAME_MS } else { 0 };
            longest = longest.max(quiet);
            before += FRAME_MS;
        });
        println!("{} ms in all, the longest pause heard is {longest} ms", before);
        assert!(longest > 2500, "{longest}");
    }

    #[test]
    fn level_maps_rms_to_unit_range() {
        assert_eq!(level_of(&[]), 0.0);
        assert_eq!(level_of(&[0; 160]), 0.0);
        // Full-scale square wave: 0 dBFS.
        let full: Vec<i16> = (0..160).map(|i| if i % 2 == 0 { i16::MAX } else { -i16::MAX }).collect();
        assert!((level_of(&full) - 1.0).abs() < 0.001);
        // -20 dBFS (amplitude 0.1) sits at 2/3 of the meter.
        let tenth: Vec<i16> = (0..160).map(|i| if i % 2 == 0 { 3277 } else { -3277 }).collect();
        assert!((level_of(&tenth) - 2.0 / 3.0).abs() < 0.01);
        // Below -60 dBFS reads as zero; louder is never lower.
        assert_eq!(level_of(&[16; 160]), 0.0);
        let quiet = level_of(&[300; 160]);
        let loud = level_of(&[3000; 160]);
        assert!(quiet > 0.0 && quiet < loud && loud < 1.0);
    }

    /// Manual check: `cargo test -p punibot --bin punibot record_two_seconds -- --ignored --nocapture`.
    /// Records 2 s from the default microphone into the temp folder.
    #[test]
    #[ignore]
    fn record_two_seconds() {
        let rec = match Mic::open() {
            Ok(m) => Recorder::start(m, None, None),
            Err(e) => {
                println!("skipped: {e}");
                return;
            }
        };
        let mut peak = 0f32;
        while rec.elapsed() < Duration::from_secs(2) {
            std::thread::sleep(Duration::from_millis(100));
            peak = peak.max(rec.level());
        }
        match rec.take(rec.from()) {
            Ok((samples, _)) => {
                let wav = wav_from_pcm16(&samples, SAMPLE_RATE, 1);
                let path = std::env::temp_dir().join("punibot-voice-test.wav");
                std::fs::write(&path, &wav).unwrap();
                println!("wrote {} bytes ({:.2} s) to {}, peak level {peak:.2}", wav.len(), (wav.len() - 44) as f32 / 32_000.0, path.display());
            }
            Err(e) => println!("recording failed: {e}"),
        }
    }
}
