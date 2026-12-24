//! Spoken replies: plays the 24 kHz PCM of `punibot_core::tts` through the
//! Win32 `waveOut` API, one queue for the whole app.
//!
//! [`Speaker::say`] queues text; Tokio tasks synthesize the queue, several
//! chunks at once (as many as the ElevenLabs sessions allow), and stream the
//! audio in queue order to a player thread, so a chunk starts playing while it
//! is still downloading and the next ones are fetched while it plays. The
//! player reports the loudness of what is playing right now ([`Speaker::level`],
//! every 20 ms of audio), which moves the mascot's mouth, and the text of the
//! chunk that just started ([`Speaker::take_caption`]) for its speech bubble.
//! [`Speaker::stop`] drops everything queued or playing.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use punibot_core::runtime::Runtime;
use punibot_core::state::AppState;
use punibot_core::tts;

/// Samples per loudness value (20 ms at 24 kHz).
const LEVEL_WINDOW: usize = 480;
/// Samples per waveOut buffer (100 ms).
const BLOCK: usize = 2400;

/// Evens out audio that arrives unevenly: it begins when this much is there,
/// so a slow moment of the network is not heard as a tear …
const AHEAD: usize = 10_800;
/// … and more is waited for after it ran dry once.
const AHEAD_AFTER_GAP: usize = 19_200;
/// With less than this left to play, what is there goes out in smaller pieces …
const LOW: u64 = 2_880;
/// … and with less than this and more to come, the sound is faded out and
/// waits, instead of breaking off with a click.
const NEARLY_DRY: u64 = 1_200;
const FADE: usize = 240;

#[derive(Debug, PartialEq, Eq, Clone, Copy)]
enum Flow {
    /// Collecting until enough is there.
    Waiting,
    Playing,
}

/// Sound on its way to the device.
struct Buffer {
    held: Vec<i16>,
    flow: Flow,
    ahead: usize,
    /// The next sound that goes out begins softly (after a gap).
    soft: bool,
    /// The end of what is being said arrived.
    ended: bool,
}

impl Buffer {
    fn new() -> Self {
        Self { held: Vec::new(), flow: Flow::Waiting, ahead: AHEAD, soft: false, ended: true }
    }

    fn push(&mut self, samples: &[i16]) {
        self.held.extend_from_slice(samples);
        self.ended = false;
    }

    fn end(&mut self) {
        self.ended = true;
    }

    /// What goes to the device now; `left`: samples it still has to play.
    fn take(&mut self, left: u64) -> Vec<Vec<i16>> {
        if self.flow == Flow::Waiting && (self.held.len() >= self.ahead || self.ended && !self.held.is_empty()) {
            self.flow = Flow::Playing;
        }
        let mut out = Vec::new();
        if self.flow == Flow::Waiting {
            return out;
        }
        // The last bit stays until more is there: it is what fades if nothing comes.
        while self.held.len() >= BLOCK + FADE || self.ended && !self.held.is_empty() {
            let rest = self.held.split_off(self.held.len().min(BLOCK));
            out.push(std::mem::replace(&mut self.held, rest));
        }
        if out.is_empty() && left < LOW && self.held.len() > 3 * FADE {
            let rest = self.held.split_off(self.held.len() - FADE);
            out.push(std::mem::replace(&mut self.held, rest));
        }
        if std::mem::take(&mut self.soft) {
            match out.first_mut() {
                Some(first) => first.iter_mut().take(FADE).enumerate().for_each(|(i, s)| *s = (*s as i32 * i as i32 / FADE as i32) as i16),
                None => self.soft = true,
            }
        }
        if out.is_empty() && left < NEARLY_DRY {
            if self.ended {
                // All said: the next thing collects anew.
                if left == 0 {
                    (self.flow, self.ahead) = (Flow::Waiting, AHEAD);
                }
            } else {
                let mut tail = std::mem::take(&mut self.held);
                let n = tail.len().min(FADE);
                let from = tail.len() - n;
                tail[from..].iter_mut().enumerate().for_each(|(i, s)| *s = (*s as i32 * (n - i) as i32 / n.max(1) as i32) as i16);
                if !tail.is_empty() {
                    out.push(tail);
                }
                (self.flow, self.ahead, self.soft) = (Flow::Waiting, AHEAD_AFTER_GAP, true);
            }
        }
        out
    }
}

/// Loudness of 20 ms of speech for the mouth: RMS from -45 dBFS (closed) to -12 dBFS (wide open).
pub fn mouth_level(samples: &[i16]) -> f32 {
    if samples.is_empty() {
        return 0.0;
    }
    let sum: f64 = samples.iter().map(|&s| (s as f64) * (s as f64)).sum();
    let rms = (sum / samples.len() as f64).sqrt() / 32768.0;
    if rms <= 0.0 {
        return 0.0;
    }
    let db = 20.0 * rms.log10();
    ((db + 45.0) / 33.0).clamp(0.0, 1.0) as f32
}

/// Little-endian 16-bit samples from a byte stream that may split a sample between chunks.
fn to_samples(carry: &mut Option<u8>, bytes: &[u8], volume: f32) -> Vec<i16> {
    let mut out = Vec::with_capacity(bytes.len() / 2 + 1);
    let mut it = bytes.iter().copied();
    if let Some(lo) = carry.take() {
        match it.next() {
            Some(hi) => out.push(i16::from_le_bytes([lo, hi])),
            None => {
                *carry = Some(lo);
                return out;
            }
        }
    }
    loop {
        match (it.next(), it.next()) {
            (Some(lo), Some(hi)) => out.push(i16::from_le_bytes([lo, hi])),
            (Some(lo), None) => {
                *carry = Some(lo);
                break;
            }
            _ => break,
        }
    }
    if volume < 0.999 {
        let v = volume.clamp(0.0, 1.0);
        for s in &mut out {
            *s = (*s as f32 * v) as i16;
        }
    }
    out
}

/// Short tones one after the other (Hz, seconds), each fading.
fn tones(notes: &[(f32, f32)]) -> Vec<i16> {
    let rate = tts::SAMPLE_RATE as f32;
    let tone = |&(hz, secs): &(f32, f32)| {
        (0..(rate * secs) as usize).map(move |i| {
            let t = i as f32 / rate;
            let shape = (t * 90.0).min(1.0) * (-t * 16.0).exp();
            ((t * hz * std::f32::consts::TAU).sin() * shape * 7000.0) as i16
        })
    };
    notes.iter().flat_map(tone).collect()
}

#[derive(Debug)]
enum Job {
    /// Synthesize and play; `caption` is handed out when it starts.
    Say { generation: u64, text: String, caption: Option<String>, cfg: Option<Box<punibot_core::config::TtsConfig>> },
    /// A fixed line (the mascot's), from the cache when it was said before.
    Line { generation: u64, text: String, caption: bool },
}

enum PlayerMsg {
    Pcm(u64, Vec<i16>),
    Mark(u64, String),
    Flush(u64),
    Stop,
}

struct Shared {
    level: AtomicU32,
    playing: AtomicBool,
    /// Raised by [`Speaker::stop`]: queued work of older generations is dropped.
    generation: AtomicU64,
    /// Jobs queued or being synthesized.
    pending: AtomicUsize,
    caption: Mutex<Option<String>>,
    error: Mutex<Option<String>>,
    /// Woken by [`Speaker::stop`], so a chunk still waiting for its first audio is dropped at once.
    stopped: tokio::sync::Notify,
}

impl Shared {
    fn new() -> Self {
        Self {
            level: AtomicU32::new(0),
            playing: AtomicBool::new(false),
            generation: AtomicU64::new(0),
            pending: AtomicUsize::new(0),
            caption: Mutex::new(None),
            error: Mutex::new(None),
            stopped: tokio::sync::Notify::new(),
        }
    }
}

pub struct Speaker {
    shared: Arc<Shared>,
    player: mpsc::Sender<PlayerMsg>,
    jobs: tokio::sync::mpsc::UnboundedSender<Job>,
}

impl Speaker {
    pub fn new(rt: &Runtime, state: Arc<AppState>, ctx: egui::Context) -> Self {
        let shared = Arc::new(Shared::new());
        let (ptx, prx) = mpsc::channel();
        {
            let (shared, ctx) = (shared.clone(), ctx.clone());
            let _ = std::thread::Builder::new().name("puni-speech-out".into()).spawn(move || player_loop(prx, shared, ctx));
        }
        let (jtx, jrx) = tokio::sync::mpsc::unbounded_channel();
        rt.spawn(synth_loop(jrx, ptx.clone(), shared.clone(), state, ctx));
        Self { shared, player: ptx, jobs: jtx }
    }

    fn queue(&self, job: Job) {
        self.shared.pending.fetch_add(1, Ordering::SeqCst);
        if self.jobs.send(job).is_err() {
            self.shared.pending.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// Queues text to read aloud after what is already queued. `caption` comes
    /// back from [`Speaker::take_caption`] when it starts.
    pub fn say(&self, text: &str, caption: Option<String>) {
        if text.trim().is_empty() {
            return;
        }
        let generation = self.shared.generation.load(Ordering::SeqCst);
        self.queue(Job::Say { generation, text: text.trim().to_string(), caption, cfg: None });
    }

    /// Says `text` now with these settings (Settings, Voice: "Test the voice").
    pub fn say_with(&self, text: &str, cfg: punibot_core::config::TtsConfig) {
        self.stop();
        let generation = self.shared.generation.load(Ordering::SeqCst);
        self.queue(Job::Say { generation, text: text.trim().to_string(), caption: Some(text.trim().to_string()), cfg: Some(Box::new(cfg)) });
    }

    /// Says a fixed line (cached on disk) if nothing else is being said.
    pub fn say_line(&self, text: &str) {
        if self.is_busy() || text.trim().is_empty() {
            return;
        }
        let generation = self.shared.generation.load(Ordering::SeqCst);
        self.queue(Job::Line { generation, text: text.trim().to_string(), caption: false });
    }

    /// Says a fixed line (cached on disk) at once, instead of anything else.
    pub fn say_now(&self, text: &str) {
        self.stop();
        let generation = self.shared.generation.load(Ordering::SeqCst);
        self.queue(Job::Line { generation, text: text.trim().to_string(), caption: true });
    }

    /// Two soft rising tones: the microphone is open. Needs no network.
    pub fn chime(&self) {
        self.play(tones(&[(659.3, 0.11), (880.0, 0.22)]));
    }

    /// Two soft falling tones: understood, the answer is on its way.
    pub fn blip(&self) {
        self.play(tones(&[(784.0, 0.07), (587.3, 0.12)]));
    }

    fn play(&self, samples: Vec<i16>) {
        let generation = self.shared.generation.load(Ordering::SeqCst);
        let _ = self.player.send(PlayerMsg::Pcm(generation, samples));
        let _ = self.player.send(PlayerMsg::Flush(generation));
    }

    /// Drops everything queued or playing.
    pub fn stop(&self) {
        self.shared.generation.fetch_add(1, Ordering::SeqCst);
        self.shared.stopped.notify_waiters();
        let _ = self.player.send(PlayerMsg::Stop);
    }

    /// Loudness of the audio playing now, 0..1.
    pub fn level(&self) -> f32 {
        f32::from_bits(self.shared.level.load(Ordering::Relaxed))
    }

    /// Audio is playing.
    pub fn is_playing(&self) -> bool {
        self.shared.playing.load(Ordering::Relaxed)
    }

    /// Playing, or text queued to be said.
    pub fn is_busy(&self) -> bool {
        self.is_playing() || self.shared.pending.load(Ordering::SeqCst) > 0
    }

    /// The text of the chunk that just started playing (once).
    pub fn take_caption(&self) -> Option<String> {
        self.shared.caption.lock().unwrap().take()
    }

    pub fn take_error(&self) -> Option<String> {
        self.shared.error.lock().unwrap().take()
    }
}

/// What a speaker made by [`Speaker::pretend`] was asked to say.
#[cfg(test)]
pub struct Heard(tokio::sync::mpsc::UnboundedReceiver<Job>, Arc<Shared>);

#[cfg(test)]
impl Heard {
    /// The lines since the last call that were not stopped; after it they have been said.
    pub fn take(&mut self) -> Vec<String> {
        self.jobs().into_iter().map(|(text, _)| text).collect()
    }

    /// The same with what is shown while they are said.
    pub fn captions(&mut self) -> Vec<String> {
        self.jobs().into_iter().filter_map(|(_, caption)| caption).collect()
    }

    fn jobs(&mut self) -> Vec<(String, Option<String>)> {
        let mut out = Vec::new();
        while let Ok(job) = self.0.try_recv() {
            self.1.pending.fetch_sub(1, Ordering::SeqCst);
            let (Job::Say { generation, .. } | Job::Line { generation, .. }) = job;
            if generation == self.1.generation.load(Ordering::SeqCst) {
                out.push(match job {
                    Job::Say { text, caption, .. } => (text, caption),
                    Job::Line { text, .. } => (text, None),
                });
            }
        }
        out
    }
}

#[cfg(test)]
impl Speaker {
    /// A speaker without a sound device and a voice.
    pub fn pretend() -> (Self, Heard) {
        let shared = Arc::new(Shared::new());
        let (jobs, said) = tokio::sync::mpsc::unbounded_channel();
        (Self { shared: shared.clone(), player: mpsc::channel().0, jobs }, Heard(said, shared))
    }
}

/// One queued chunk on its way to the player: its audio arrives on `audio`
/// while it is synthesized, possibly before the chunks ahead of it finish playing.
struct Slot {
    generation: u64,
    caption: Option<String>,
    audio: tokio::sync::mpsc::UnboundedReceiver<Vec<i16>>,
}

/// Synthesizes queued jobs, several at once (as many as the ElevenLabs
/// sessions allow, `tts::max_parallel`), and hands their audio to
/// [`forward`] in queue order.
async fn synth_loop(mut jobs: tokio::sync::mpsc::UnboundedReceiver<Job>, player: mpsc::Sender<PlayerMsg>, shared: Arc<Shared>, state: Arc<AppState>, ctx: egui::Context) {
    let (slot_tx, slot_rx) = tokio::sync::mpsc::unbounded_channel::<Slot>();
    tokio::spawn(forward(slot_rx, player, shared.clone(), ctx.clone()));
    let in_flight = Arc::new(AtomicUsize::new(0));
    while let Some(job) = jobs.recv().await {
        let live = state.config.read().await.tts.clone();
        let (generation, text, caption, line, cfg) = match job {
            Job::Say { generation, text, caption, cfg } => (generation, text, caption, false, cfg.map(|c| *c).unwrap_or(live)),
            Job::Line { generation, text, caption } => {
                let shown = caption.then(|| text.clone());
                (generation, text, shown, true, live)
            }
        };
        if shared.generation.load(Ordering::SeqCst) != generation {
            shared.pending.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        // Wait for a free place: ElevenLabs refuses more requests at once per account.
        let limit = tts::max_parallel(&cfg);
        while in_flight.load(Ordering::SeqCst) >= limit && shared.generation.load(Ordering::SeqCst) == generation {
            tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        }
        let (tx, rx) = tokio::sync::mpsc::unbounded_channel();
        if slot_tx.send(Slot { generation, caption, audio: rx }).is_err() {
            break;
        }
        in_flight.fetch_add(1, Ordering::SeqCst);
        let (shared, state, ctx, in_flight) = (shared.clone(), state.clone(), ctx.clone(), in_flight.clone());
        tokio::spawn(async move {
            let volume = cfg.volume;
            let current = |sh: &Shared| sh.generation.load(Ordering::SeqCst) == generation;
            let result = if line {
                match tts::cached_pcm(&state.http, &cfg, &text).await {
                    Ok(bytes) => {
                        let _ = tx.send(to_samples(&mut None, &bytes, volume));
                        Ok(())
                    }
                    Err(e) => Err(e),
                }
            } else {
                let mut carry = None;
                let (sh, tx2) = (shared.clone(), tx.clone());
                let r = tts::synthesize(&state.http, &cfg, &text, tts::Format::Pcm, move |bytes| {
                    if sh.generation.load(Ordering::SeqCst) != generation {
                        return false;
                    }
                    let samples = to_samples(&mut carry, bytes, volume);
                    !(!samples.is_empty() && tx2.send(samples).is_err())
                })
                .await;
                #[cfg(debug_assertions)]
                if let Ok(n) = &r {
                    eprintln!("speech: {n} bytes ({:.1} s) for {text:?}", *n as f32 / 48_000.0);
                }
                r.map(|_| ())
            };
            drop(tx);
            if let Err(e) = result {
                if current(&shared) {
                    #[cfg(debug_assertions)]
                    eprintln!("speech: {e}");
                    *shared.error.lock().unwrap() = Some(e);
                }
            }
            in_flight.fetch_sub(1, Ordering::SeqCst);
            ctx.request_repaint();
        });
    }
}

/// Plays the slots in queue order: a slot's audio streams to the player as it
/// arrives; later slots wait (already downloading) until it is done.
async fn forward(mut slots: tokio::sync::mpsc::UnboundedReceiver<Slot>, player: mpsc::Sender<PlayerMsg>, shared: Arc<Shared>, ctx: egui::Context) {
    while let Some(mut slot) = slots.recv().await {
        let g = slot.generation;
        let current = || shared.generation.load(Ordering::SeqCst) == g;
        if current() {
            if let Some(c) = slot.caption.take() {
                let _ = player.send(PlayerMsg::Mark(g, c));
            }
            loop {
                tokio::select! {
                    piece = slot.audio.recv() => match piece {
                        Some(samples) if current() => {
                            let _ = player.send(PlayerMsg::Pcm(g, samples));
                        }
                        Some(_) | None => break,
                    },
                    _ = shared.stopped.notified() => {
                        if !current() {
                            break;
                        }
                    }
                }
            }
            let _ = player.send(PlayerMsg::Flush(g));
        }
        shared.pending.fetch_sub(1, Ordering::SeqCst);
        ctx.request_repaint();
    }
}

fn player_loop(rx: mpsc::Receiver<PlayerMsg>, shared: Arc<Shared>, ctx: egui::Context) {
    // A busy PC must not tear the voice.
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentThread, SetThreadPriority, THREAD_PRIORITY_HIGHEST};
        SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST);
    }
    let mut out: Option<out::Device> = None;
    let mut idle_since = Instant::now();
    let mut was_playing = false;
    loop {
        let msg = rx.recv_timeout(Duration::from_millis(15));
        let generation = shared.generation.load(Ordering::SeqCst);
        match msg {
            Ok(PlayerMsg::Stop) => {
                if let Some(d) = &mut out {
                    d.reset();
                }
            }
            Ok(PlayerMsg::Pcm(g, samples)) if g == generation => {
                if out.is_none() {
                    match out::Device::open() {
                        Ok(d) => out = Some(d),
                        Err(e) => *shared.error.lock().unwrap() = Some(e),
                    }
                }
                if let Some(d) = &mut out {
                    d.push(&samples);
                }
            }
            Ok(PlayerMsg::Mark(g, text)) if g == generation => {
                if out.is_none() {
                    if let Ok(d) = out::Device::open() {
                        out = Some(d);
                    }
                }
                if let Some(d) = &mut out {
                    d.mark(text);
                }
            }
            Ok(PlayerMsg::Flush(g)) if g == generation => {
                if let Some(d) = &mut out {
                    d.flush();
                }
            }
            Ok(_) => {}
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        let mut playing = false;
        if let Some(d) = &mut out {
            let st = d.poll();
            playing = st.playing;
            shared.level.store(st.level.to_bits(), Ordering::Relaxed);
            if let Some(c) = st.caption {
                *shared.caption.lock().unwrap() = Some(c);
                ctx.request_repaint();
            }
        }
        shared.playing.store(playing, Ordering::Relaxed);
        if playing {
            idle_since = Instant::now();
        } else {
            shared.level.store(0f32.to_bits(), Ordering::Relaxed);
            // Let go of the sound device when nothing has played for a while.
            if out.is_some() && idle_since.elapsed() > Duration::from_secs(8) {
                out = None;
            }
        }
        if playing != was_playing {
            was_playing = playing;
            ctx.request_repaint();
        }
    }
}

/// What the device is doing now.
struct Status {
    playing: bool,
    level: f32,
    caption: Option<String>,
}

#[cfg(windows)]
mod out {
    use super::{mouth_level, Buffer, Status, LEVEL_WINDOW};
    use std::collections::VecDeque;
    use windows_sys::Win32::Foundation::{CloseHandle, HANDLE};
    use windows_sys::Win32::Media::Audio::{
        waveOutClose, waveOutGetPosition, waveOutOpen, waveOutPrepareHeader, waveOutReset, waveOutUnprepareHeader, waveOutWrite,
        CALLBACK_EVENT, HWAVEOUT, WAVEFORMATEX, WAVEHDR, WAVE_FORMAT_PCM, WAVE_MAPPER, WHDR_DONE,
    };
    use windows_sys::Win32::Media::{MMSYSERR_NOERROR, MMTIME, TIME_BYTES, TIME_SAMPLES};
    use windows_sys::Win32::System::Threading::CreateEventW;

    const HDR_SIZE: u32 = std::mem::size_of::<WAVEHDR>() as u32;

    /// `WAVEHDR` is `packed(1)`; this keeps it aligned so `dwFlags` can be read volatile.
    #[repr(C, align(8))]
    struct Hdr(WAVEHDR);

    struct Block {
        hdr: Box<Hdr>,
        _data: Vec<i16>,
    }

    pub struct Device {
        handle: HWAVEOUT,
        event: HANDLE,
        blocks: VecDeque<Block>,
        buffer: Buffer,
        /// Samples handed to the device since it was opened or reset.
        submitted: u64,
        /// Loudness per [`LEVEL_WINDOW`] samples, the first one at window `level_base`.
        levels: VecDeque<f32>,
        level_base: u64,
        /// Captions and the sample position where their audio starts.
        marks: VecDeque<(u64, String)>,
    }

    // The handles are only used from the player thread.
    unsafe impl Send for Device {}

    impl Device {
        pub fn open() -> Result<Device, String> {
            unsafe {
                let event = CreateEventW(std::ptr::null(), 0, 0, std::ptr::null());
                let fmt = WAVEFORMATEX {
                    wFormatTag: WAVE_FORMAT_PCM as u16,
                    nChannels: 1,
                    nSamplesPerSec: punibot_core::tts::SAMPLE_RATE,
                    nAvgBytesPerSec: punibot_core::tts::SAMPLE_RATE * 2,
                    nBlockAlign: 2,
                    wBitsPerSample: 16,
                    cbSize: 0,
                };
                let mut handle: HWAVEOUT = std::ptr::null_mut();
                let r = waveOutOpen(&mut handle, WAVE_MAPPER, &fmt, event as usize, 0, CALLBACK_EVENT);
                if r != MMSYSERR_NOERROR {
                    if !event.is_null() {
                        CloseHandle(event);
                    }
                    return Err(format!("Cannot play sound (waveOut error {r}). Check that a speaker or headset is connected."));
                }
                Ok(Device { handle, event, blocks: VecDeque::new(), buffer: Buffer::new(), submitted: 0, levels: VecDeque::new(), level_base: 0, marks: VecDeque::new() })
            }
        }

        fn submit(&mut self, data: Vec<i16>) {
            if data.is_empty() {
                return;
            }
            // Loudness of each 20 ms window, continuing the previous block's last window.
            let start = self.submitted;
            for (i, w) in data.chunks(LEVEL_WINDOW).enumerate() {
                let idx = (start as usize + i * LEVEL_WINDOW) / LEVEL_WINDOW;
                let lvl = mouth_level(w);
                let slot = idx as u64 - self.level_base.min(idx as u64);
                if (slot as usize) < self.levels.len() {
                    let v = &mut self.levels[slot as usize];
                    *v = v.max(lvl);
                } else {
                    self.levels.push_back(lvl);
                }
            }
            self.submitted += data.len() as u64;
            unsafe {
                let mut hdr: Box<Hdr> = Box::new(Hdr(std::mem::zeroed()));
                let mut data = data;
                hdr.0.lpData = data.as_mut_ptr() as *mut u8;
                hdr.0.dwBufferLength = (data.len() * 2) as u32;
                let p = &mut hdr.0 as *mut WAVEHDR;
                if waveOutPrepareHeader(self.handle, p, HDR_SIZE) != MMSYSERR_NOERROR {
                    return;
                }
                if waveOutWrite(self.handle, p, HDR_SIZE) != MMSYSERR_NOERROR {
                    waveOutUnprepareHeader(self.handle, p, HDR_SIZE);
                    return;
                }
                self.blocks.push_back(Block { hdr, _data: data });
            }
        }

        pub fn push(&mut self, samples: &[i16]) {
            self.buffer.push(samples);
            self.pump();
        }

        pub fn flush(&mut self) {
            self.buffer.end();
            self.pump();
        }

        /// Hands over what is due.
        fn pump(&mut self) {
            let left = self.submitted - self.position().min(self.submitted);
            for block in self.buffer.take(left) {
                self.submit(block);
            }
        }

        pub fn mark(&mut self, text: String) {
            self.marks.push_back((self.submitted + self.buffer.held.len() as u64, text));
        }

        fn position(&self) -> u64 {
            unsafe {
                let mut t: MMTIME = std::mem::zeroed();
                t.wType = TIME_SAMPLES;
                if waveOutGetPosition(self.handle, &mut t, std::mem::size_of::<MMTIME>() as u32) != MMSYSERR_NOERROR {
                    return 0;
                }
                let kind = std::ptr::read_unaligned(std::ptr::addr_of!(t.wType));
                let v = std::ptr::read_unaligned(std::ptr::addr_of!(t.u.sample)) as u64;
                if kind == TIME_BYTES {
                    v / 2
                } else {
                    v
                }
            }
        }

        fn reclaim(&mut self, all: bool) {
            while let Some(b) = self.blocks.front_mut() {
                let p = &mut b.hdr.0 as *mut WAVEHDR;
                let flags = unsafe { std::ptr::read_volatile(std::ptr::addr_of!((*p).dwFlags)) };
                if flags & WHDR_DONE == 0 && !all {
                    break;
                }
                unsafe { waveOutUnprepareHeader(self.handle, p, HDR_SIZE) };
                self.blocks.pop_front();
            }
        }

        pub fn poll(&mut self) -> Status {
            self.reclaim(false);
            self.pump();
            let pos = self.position().min(self.submitted);
            let window = pos / LEVEL_WINDOW as u64;
            while self.level_base < window && !self.levels.is_empty() {
                self.levels.pop_front();
                self.level_base += 1;
            }
            let playing = !self.blocks.is_empty() || !self.buffer.held.is_empty();
            let level = if playing { self.levels.front().copied().unwrap_or(0.0) } else { 0.0 };
            let mut caption = None;
            while self.marks.front().is_some_and(|(at, _)| *at <= pos && (playing || *at <= self.submitted)) {
                caption = self.marks.pop_front().map(|(_, t)| t);
            }
            Status { playing, level, caption }
        }

        pub fn reset(&mut self) {
            unsafe { waveOutReset(self.handle) };
            self.reclaim(true);
            self.buffer = Buffer::new();
            self.marks.clear();
            self.levels.clear();
            self.level_base = 0;
            self.submitted = 0;
        }
    }

    impl Drop for Device {
        fn drop(&mut self) {
            self.reset();
            unsafe {
                waveOutClose(self.handle);
                if !self.event.is_null() {
                    CloseHandle(self.event);
                }
            }
        }
    }

}

#[cfg(not(windows))]
mod out {
    use super::Status;
    pub struct Device;
    impl Device {
        pub fn open() -> Result<Device, String> {
            Err("Sound output is only available on Windows.".into())
        }
        pub fn push(&mut self, _: &[i16]) {}
        pub fn flush(&mut self) {}
        pub fn mark(&mut self, _: String) {}
        pub fn poll(&mut self) -> Status {
            Status { playing: false, level: 0.0, caption: None }
        }
        pub fn reset(&mut self) {}
    }
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn samples_survive_odd_chunk_boundaries() {
        let pcm: Vec<u8> = [1000i16, -2000, 32767, -32768].iter().flat_map(|s| s.to_le_bytes()).collect();
        let mut carry = None;
        let mut got = Vec::new();
        for chunk in [&pcm[..1], &pcm[1..4], &pcm[4..5], &pcm[5..]] {
            got.extend(to_samples(&mut carry, chunk, 1.0));
        }
        assert_eq!(got, vec![1000, -2000, 32767, -32768]);
        assert!(carry.is_none());
        let half = to_samples(&mut None, &pcm[..4], 0.5);
        assert_eq!(half, vec![500, -1000]);
    }

    #[test]
    fn uneven_audio_plays_without_tears() {
        // A device that plays 24 samples a millisecond; audio arrives in bursts with holes.
        let run = |arrivals: &[(u32, usize)], end_ms: u32| -> (Vec<i16>, Vec<(u32, u32)>) {
            let mut b = Buffer::new();
            let (mut queue, mut played) = (std::collections::VecDeque::<i16>::new(), Vec::new());
            let (mut gaps, mut silent) = (Vec::new(), None);
            for ms in 0..6000u32 {
                for &(at, n) in arrivals {
                    if at == ms {
                        b.push(&vec![8000i16; n]);
                    }
                }
                if ms == end_ms {
                    b.end();
                }
                if ms % 15 == 0 {
                    b.take(queue.len() as u64).into_iter().for_each(|s| queue.extend(s));
                }
                let heard: Vec<i16> = (0..24).map_while(|_| queue.pop_front()).collect();
                if heard.is_empty() {
                    if !played.is_empty() && silent.is_none() {
                        silent = Some(ms);
                    }
                } else {
                    if let Some(s) = silent.take() {
                        gaps.push((s, ms));
                    }
                    played.extend(heard);
                }
            }
            (played, gaps)
        };
        // 1.5 s of speech with holes of up to 0.35 s: nothing is heard of them.
        let steady = [(0, 6000), (200, 6000), (550, 9600), (900, 7200), (1200, 7200)];
        let (played, gaps) = run(&steady, 1250);
        assert_eq!((played.len(), gaps.len()), (36_000, 0), "{gaps:?}");
        assert!(played.iter().all(|s| *s == 8000));
        // A hole of a second: one pause, faded out and in, nothing lost, no click.
        let (played, gaps) = run(&[(0, 12_000), (1500, 24_000)], 1600);
        assert_eq!((played.len(), gaps.len()), (36_000, 1), "{gaps:?}");
        let step = played.windows(2).map(|w| (w[1] as i32 - w[0] as i32).abs()).max().unwrap();
        assert!(step < 200, "a click of {step}");
        // A short line comes whole and starts at once.
        let mut b = Buffer::new();
        b.push(&[500; 4000]);
        b.end();
        assert_eq!(b.take(0).iter().map(Vec::len).sum::<usize>(), 4000);
    }

    #[test]
    fn mouth_level_follows_loudness() {
        assert_eq!(mouth_level(&[]), 0.0);
        assert_eq!(mouth_level(&[0; 480]), 0.0);
        let quiet = mouth_level(&[200; 480]);
        let speech = mouth_level(&[3000; 480]);
        let loud = mouth_level(&[20000; 480]);
        assert!(quiet < 0.2 && speech > 0.5 && loud == 1.0, "{quiet} {speech} {loud}");
    }

    /// Manual check: `cargo test -p punibot --bin PUNI play_a_tone -- --ignored --nocapture` (plays 0.6 s).
    #[test]
    #[ignore]
    fn play_a_tone() {
        let mut d = out::Device::open().unwrap();
        let tone: Vec<i16> = (0..14_400).map(|i| ((i as f32 * 440.0 * std::f32::consts::TAU / 24_000.0).sin() * 6000.0) as i16).collect();
        d.mark("hello".into());
        d.push(&tone);
        d.flush();
        let mut caption = None;
        let mut peak = 0f32;
        let t = Instant::now();
        loop {
            let st = d.poll();
            caption = caption.or(st.caption);
            peak = peak.max(st.level);
            if !st.playing || t.elapsed() > Duration::from_secs(3) {
                break;
            }
            std::thread::sleep(Duration::from_millis(15));
        }
        println!("played in {:?}, caption {caption:?}, peak level {peak:.2}", t.elapsed());
        assert_eq!(caption.as_deref(), Some("hello"));
        assert!(peak > 0.5);
    }
}
