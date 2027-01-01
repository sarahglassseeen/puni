//! "Hey PUNI": listens all the time, on this PC alone, and tells when it was called.
//!
//! [`Ear`] cuts the microphone's sound into utterances with a small
//! voice-activity network, cleans each one up (`crate::clean`) and decides in
//! one of two ways. Taught the user's voice ([`Taught`], a few calls are
//! enough), it compares with those (`crate::wake_voice`): that is by far the
//! surer way. Before that, Windows' own English recognizer looks for the two
//! words (`crate::wake_sr`), checked by how they sound ([`Shape`]); it does not
//! understand everybody. Both take a few milliseconds per utterance and
//! nothing while it is quiet, and no sound leaves the PC. [`WakeListener`]
//! runs an ear on its own thread.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

use eframe::egui;
use serde::{Deserialize, Serialize};

use crate::clean;
use crate::voice::Mic;
use crate::wake_sr::WakeRecognizer;
use crate::wake_voice::{closest, Print};

const RATE: usize = 16_000;
const FRAME: usize = earshot::FRAME_SIZE;
/// Sound kept for looking back: an utterance's beginning and the room before it.
const KEEP: usize = RATE * 5;
/// A pause this long ends a phrase.
const PAUSE: usize = RATE * 224 / 1000;
/// Speech without a pause is looked at after this long (the call, then the request).
const LONG: usize = RATE * 1500 / 1000;
/// Shorter than this is a click or a cough.
const SHORTEST: usize = RATE * 280 / 1000;
/// Many say "Hey … PUNI" with a pause in the middle, up to most of a second. The
/// recognizer takes that for two sentences, so such pauses are closed first
/// (`clean::close_pauses`).
const REJOIN_GAP: usize = RATE;
const REJOIN_FIRST: usize = RATE * 700 / 1000;
/// The room before the voice: for measuring the noise, and for the recognizer.
const ROOM: usize = RATE * 800 / 1000;
const LEAD: usize = RATE / 4;
/// The level (RMS) recognizers are given.
const LEVEL: f32 = 3500.0;
/// The call alone is at most about this long once its pauses are closed.
const FIRST: usize = RATE;
/// This much speech behind the call is the request.
const REQUEST: usize = RATE * 300 / 1000;
/// People are quiet for a moment before they call somebody. Without that, in
/// the middle of talk, it has to be beyond doubt.
const BREATH: usize = RATE * 350 / 1000;
/// Somebody else talking in the background (a video, a television): speech that
/// falls this far below the loudest of a stretch is not its speaker any more …
const FAR_DB: f32 = 10.0;
/// … once it has been so for this many frames;
const FAR_HOLD: u32 = 12;
/// and after this much of it, speech this much louder is a new speaker: the call.
const NEARER_DB: f32 = 6.0;
const BACKGROUND: usize = RATE * 1200 / 1000;
/// Two doubtful calls within this time are a call: people say it again.
const AGAIN: u64 = RATE as u64 * 8;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sensitivity {
    Strict,
    Normal,
    Keen,
}

impl Sensitivity {
    pub fn from_id(id: &str) -> Self {
        match id {
            "strict" => Self::Strict,
            "keen" => Self::Keen,
            _ => Self::Normal,
        }
    }

    /// How sure the recognizer has to be: when the sound has the right shape
    /// beyond doubt, and when it only might.
    fn needed(self) -> (f32, f32) {
        match self {
            Self::Strict => (0.6, 0.85),
            Self::Normal => (0.35, 0.8),
            Self::Keen => (0.15, 0.6),
        }
    }

    /// How far from the calls it knows a call may be. Those of one voice are
    /// 0.5 to 0.8 apart, other words 0.85 and more.
    fn reach(self) -> f32 {
        match self {
            Self::Strict => 0.72,
            Self::Normal => 0.8,
            Self::Keen => 0.87,
        }
    }
}

/// The user's own "Hey PUNI", as descriptions of how it sounds.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Taught {
    pub calls: Vec<Print>,
}

/// A call for learning, in 10 ms steps, its pauses closed: longer ones have
/// more words in them.
const SHORTEST_CALL: usize = 50;
const LONGEST_CALL: usize = 100;
/// Calls in one lesson, and kept in all (the newest).
pub const LESSON: usize = 4;
const CALLS_KEPT: usize = 12;
/// A lesson ends when no call came for this long: whoever began it has gone.
const LESSON_WAITS: Duration = Duration::from_secs(60);

impl Taught {
    fn file() -> std::path::PathBuf {
        punibot_core::config::data_dir().join("wake.json")
    }

    pub fn load() -> Self {
        std::fs::read(Self::file()).ok().and_then(|b| serde_json::from_slice(&b).ok()).unwrap_or_default()
    }

    pub fn save(&self) {
        if let Ok(b) = serde_json::to_vec(self) {
            let _ = std::fs::write(Self::file(), b);
        }
    }

    /// Takes the calls of a lesson in.
    fn learn(&mut self, calls: Vec<Print>) {
        self.calls.extend(calls);
        let over = self.calls.len().saturating_sub(CALLS_KEPT);
        self.calls.drain(..over);
    }
}

/// A lesson that runs. What it hears counts once it has all its calls: talk in
/// the room after the user has left the page must not become their "Hey PUNI".
struct Class {
    calls: Vec<Print>,
    /// Things in a row that were no call like the others.
    unlike: u32,
    /// When it heard the last call, or began.
    at: Instant,
}

impl Class {
    fn new() -> Self {
        Self { calls: Vec::new(), unlike: 0, at: Instant::now() }
    }

    /// Whether this can be a call: neither too short nor too long for the two
    /// words, and like the ones before it.
    fn is_call(&self, p: &Print) -> bool {
        p.len() <= LONGEST_CALL && closest(&self.calls, p).is_none_or(|(apart, _)| apart <= 0.95)
    }

    /// Takes in what the ear has looked at since the last time (often nothing).
    fn hear(&mut self, mut looks: Vec<Print>, now: Instant) -> Option<Lesson> {
        // "Hey" alone is half a call: wait for the rest of it.
        looks.retain(|p| p.len() >= SHORTEST_CALL);
        if looks.is_empty() {
            return (now.saturating_duration_since(self.at) >= LESSON_WAITS).then_some(Lesson::Stopped);
        }
        let Some(call) = looks.into_iter().find(|p| self.is_call(p)) else {
            // The end of one call and the beginning of the next may be taken
            // for one: only several in a row are worth a word.
            self.unlike += 1;
            return (self.unlike >= 3).then_some(Lesson::Unclear);
        };
        self.calls.push(call);
        (self.unlike, self.at) = (0, now);
        (self.calls.len() == LESSON).then_some(Lesson::Learned)
    }
}

/// The call, in samples since the ear began.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Call {
    pub start: u64,
    pub end: u64,
    /// The speaker went on without a pause: the request follows at once.
    pub goes_on: bool,
    /// How loud the caller speaks (dBFS).
    pub db: f32,
}

/// How "Hey PUNI" sounds, whoever says it: bright (ey), dark (oo), bright (ee).
/// Most of what the recognizer takes for it by mistake does not go that way.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Shape {
    /// Brightness (dB) at the end of "hey", in the "u" and in the "i".
    ey: f32,
    u: f32,
    i: f32,
    /// Lengths of the two words (seconds).
    hey_s: f32,
    puni_s: f32,
}

impl Shape {
    fn of(piece: &[i16], words: &[(usize, usize)]) -> Option<Self> {
        let &[(a, b), (c, d)] = words else { return None };
        let s = clean::shape(piece);
        let at = |x: usize| (x / 160).min(s.len());
        let part = |from: usize, to: usize, p: f32| -> Option<f32> {
            let loud = s[from..to].iter().map(|x| x.0).fold(f32::MIN, f32::max);
            let mut v: Vec<f32> = s[from..to].iter().filter(|x| x.0 > loud - 18.0).map(|x| x.1).collect();
            v.sort_by(f32::total_cmp);
            (!v.is_empty()).then(|| v[((v.len() - 1) as f32 * p) as usize])
        };
        let (a, b, c, d) = (at(a), at(b), at(c), at(d));
        if b < a + 4 || d < c + 10 {
            return None;
        }
        Some(Self {
            ey: part(a + (b - a) / 3, b, 0.8)?,
            u: part(c, c + (d - c) * 6 / 10, 0.15)?,
            i: part(c + (d - c) * 6 / 10, d, 0.8)?,
            hey_s: (b - a) as f32 * 0.01,
            puni_s: (d - c) as f32 * 0.01,
        })
    }

    /// Whether it can be the call at all, and whether it is beyond doubt.
    fn fits(&self) -> (bool, bool) {
        let (ey, i) = (self.ey - self.u, self.i - self.u);
        let fits = ey >= 10.0 && i >= 4.0 && (0.13..=0.5).contains(&self.hey_s) && (0.18..=1.3).contains(&self.puni_s);
        (fits, fits && ey >= 14.0 && i >= 10.0 && self.u <= -20.0)
    }
}

enum State {
    Quiet,
    Voice {
        start: u64,
        /// Quiet before it (samples).
        breath: u64,
        last: u64,
        /// The beginning of this stretch was looked at already.
        looked: bool,
        /// How loud it is (dBFS): at its loudest now, and over the last second.
        loud: f32,
        usual: f32,
        /// Frames since it was last about as loud as that.
        far: u32,
    },
}

pub struct Ear {
    vad: earshot::Detector,
    /// Windows' recognizer, when there is one.
    recognizer: Option<WakeRecognizer>,
    kept: VecDeque<i16>,
    /// Samples taken in; `kept` ends here.
    now: u64,
    pending: Vec<i16>,
    state: State,
    /// Voice in the last frames, newest bit first.
    recent: u32,
    /// The same for speech much louder than what went on before.
    nearer: u32,
    /// The last short stretch (from, to, the quiet before it), to put "Hey …
    /// PUNI" together.
    before: Option<(u64, u64, u64)>,
    /// Where the last voice ended.
    voice_end: u64,
    /// Loudness of the room and of the voices in it (RMS), for the detector's gain.
    room: f32,
    loud: f32,
    /// Where the last doubtful call was.
    doubtful: Option<u64>,
    pub sensitivity: Sensitivity,
    pub taught: Taught,
    /// What was looked at since this was emptied last, for lessons: "Hey …
    /// PUNI" with a pause in it is looked at whole, then its second half.
    pub prints: Vec<Print>,
    /// Do not look for the call now (a recording runs).
    pub deaf: bool,
}

impl Ear {
    /// Stays on the thread it was made on.
    pub fn new(taught: Taught, sensitivity: Sensitivity) -> Self {
        let recognizer = WakeRecognizer::new().ok();
        Self {
            vad: earshot::Detector::default(),
            recognizer,
            kept: VecDeque::with_capacity(KEEP + RATE),
            now: 0,
            pending: Vec::new(),
            state: State::Quiet,
            recent: 0,
            nearer: 0,
            before: None,
            voice_end: 0,
            room: 60.0,
            loud: 0.0,
            doubtful: None,
            sensitivity,
            taught,
            prints: Vec::new(),
            deaf: false,
        }
    }

    /// The same sound at a level the detector knows: quiet microphones are
    /// turned up, as far as the room's noise allows.
    fn voice_in(&mut self, frame: &[i16]) -> bool {
        let rms = (frame.iter().map(|&s| (s as f32).powi(2)).sum::<f32>() / frame.len() as f32).sqrt().max(0.5);
        self.room += (rms - self.room) * if rms < self.room { 0.2 } else { 0.0015 };
        self.loud = if rms > self.loud { self.loud + (rms - self.loud) * 0.3 } else { self.loud * 0.9995 };
        let gain = (2500.0 / self.loud.max(1.0)).min(110.0 / self.room.max(1.0)).clamp(1.0, 40.0);
        if gain < 1.2 {
            return self.vad.predict(frame).is_voice();
        }
        let louder: Vec<i16> = frame.iter().map(|&s| (s as f32 * gain).clamp(-32_000.0, 32_000.0) as i16).collect();
        self.vad.predict(&louder).is_voice()
    }

    fn piece(&self, from: u64, to: u64) -> Vec<i16> {
        let first = self.now - self.kept.len() as u64;
        let a = (from.max(first) - first) as usize;
        let b = (to.max(first) - first) as usize;
        self.kept.range(a..b.min(self.kept.len()).max(a)).copied().collect()
    }

    /// Takes in 16 kHz samples; returns a call as soon as it was heard.
    pub fn feed(&mut self, samples: &[i16]) -> Option<Call> {
        self.pending.extend_from_slice(samples);
        let mut call = None;
        let mut at = 0;
        while self.pending.len() - at >= FRAME {
            let frame: Vec<i16> = self.pending[at..at + FRAME].to_vec();
            at += FRAME;
            self.kept.extend(frame.iter());
            self.now += FRAME as u64;
            if self.kept.len() > KEEP {
                self.kept.drain(..self.kept.len() - KEEP);
            }
            let voice = self.voice_in(&frame);
            let rms = (frame.iter().map(|&s| (s as f32).powi(2)).sum::<f32>() / frame.len() as f32).sqrt();
            let db = 20.0 * (rms.max(0.1) / 32_768.0).log10();
            call = self.step(voice, db).or(call);
        }
        self.pending.drain(..at);
        call
    }

    fn step(&mut self, voice: bool, db: f32) -> Option<Call> {
        self.recent = self.recent << 1 | voice as u32;
        match self.state {
            State::Quiet => {
                // Three of the last four frames: it begins with the first of them.
                if voice && (self.recent & 0b1111).count_ones() >= 3 {
                    let back = if self.recent & 0b1000 != 0 { 4 } else { 3 };
                    let start = self.now - (back * FRAME) as u64;
                    self.state = State::Voice { start, breath: start.saturating_sub(self.voice_end), last: self.now, looked: false, loud: db, usual: db, far: 0 };
                }
                None
            }
            State::Voice { start, breath, last, looked, loud, usual, far } => {
                let loud = if voice && db > loud { loud + (db - loud) * 0.3 } else { loud };
                let usual = usual + (db - usual) * if db > usual { 0.04 } else { 0.006 };
                let far = if db > loud - FAR_DB { 0 } else { far + 1 };
                // Others went on for a while, and now somebody near speaks up.
                self.nearer = self.nearer << 1 | (voice && db > usual + NEARER_DB) as u32;
                if (self.now - start) as usize >= BACKGROUND && (self.nearer & 0b1111).count_ones() >= 3 {
                    let start = self.now - 4 * FRAME as u64;
                    self.before = None;
                    self.state = State::Voice { start, breath: (BREATH as u64).max(breath), last: self.now, looked: false, loud: db, usual: db, far: 0 };
                    return None;
                }
                let last = if voice && far <= FAR_HOLD { self.now } else { last };
                let quiet = (self.now - last) as usize;
                let spoken = (last - start) as usize;
                self.state = State::Voice { start, breath, last, looked, loud, usual, far };
                if quiet >= PAUSE {
                    self.state = State::Quiet;
                    self.recent = 0;
                    self.voice_end = last;
                    let joined = self.before.filter(|(_, end, _)| (start - end) as usize <= REJOIN_GAP);
                    self.before = (spoken <= REJOIN_FIRST).then_some((start, last, breath));
                    if looked {
                        return None;
                    }
                    if let Some((first, _, breath)) = joined {
                        if let Some(call) = self.look(first, last, breath, false) {
                            return Some(call);
                        }
                    }
                    return if spoken >= SHORTEST { self.look(start, last, breath, false) } else { None };
                }
                if !looked && spoken >= LONG {
                    self.state = State::Voice { start, breath, last, looked: true, loud, usual, far };
                    return self.look(start, last, breath, true);
                }
                None
            }
        }
    }

    /// The speech from `start` until now, cleaned and with its pauses closed.
    fn clean(&self, start: u64) -> Piece {
        let from = start.saturating_sub(ROOM as u64).max(self.now - self.kept.len() as u64);
        let cleaned = clean::denoise(&self.piece(from, self.now));
        let skip = ((start - from) as usize).saturating_sub(LEAD);
        let lead = (start - from) as usize - skip;
        let (mut sound, cuts) = clean::close_pauses(&cleaned[skip.min(cleaned.len())..], lead);
        clean::set_level(&mut sound, LEVEL);
        Piece { sound, lead, cuts, from: from + skip as u64 }
    }

    /// Looks for the call in the speech from `start` to `last`, after `breath` of quiet.
    fn look(&mut self, start: u64, last: u64, breath: u64, goes_on: bool) -> Option<Call> {
        if self.deaf {
            return None;
        }
        let piece = self.clean(start);
        let speech = &piece.sound[piece.lead.min(piece.sound.len())..];
        let print = Print::of(speech);
        let alone = breath as usize >= BREATH;
        // With a request behind it the call is compared without that, too: the
        // rest of the sentence would colour how it sounds.
        let first = (speech.len() > FIRST + FIRST / 5).then(|| Print::of(&speech[..FIRST])).flatten();
        let found = [print.as_ref(), first.as_ref()].into_iter().flatten().filter_map(|p| closest(&self.taught.calls, p)).min_by(|a, b| a.0.total_cmp(&b.0));
        let end = match found {
            Some((apart, step)) => {
                #[cfg(debug_assertions)]
                eprintln!("wake: {apart:.2} from the known calls at {:.2} s", start as f32 / RATE as f32);
                // In the middle of talk it has to be closer.
                let reach = self.sensitivity.reach() - if alone { 0.0 } else { 0.08 };
                (apart <= reach).then(|| piece.before(piece.lead + (step + 2) * 160))
            }
            None if self.taught.calls.is_empty() => self.recognize(&piece, start, alone),
            None => None,
        };
        self.prints.extend(print);
        let end = end?;
        self.doubtful = None;
        self.before = None;
        // The same measure as the recorder's: the louder frames of the two words.
        let db = 20.0 * (clean::speech_level(&self.piece(start, end)).max(0.01) / 32_768.0).log10();
        Some(Call { start, end, goes_on: goes_on || last.saturating_sub(end) as usize >= REQUEST, db })
    }

    /// Where the call ends, if Windows' recognizer finds it in the piece.
    fn recognize(&mut self, piece: &Piece, start: u64, alone: bool) -> Option<u64> {
        let h = self.recognizer.as_ref()?.hear(&piece.sound)?;
        let shape = Shape::of(&piece.sound, &h.words);
        #[cfg(debug_assertions)]
        eprintln!("wake: heard {:?} {:.2} at {:.2} s, {shape:.1?}", h.phrase, h.confidence, start as f32 / RATE as f32);
        #[cfg(not(debug_assertions))]
        let _ = start;
        let (fits, surely) = shape.map_or((false, false), |s| s.fits());
        if !h.is_wake() || !fits {
            return None;
        }
        let (sure, unsure) = self.sensitivity.needed();
        let mut called = h.confidence >= if surely && alone { sure } else { unsure };
        // Said twice, it was meant.
        if !called && alone && h.confidence >= sure * 0.4 {
            called = self.doubtful.is_some_and(|at| self.now - at < AGAIN);
            self.doubtful = Some(self.now);
        }
        called.then(|| piece.before(h.end))
    }
}

/// An utterance made ready for recognizing.
struct Piece {
    sound: Vec<i16>,
    /// The voice begins here; before it is a little of the room.
    lead: usize,
    /// What [`clean::close_pauses`] cut out.
    cuts: Vec<(usize, usize)>,
    /// Where `sound` begins, in the ear's samples.
    from: u64,
}

impl Piece {
    /// Where a place in the piece was before it was cut.
    fn before(&self, at: usize) -> u64 {
        self.from + clean::before_cuts(at, &self.cuts) as u64
    }
}

/// How a lesson on the Settings page went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Lesson {
    /// All calls were taken in.
    Learned,
    /// The last thing heard was no call like the others.
    Unclear,
    /// It was broken off, and nothing of it was kept.
    Stopped,
}

struct Control {
    stop: AtomicBool,
    deaf: AtomicBool,
    sensitivity: AtomicU8,
    lesson: Mutex<Option<Class>>,
    learned: Mutex<Option<Lesson>>,
    taught: Mutex<Taught>,
    forget: AtomicBool,
}

impl Control {
    fn new(taught: Taught, sensitivity: Sensitivity) -> Self {
        Self {
            stop: AtomicBool::new(false),
            deaf: AtomicBool::new(false),
            sensitivity: AtomicU8::new(sensitivity as u8),
            lesson: Mutex::new(None),
            learned: Mutex::new(None),
            taught: Mutex::new(taught),
            forget: AtomicBool::new(false),
        }
    }

    /// What the ear has looked at goes to the lesson that runs, if one does:
    /// `true` then, and nothing of it is a call. `known`: what the ear knows.
    fn teach(&self, looks: Vec<Print>, known: &mut Taught, now: Instant) -> bool {
        let mut lesson = self.lesson.lock().unwrap();
        let Some(class) = lesson.as_mut() else { return false };
        let told = class.hear(looks, now);
        let calls = if told == Some(Lesson::Learned) { std::mem::take(&mut class.calls) } else { Vec::new() };
        if matches!(told, Some(Lesson::Learned | Lesson::Stopped)) {
            *lesson = None;
        }
        // (The window asks for the lesson in every frame: it does not wait for the file.)
        drop(lesson);
        if told.is_some() {
            *self.learned.lock().unwrap() = told;
        }
        if !calls.is_empty() {
            known.learn(calls);
            *self.taught.lock().unwrap() = known.clone();
            known.save();
        }
        true
    }
}

pub struct WakeListener {
    control: Arc<Control>,
    calls: mpsc::Receiver<Call>,
}

impl WakeListener {
    /// Listens to `mic` until dropped. Positions in a [`Call`] are the microphone's.
    pub fn start(mic: Arc<Mic>, sensitivity: Sensitivity, ctx: egui::Context) -> Self {
        let taught = Taught::load();
        let control = Arc::new(Control::new(taught.clone(), sensitivity));
        let (tx, calls) = mpsc::channel();
        let c = control.clone();
        let _ = std::thread::Builder::new().name("puni-wake".into()).spawn(move || {
            let mut ear = Ear::new(taught, sensitivity);
            let mut at = mic.now();
            let origin = at;
            while !c.stop.load(Ordering::Relaxed) {
                std::thread::sleep(Duration::from_millis(48));
                let (from, samples) = mic.read(at);
                // A gap (the PC slept): begin anew at what there is.
                at = from + samples.len() as u64;
                if samples.is_empty() {
                    continue;
                }
                ear.deaf = c.deaf.load(Ordering::Relaxed) && c.lesson.lock().unwrap().is_none();
                ear.sensitivity = match c.sensitivity.load(Ordering::Relaxed) {
                    0 => Sensitivity::Strict,
                    2 => Sensitivity::Keen,
                    _ => Sensitivity::Normal,
                };
                if c.forget.swap(false, Ordering::Relaxed) {
                    ear.taught = Taught::default();
                    ear.taught.save();
                    *c.taught.lock().unwrap() = ear.taught.clone();
                }
                ear.prints.clear();
                let call = ear.feed(&samples);
                // (The page draws all the time while a lesson runs: its spinner turns.)
                if c.teach(std::mem::take(&mut ear.prints), &mut ear.taught, Instant::now()) {
                    continue;
                }
                if let Some(call) = call {
                    // The ear counts from where it began to listen.
                    let shift = at - ear.now - ear.pending.len() as u64;
                    debug_assert!(shift >= origin);
                    let _ = tx.send(Call { start: call.start + shift, end: call.end + shift, ..call });
                    ctx.request_repaint();
                }
            }
        });
        Self { control, calls }
    }

    /// The call heard since the last time, if any.
    pub fn take_call(&self) -> Option<Call> {
        self.calls.try_iter().last()
    }

    /// Stops looking for the call (a recording runs), or goes on.
    pub fn set_deaf(&self, deaf: bool) {
        self.control.deaf.store(deaf, Ordering::Relaxed);
    }

    pub fn set_sensitivity(&self, s: Sensitivity) {
        self.control.sensitivity.store(s as u8, Ordering::Relaxed);
    }

    /// The next [`LESSON`] utterances are "Hey PUNI" for learning.
    pub fn begin_lesson(&self) {
        *self.control.learned.lock().unwrap() = None;
        *self.control.lesson.lock().unwrap() = Some(Class::new());
    }

    /// Breaks off the lesson that runs, if one does: what it has heard is
    /// dropped, and calls are answered again at once.
    pub fn cancel_lesson(&self) {
        let ran = self.control.lesson.lock().unwrap().take().is_some();
        if ran {
            *self.control.learned.lock().unwrap() = Some(Lesson::Stopped);
        }
    }

    /// Calls still to hear in the running lesson (0: none runs).
    pub fn lesson(&self) -> usize {
        self.control.lesson.lock().unwrap().as_ref().map_or(0, |l| LESSON - l.calls.len().min(LESSON))
    }

    pub fn take_learned(&self) -> Option<Lesson> {
        self.control.learned.lock().unwrap().take()
    }

    pub fn taught(&self) -> Taught {
        self.control.taught.lock().unwrap().clone()
    }

    pub fn forget(&self) {
        self.control.forget.store(true, Ordering::Relaxed);
    }
}

impl Drop for WakeListener {
    fn drop(&mut self) {
        self.control.stop.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Three tones one after the other stand for the words.
    fn say(f: [f32; 3], secs: f32) -> Print {
        let x: Vec<i16> = f.iter().flat_map(|hz| (0..(secs * 16_000.0) as usize).map(move |i| ((i as f32 * hz * std::f32::consts::TAU / 16_000.0).sin() * 5000.0) as i16)).collect();
        Print::of(&x).unwrap()
    }

    const CALL: [f32; 3] = [500.0, 900.0, 2400.0];

    #[test]
    fn a_lesson_takes_calls_that_are_alike() {
        let now = Instant::now();
        let mut l = Class::new();
        for secs in [0.25, 0.27, 0.24] {
            assert_eq!(l.hear(vec![say(CALL, secs)], now), None, "{secs}");
        }
        // Something else, too short, too long.
        for p in [say([3000.0, 300.0, 700.0], 0.25), say(CALL, 0.13), say(CALL, 0.7)] {
            assert_eq!(l.hear(vec![p], now), None);
        }
        assert_eq!(l.hear(vec![say(CALL, 0.7)], now), Some(Lesson::Unclear), "several in a row");
        assert_eq!(l.calls.len(), 3);
        // "Hey … PUNI" is looked at whole and in part: one of them is the call.
        assert_eq!(l.hear(vec![say(CALL, 0.7), say(CALL, 0.25)], now), Some(Lesson::Learned));
        let mut t = Taught::default();
        t.learn(l.calls);
        assert_eq!(t.calls.len(), LESSON);
        t.learn(vec![say(CALL, 0.25); CALLS_KEPT - 2]);
        assert_eq!((t.calls.len(), &t.calls[0]), (CALLS_KEPT, &say(CALL, 0.24)), "the newest stay");
        let json = serde_json::to_vec(&t).unwrap();
        assert_eq!(serde_json::from_slice::<Taught>(&json).unwrap(), t);
        // The file of an earlier build is no obstacle.
        assert_eq!(serde_json::from_str::<Taught>(r#"{"phrases":["hey puno"],"lessons":2}"#).unwrap(), Taught::default());
    }

    /// Settings closed after one or two calls: talk in the room was learned as
    /// "Hey PUNI", and real calls were not answered.
    #[test]
    fn a_lesson_that_is_broken_off_teaches_nothing() {
        let mut known = Taught { calls: vec![say(CALL, 0.26)] };
        let before = known.clone();
        let w = WakeListener { control: Arc::new(Control::new(known.clone(), Sensitivity::Normal)), calls: mpsc::channel().1 };
        let c = w.control.clone();
        let call = || vec![say(CALL, 0.25)];
        let at = |secs: u64| Instant::now() + Duration::from_secs(secs);
        // No lesson: a call is a call, and there is nothing to break off or to tell.
        assert!(!c.teach(call(), &mut known, at(0)));
        w.cancel_lesson();
        assert_eq!((w.lesson(), w.take_learned()), (0, None));
        // The page is left after two calls.
        w.begin_lesson();
        assert!(c.teach(call(), &mut known, at(0)) && c.teach(call(), &mut known, at(2)));
        assert_eq!((w.lesson(), w.take_learned()), (LESSON - 2, None));
        w.cancel_lesson();
        assert_eq!((w.lesson(), w.take_learned()), (0, Some(Lesson::Stopped)));
        assert!(!c.teach(call(), &mut known, at(3)), "calls are answered again");
        assert!(known == before && w.taught() == before);
        // Nobody calls any more, whatever else is said in the room.
        w.begin_lesson();
        assert!(c.teach(call(), &mut known, at(30)));
        assert!(c.teach(vec![say([3000.0, 300.0, 700.0], 0.25)], &mut known, at(80)));
        assert!(c.teach(Vec::new(), &mut known, at(85)));
        assert_eq!((w.lesson(), w.take_learned()), (LESSON - 1, None));
        assert!(c.teach(Vec::new(), &mut known, at(95)));
        assert_eq!((w.lesson(), w.take_learned()), (0, Some(Lesson::Stopped)));
        assert!(!c.teach(call(), &mut known, at(96)));
        assert!(known == before && w.taught() == before);
        // Taken slowly to its end, it begins anew and is learned.
        w.begin_lesson();
        for i in 1..=LESSON as u64 {
            assert!(c.teach(call(), &mut known, at(i * 40)));
        }
        assert_eq!((w.lesson(), w.take_learned()), (0, Some(Lesson::Learned)));
        assert!(known.calls.len() == 1 + LESSON && w.taught() == known);
        assert!(!c.teach(call(), &mut known, at(200)));
    }

    #[test]
    fn the_shape_is_bright_dark_bright() {
        // "ey", "oo", "ee" as sums of their formants, with the two words' places.
        let vowel = |f1: f32, f2: f32, strength: f32, secs: f32| {
            (0..(secs * 16_000.0) as usize).map(move |i| {
                let t = i as f32 / 16_000.0 * std::f32::consts::TAU;
                ((t * f1).sin() * 5000.0 + (t * f2).sin() * strength) as i16
            })
        };
        let say = |middle: (f32, f32, f32)| -> Vec<i16> { vowel(450.0, 2100.0, 1800.0, 0.22).chain(vowel(middle.0, middle.1, middle.2, 0.22)).chain(vowel(320.0, 2500.0, 1800.0, 0.2)).collect() };
        let words = [(0, 3520), (3520, 10_240)];
        let puni = Shape::of(&say((350.0, 800.0, 1500.0)), &words).unwrap();
        assert_eq!(puni.fits(), (true, true), "{puni:?}");
        // "hey penny": nothing dark in the middle.
        let penny = Shape::of(&say((600.0, 1900.0, 1800.0)), &words).unwrap();
        assert!(!penny.fits().0, "{penny:?}");
        assert!(Shape::of(&[0; 4000], &words[..1]).is_none());
    }

    fn wav(path: &std::path::Path) -> Vec<i16> {
        std::fs::read(path).unwrap()[44..].chunks_exact(2).map(|c| i16::from_le_bytes([c[0], c[1]])).collect()
    }

    /// `PUNI_WAKE_CALLS` and `PUNI_WAKE_TALK`: folders (`;` between) of 16 kHz WAV
    /// files with one call each, and without any. Prints how many calls are heard
    /// and how often talk is taken for one, with the voice taught in `PUNIBOT_HOME`.
    #[test]
    #[ignore]
    fn measure_on_recordings() {
        let files = |var: &str| -> Vec<(String, Vec<std::path::PathBuf>)> {
            let dirs = std::env::var(var).unwrap_or_default();
            dirs.split(';')
                .filter(|d| !d.is_empty())
                .map(|d| {
                    let mut f: Vec<_> = std::fs::read_dir(d).unwrap().flatten().map(|f| f.path()).filter(|p| p.extension().is_some_and(|x| x == "wav")).collect();
                    f.sort();
                    (d.rsplit(['/', '\\']).next().unwrap().to_string(), f)
                })
                .collect()
        };
        for s in [Sensitivity::Strict, Sensitivity::Normal, Sensitivity::Keen] {
            for (name, list) in files("PUNI_WAKE_CALLS") {
                let mut ear = Ear::new(Taught::load(), s);
                let mut n = 0;
                let mut goes_on = 0;
                for f in &list {
                    ear.doubtful = None;
                    let call = ear.feed(&wav(f)).or(ear.feed(&vec![3i16; RATE]));
                    n += call.is_some() as u32;
                    goes_on += call.is_some_and(|c| c.goes_on) as u32;
                }
                println!("{s:?} {name}: {n} of {} calls ({goes_on} with the request behind)", list.len());
            }
            for (name, list) in files("PUNI_WAKE_TALK") {
                let mut ear = Ear::new(Taught::load(), s);
                let (mut secs, mut wrong) = (0.0, Vec::new());
                for f in &list {
                    let x = wav(f);
                    secs += x.len() as f32 / RATE as f32;
                    if ear.feed(&x).is_some() {
                        wrong.push(f.file_stem().unwrap().to_string_lossy().to_string());
                    }
                }
                println!("{s:?} {name}: {} false calls in {:.1} hours {:?}", wrong.len(), secs / 3600.0, &wrong[..wrong.len().min(8)]);
            }
        }
    }
}
