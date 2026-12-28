//! Talking with PUNI: the microphone in, spoken answers out.
//!
//! "Hey PUNI" ([`crate::wake`]) begins a conversation from anywhere: when the
//! request follows in the same breath it is taken along, else PUNI asks what
//! it can do and the microphone is open. [`Talk::start_conversation`] (the
//! microphone button) does the same without the call.
//!
//! **Listening until the speaker is done** ([`Listening`]): at each pause the
//! new piece of speech is transcribed at once (each piece once, so it costs no
//! more), and the words say what the pause means (`punibot_core::talk_end`): a
//! finished sentence is sent soon, one that hangs on "và" or "thì" waits for
//! its rest, longer for people who think in long pauses. What still was cut
//! off the model notices (`voice_wait`): the microphone simply opens again.
//!
//! In a conversation it listens again once the answer has been said; a long
//! silence ends it. A goodbye ("tạm biệt", "thôi, cảm ơn nhé", or what the
//! model marks with `[bye]`, the `voice_bye` event) is answered, and the
//! conversation ends once that answer has been said; "dừng lại" ends it at once. The answer of a chat marked with
//! [`Talk::begin_reply`] is read aloud as it streams in, up to the first code
//! block or table. When the turn used tools (code, files …) only the opening
//! of the final answer is said. The moods the model puts between its words
//! ([`Talk::on_mood`]) come out when those words are heard. Starting to record
//! stops any speech, so PUNI never hears itself; "Hey PUNI" interrupts it.
//! When the work waits for the user on the screen (a permission, a question, a
//! plan), one line says so ([`Talk::on_need`]): who talks may not be looking.

use std::collections::HashMap;
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};

use eframe::egui;
use punibot_core::config::TtsConfig;
use punibot_core::runtime::Runtime;
use punibot_core::state::AppState;
use punibot_core::talk_end::{self, Ending};
use punibot_core::tts;

use crate::docks::Need;
use crate::speech::Speaker;
use crate::voice::{Mic, Recorder};
use crate::wake::{Sensitivity, WakeListener};

/// A pause of this length: transcribe what was said up to it.
const LOOK_AFTER: Duration = Duration::from_millis(500);
/// How long a pause must be in all before the words are sent …
const AFTER_DONE: Duration = Duration::from_millis(800);
const AFTER_UNSURE: Duration = Duration::from_millis(1400);
/// … and when something has to follow.
const AFTER_OPEN: Duration = Duration::from_millis(3200);
/// Speech needed before a pause counts, and for another piece.
const MIN_SPEECH: Duration = Duration::from_millis(300);
const MIN_PIECE: Duration = Duration::from_millis(160);
/// Give up when nothing was said for this long.
const NOTHING_SAID: Duration = Duration::from_secs(12);
/// In a conversation: end it when nothing was said for this long.
const CONVERSATION_IDLE: Duration = Duration::from_secs(10);
/// Leave this long after PUNI stops talking before listening again.
const AFTER_SPEECH: Duration = Duration::from_millis(450);
/// Opening the microphone takes longer than this when somebody is asked first.
const SLOW_TO_OPEN: Duration = Duration::from_secs(3);
/// After "Hey PUNI": the request follows within this time, or PUNI asks.
const GOES_ON: Duration = Duration::from_millis(380);
/// The question has to begin within this time, or a chime takes its place.
const ASK_WITHIN: Duration = Duration::from_millis(2500);
/// When no answer is heard by then, PUNI says that it is thinking.
const STILL_THINKING: Duration = Duration::from_millis(3000);
/// Several things that wait for the user shortly after each other are one line.
const SAID_JUST_NOW: Duration = Duration::from_secs(10);
/// The part of a worked-on answer that is said.
const SUMMARY_CHARS: usize = 320;
/// Speech speed, to place moods within a spoken piece (characters a second).
const CHARS_PER_SECOND: f32 = 15.0;
/// Characters that mark moods in text on its way to the speaker.
const MARK: u32 = 0xE000;

/// What PUNI says when called.
const PROMPTS_VI: [&str; 3] = ["Bạn cần gì nè?", "Mình nghe đây, bạn cần gì?", "Ơi, bạn cần gì?"];
const PROMPTS_EN: [&str; 3] = ["What do you need?", "I'm listening. What's up?", "Yes? What can I do?"];

/// What PUNI says when the answer takes a while.
const FILLERS_VI: [&str; 3] = ["Chờ mình chút nhé.", "Để mình xem nào.", "Ừm, mình đang nghĩ."];
const FILLERS_EN: [&str; 3] = ["One moment.", "Let me see.", "Hmm, let me think."];

/// What PUNI says when the work waits for the user on the screen.
fn need_line(need: Need) -> &'static str {
    match (need, punibot_core::island::ui_vi()) {
        (Need::Permission, true) => "Mình cần bạn cho phép trên màn hình nhé.",
        (Need::Permission, false) => "I need your permission on the screen.",
        (Need::Answer, true) => "Mình có câu hỏi cho bạn trên màn hình nhé.",
        (Need::Answer, false) => "I have a question for you on the screen.",
        (Need::PlanDecision, true) => "Kế hoạch xong rồi, bạn xem trên màn hình rồi quyết định nhé.",
        (Need::PlanDecision, false) => "The plan is ready. Have a look at the screen and decide.",
    }
}

fn fillers() -> &'static [&'static str; 3] {
    if punibot_core::island::ui_vi() {
        &FILLERS_VI
    } else {
        &FILLERS_EN
    }
}

fn prompts() -> &'static [&'static str; 3] {
    if punibot_core::island::ui_vi() {
        &PROMPTS_VI
    } else {
        &PROMPTS_EN
    }
}

/// The answer of one chat being read aloud.
struct Reading {
    splitter: tts::Splitter,
    /// Tools ran in this turn: only the opening of the final answer is said.
    worked: bool,
    /// The result of the work was handed over (`on_final_answer`).
    finished: bool,
    /// The answer whose words come in pieces, and which of them the speaker has
    /// got. One that a rule of the owner's holds back comes whole
    /// (`punibot_core::rules`).
    stream: String,
    given: String,
    again: Option<Again>,
}

/// An answer that was taken back while it was read: a request that is made
/// again, or a draft the owner's rules turned down.
struct Again {
    /// What the speaker had got of it, and how far what comes now is the same.
    given: String,
    same: usize,
    /// What came until then: said from here when it turns out to be another answer.
    held: Vec<String>,
}

impl Reading {
    fn new(cfg: &TtsConfig) -> Self {
        let keep_tags = tts::supports_tags(&tts::model_id(cfg));
        let splitter = tts::Splitter::new(cfg.max_chars.max(40) as usize, keep_tags).stop_at_blocks();
        Self { splitter, worked: false, finished: false, stream: String::new(), given: String::new(), again: None }
    }

    /// What of this piece is to be said, and whether everything before it has
    /// to stop. An answer that begins again as it did is not said twice; one
    /// that turns out to be another is said from its start.
    fn next(&mut self, chunk: String) -> (Vec<String>, bool) {
        let new = letters(&chunk);
        let Some(mut a) = self.again.take() else {
            self.given.push_str(&new);
            return (vec![chunk], false);
        };
        let rest = &a.given[a.same..];
        if rest.len() > new.len() && rest.starts_with(&new) {
            a.same += new.len();
            a.held.push(chunk);
            self.again = Some(a);
            return (Vec::new(), false);
        }
        if let Some(more) = new.strip_prefix(rest) {
            // As far as it was said, and on behind it.
            let chunk = behind(&chunk, rest.chars().count());
            self.given = a.given + more;
            return (vec![chunk], false);
        }
        a.held.push(chunk);
        self.given = letters(&a.held.concat());
        (a.held, true)
    }

    /// The words of another answer come now. One that was taken back is
    /// compared with it; one that is complete is not.
    fn begins(&mut self, stream_id: &str) {
        self.stream = stream_id.to_string();
        if self.again.is_none() {
            self.given.clear();
        }
    }

    /// What the whole answer has behind the words the speaker has got.
    fn missing(&mut self, mut splitter: tts::Splitter, text: &str) -> Option<String> {
        let mut all = splitter.push(text);
        all.extend(splitter.finish());
        let all = all.join(" ");
        let more = letters(&all).strip_prefix(&self.given).filter(|m| !m.is_empty())?.to_string();
        let words = behind(&all, self.given.chars().count());
        self.given.push_str(&more);
        Some(words)
    }
}

/// What two readings of the same words have in common.
fn letters(t: &str) -> String {
    t.chars().filter(|c| c.is_alphanumeric()).flat_map(char::to_lowercase).collect()
}

/// The text behind its first `n` letters.
fn behind(t: &str, n: usize) -> String {
    let mut left = n;
    let rest = t.trim_start_matches(|c: char| {
        let of = letters(c.encode_utf8(&mut [0; 4])).chars().count();
        let gone = left > 0 || of == 0 && !is_mark(c);
        left = left.saturating_sub(of);
        gone
    });
    rest.to_string()
}

/// A mood and the gesture that goes with it, by name.
pub type MoodCue = (String, Option<String>);

/// A piece of speech being transcribed.
struct Piece {
    rx: mpsc::Receiver<Result<String, String>>,
    /// Where it ends, in the microphone's positions and in speech heard.
    upto: u64,
    voiced: Duration,
}

/// Somebody is speaking to PUNI.
struct Listening {
    recorder: Recorder,
    /// What was said between the pauses.
    parts: Vec<String>,
    /// Transcribed up to here.
    done: u64,
    voiced_done: Duration,
    piece: Option<Piece>,
    /// It begins with "Hey PUNI".
    called: bool,
    /// Speech from before the recorder began to count.
    before: Duration,
    last_quiet: Duration,
    /// Pieces in a row without a word in them.
    blanks: u8,
    /// The newest piece could not be transcribed and is tried once more.
    failed: bool,
    /// Send it now (the button, or the recording is full).
    now: bool,
}

/// What the microphone is used for at the moment.
enum Round {
    Idle,
    /// The microphone is being opened to listen (Windows or an antivirus may ask
    /// the user first, which can take a while).
    Opening,
    /// "Hey PUNI" was heard: does the request follow at once?
    Called { recorder: Recorder, since: Instant },
    /// PUNI asks what it can do.
    Asking { since: Instant, chimed: bool },
    Listening(Listening),
}

enum Said {
    Words(String),
    Nothing,
    Failed(String),
}

/// How the words so far end decides how long a pause may be. `habit` is how
/// long this speaker's pauses within a sentence usually are.
fn pause_needed(text: &str, habit: Duration) -> Duration {
    match talk_end::ending(text) {
        Ending::Done => AFTER_DONE.max(habit.mul_f32(1.1)).min(Duration::from_millis(1300)),
        Ending::Unsure => AFTER_UNSURE.max(habit.mul_f32(1.6)).min(Duration::from_millis(2200)),
        Ending::Open => AFTER_OPEN,
    }
}

impl Listening {
    fn new(recorder: Recorder, called: bool, before: Duration) -> Self {
        let done = recorder.from();
        Self {
            recorder,
            parts: Vec::new(),
            done,
            voiced_done: Duration::ZERO,
            piece: None,
            called,
            before,
            last_quiet: Duration::ZERO,
            blanks: 0,
            failed: false,
            now: false,
        }
    }

    /// The words so far, without the call in front of them.
    fn text(&self) -> String {
        let all = talk_end::join(&self.parts);
        match self.called.then(|| talk_end::after_call(&all)).flatten() {
            Some(rest) => {
                let mut c = rest.chars();
                c.next().map(|f| f.to_uppercase().collect::<String>() + c.as_str()).unwrap_or_default()
            }
            None => all,
        }
    }

    /// The words so far when the rest could not be understood. Talk that was no
    /// call to PUNI is none of its business.
    fn unsent(&self) -> Option<String> {
        let to_puni = !self.called || talk_end::after_call(&talk_end::join(&self.parts)).is_some();
        Some(self.text()).filter(|t| to_puni && t.chars().any(char::is_alphanumeric))
    }

    /// One look at how it goes; `auto`: a pause may end it.
    fn step(&mut self, auto: bool, idle: Duration, habit: &mut Duration, transcribe: impl FnOnce(Vec<i16>) -> mpsc::Receiver<Result<String, String>>) -> Option<Said> {
        let quiet = self.recorder.quiet();
        let voiced = self.recorder.voiced() + self.before;
        // They went on after a pause: that is how long their pauses are.
        if quiet < self.last_quiet && self.last_quiet >= LOOK_AFTER && self.last_quiet < AFTER_OPEN && !self.parts.is_empty() {
            // One long thought does not make a slow speaker.
            *habit = habit.mul_f32(0.7) + self.last_quiet.min(Duration::from_millis(1600)).mul_f32(0.3);
        }
        self.last_quiet = quiet;
        if let Some(p) = &self.piece {
            match p.rx.try_recv() {
                Ok(Ok(text)) => {
                    (self.done, self.voiced_done) = (p.upto, p.voiced);
                    self.recorder.understood(self.done);
                    self.piece = None;
                    self.failed = false;
                    if text.trim().is_empty() {
                        self.blanks += 1;
                    } else {
                        self.blanks = 0;
                        self.parts.push(text);
                    }
                }
                // The connection may have dropped for a moment, and the sound is
                // still there: once more, with what was said since.
                Ok(Err(_)) if !self.failed => {
                    self.failed = true;
                    self.piece = None;
                }
                Ok(Err(e)) => return Some(Said::Failed(e)),
                Err(mpsc::TryRecvError::Empty) => {}
                Err(mpsc::TryRecvError::Disconnected) => self.piece = None,
            }
        }
        if self.piece.is_some() {
            return None;
        }
        self.now |= self.recorder.is_full();
        let fresh = voiced.saturating_sub(self.voiced_done);
        let more = fresh >= MIN_PIECE && voiced >= MIN_SPEECH;
        if more && (self.now || auto && quiet >= LOOK_AFTER) {
            return match self.recorder.take(self.done) {
                Ok((samples, upto)) => {
                    self.piece = Some(Piece { rx: transcribe(samples), upto, voiced });
                    None
                }
                Err(e) => Some(Said::Failed(e)),
            };
        }
        let said = !self.parts.is_empty();
        if self.now {
            return Some(if said { Said::Words(self.text()) } else { Said::Nothing });
        }
        if more || !auto {
            return None;
        }
        if said {
            let text = self.text();
            // Only the call itself: PUNI asks at once.
            let needed = if text.is_empty() { LOOK_AFTER } else { pause_needed(&text, *habit) };
            #[cfg(debug_assertions)]
            if quiet >= needed {
                eprintln!("talk: done after {:.1} s of quiet ({:.1} s needed, {:?})", quiet.as_secs_f32(), needed.as_secs_f32(), talk_end::ending(&self.text()));
            }
            return (quiet >= needed).then(|| Said::Words(self.text()));
        }
        // Only noise three times, or nothing for long.
        (self.blanks >= 3 || self.recorder.elapsed() >= idle && quiet >= idle.min(Duration::from_secs(3))).then_some(Said::Nothing)
    }
}

pub struct Talk {
    pub speaker: Speaker,
    ctx: egui::Context,
    /// Open while "Hey PUNI" is listened for or something is recorded.
    mic: Option<Arc<Mic>>,
    opening: Option<(Instant, mpsc::Receiver<Result<Arc<Mic>, String>>)>,
    wake: Option<WakeListener>,
    /// When opening it for the call failed last, and how often in a row.
    wake_failed: Option<Instant>,
    wake_fails: u32,
    wake_error: Option<String>,
    round: Round,
    /// Speech can be transcribed (a key or an ElevenLabs sign-in is there).
    can_hear: bool,
    /// "Hey PUNI" was just heard ([`Talk::take_called`]).
    called: bool,
    /// The last call was asked what it wants already.
    asked: bool,
    prompt: usize,
    prompts_made: bool,
    /// A line for the mascot's bubble (the question, when it cannot be said).
    caption: Option<String>,
    /// The last problem, shown next to the microphone button until clicked.
    pub error: Option<String>,
    /// What was understood of a message whose rest could not be ([`Talk::take_unsent`]).
    unsent: Option<String>,
    reading: HashMap<String, Reading>,
    /// The moods of the answer being said; their marks count them.
    moods: Vec<MoodCue>,
    due: Vec<(Instant, MoodCue)>,
    /// Moods after the last word.
    last_moods: Vec<MoodCue>,
    cfg: TtsConfig,
    /// The error last handed out by [`Talk::take_new_error`].
    reported: Option<String>,
    /// Hands-free: listen again after each answer.
    conversation: bool,
    /// It began with "Hey PUNI", from wherever the user was.
    by_call: bool,
    /// The chat whose answer the conversation waits for.
    conversation_chat: Option<String>,
    waiting_answer: bool,
    /// Listen again once the answer has been said.
    relisten: bool,
    /// Rounds in a row that heard nothing usable.
    misses: u8,
    /// How long this user's pauses within a sentence are.
    habit: Duration,
    /// How loud the user speaks (dBFS), from the last call.
    voice_db: Option<f32>,
    /// A spoken message was sent and nothing was heard back yet.
    sent_at: Option<Instant>,
    /// A chat that began to wait for the user, until it is said; when that was said last.
    need: Option<String>,
    need_said: Option<Instant>,
    /// When PUNI last made a sound.
    last_sound: Instant,
    /// The conversation ended by itself (a long silence): the app says so once.
    ended_quietly: bool,
    /// The user said "stop" (the conversation ended without an answer).
    goodbye: bool,
    /// The conversation ended after PUNI answered a goodbye.
    said_goodbye: bool,
    /// The user said goodbye: the conversation ends once the answer has been said.
    closing: bool,
}

impl Talk {
    pub fn new(rt: &Runtime, state: Arc<AppState>, ctx: egui::Context) -> Self {
        let cfg = rt.block_on(async { state.config.read().await.tts.clone() });
        let mut talk = Self::with(Speaker::new(rt, state.clone(), ctx.clone()), ctx, cfg);
        talk.reload_config(&state);
        talk
    }

    fn with(speaker: Speaker, ctx: egui::Context, cfg: TtsConfig) -> Self {
        Self {
            speaker,
            ctx,
            mic: None,
            opening: None,
            wake: None,
            wake_failed: None,
            wake_fails: 0,
            wake_error: None,
            round: Round::Idle,
            can_hear: false,
            called: false,
            asked: false,
            prompt: 0,
            prompts_made: false,
            caption: None,
            error: None,
            unsent: None,
            reading: HashMap::new(),
            moods: Vec::new(),
            due: Vec::new(),
            last_moods: Vec::new(),
            cfg,
            reported: None,
            conversation: false,
            by_call: false,
            conversation_chat: None,
            waiting_answer: false,
            relisten: false,
            misses: 0,
            habit: Duration::from_millis(700),
            voice_db: None,
            sent_at: None,
            need: None,
            need_said: None,
            last_sound: Instant::now(),
            ended_quietly: false,
            goodbye: false,
            said_goodbye: false,
            closing: false,
        }
    }

    /// Reads the `tts` settings again (after Settings saved them).
    pub fn reload_config(&mut self, state: &AppState) {
        if let Ok(c) = state.config.try_read() {
            self.cfg = c.tts.clone();
            self.can_hear = punibot_core::media_ai::transcription_key_set(&c) || tts::has_credentials(&c.tts);
            self.wake_failed = None;
            self.wake_fails = 0;
        }
        if let Some(w) = &self.wake {
            w.set_sensitivity(Sensitivity::from_id(&self.cfg.wake_sensitivity));
        }
    }

    pub fn config(&self) -> &TtsConfig {
        &self.cfg
    }

    /// Spoken replies can work: switched on, with an ElevenLabs sign-in or key.
    pub fn can_speak(&self) -> bool {
        tts::ready(&self.cfg) && self.cfg.speak_replies != "off"
    }

    pub fn recording(&self) -> bool {
        matches!(self.round, Round::Listening(_) | Round::Called { .. })
    }

    /// Something is awaited: the microphone, or the words of what was said.
    pub fn transcribing(&self) -> bool {
        match &self.round {
            Round::Opening => true,
            Round::Listening(l) => l.now && l.piece.is_some(),
            _ => false,
        }
    }

    /// A hands-free conversation is going on.
    pub fn in_conversation(&self) -> bool {
        self.conversation
    }

    /// The user talks after calling "Hey PUNI", not after a click on the
    /// microphone button beside the composer.
    pub fn was_called(&self) -> bool {
        self.conversation && self.by_call
    }

    /// The words of a message that could not be understood to its end, once:
    /// for the user to complete and send.
    pub fn take_unsent(&mut self) -> Option<String> {
        self.unsent.take()
    }

    fn recorder(&self) -> Option<&Recorder> {
        match &self.round {
            Round::Listening(l) => Some(&l.recorder),
            Round::Called { recorder, .. } => Some(recorder),
            _ => None,
        }
    }

    pub fn mic_level(&self) -> f32 {
        self.recorder().map_or(0.0, Recorder::level)
    }

    pub fn elapsed(&self) -> Duration {
        self.recorder().map_or(Duration::ZERO, Recorder::elapsed)
    }

    /// What was understood so far, while the user still speaks.
    pub fn heard_so_far(&self) -> Option<String> {
        match &self.round {
            Round::Listening(l) if !l.parts.is_empty() => Some(l.text()),
            _ => None,
        }
    }

    // --- "Hey PUNI" ---

    /// Why "Hey PUNI" is not listened for, or `None` when it is.
    pub fn wake_problem(&self) -> Option<WakeProblem> {
        if !self.can_hear {
            return Some(WakeProblem::NoTranscription);
        }
        if self.opening.as_ref().is_some_and(|(since, _)| since.elapsed() > SLOW_TO_OPEN) {
            return Some(WakeProblem::Waiting);
        }
        if let Some(e) = self.wake_error.clone() {
            return Some(WakeProblem::Failed(e));
        }
        let untaught = self.wake.as_ref().is_some_and(|w| w.taught().calls.is_empty());
        (untaught && !crate::wake_sr::available()).then_some(WakeProblem::NoRecognizer)
    }

    /// For the Settings page.
    pub fn wake_view(&self) -> crate::voice_page::WakeView {
        let w = self.wake.as_ref();
        crate::voice_page::WakeView {
            problem: self.wake_problem(),
            listening: w.is_some(),
            lesson: w.map_or(0, WakeListener::lesson),
            learned: w.and_then(WakeListener::take_learned),
            taught: w.map_or(0, |w| w.taught().calls.len()),
        }
    }

    pub fn wake_listener(&self) -> Option<&WakeListener> {
        self.wake.as_ref()
    }

    /// Opens the microphone on a thread of its own: an antivirus may hold the
    /// call back until the user answers it, and the window must not freeze.
    fn open_mic(&mut self) {
        if self.opening.is_some() {
            return;
        }
        let (tx, rx) = mpsc::channel();
        let ctx = self.ctx.clone();
        let _ = std::thread::Builder::new().name("puni-mic-open".into()).spawn(move || {
            let _ = tx.send(Mic::open());
            ctx.request_repaint();
        });
        self.opening = Some((Instant::now(), rx));
    }

    /// Takes the microphone once it is open, for whoever waits for it.
    fn take_opened(&mut self) {
        let Some((since, rx)) = &self.opening else { return };
        let waits = matches!(self.round, Round::Opening);
        let result = match rx.try_recv() {
            Ok(r) => r,
            Err(mpsc::TryRecvError::Disconnected) => Err("The microphone could not be opened.".into()),
            Err(mpsc::TryRecvError::Empty) => {
                if waits && since.elapsed() > SLOW_TO_OPEN && self.error.is_none() {
                    self.error = Some(MIC_WAITS.into());
                }
                self.ctx.request_repaint_after(Duration::from_millis(500));
                return;
            }
        };
        self.opening = None;
        match result {
            Ok(mic) => {
                #[cfg(debug_assertions)]
                eprintln!("talk: the microphone is open");
                self.mic = Some(mic);
                (self.wake_failed, self.wake_fails, self.wake_error) = (None, 0, None);
                if waits {
                    self.round = Round::Idle;
                    self.start();
                }
            }
            Err(e) => {
                #[cfg(debug_assertions)]
                eprintln!("talk: no microphone: {e}");
                self.wake_failed = Some(Instant::now());
                self.wake_fails += 1;
                self.wake_error = Some(e.clone());
                if waits {
                    self.round = Round::Idle;
                    self.conversation = false;
                    self.error = Some(e);
                }
            }
        }
    }

    /// Keeps the ear for "Hey PUNI" running while it is wanted and possible.
    fn keep_wake(&mut self) {
        let wanted = cfg!(feature = "voice") && self.cfg.enabled && self.cfg.wake && self.can_hear;
        if !wanted {
            self.wake = None;
            self.wake_error = None;
            return;
        }
        if let Some(e) = self.mic.as_ref().and_then(|m| m.error()) {
            // Unplugged: forget it and look for another one now and then.
            self.wake_error = Some(e);
            self.wake = None;
            self.mic = None;
        }
        if self.wake.is_some() || self.opening.is_some() {
            return;
        }
        if let Some(mic) = self.mic.clone() {
            self.wake = Some(WakeListener::start(mic, Sensitivity::from_id(&self.cfg.wake_sensitivity), self.ctx.clone()));
            return;
        }
        // Ask again later and later: each time may put a question on the screen.
        let wait = Duration::from_secs(8 * 4u64.pow(self.wake_fails.saturating_sub(1).min(3)));
        match self.wake_failed {
            Some(t) if t.elapsed() < wait => self.ctx.request_repaint_after(wait - t.elapsed()),
            _ => self.open_mic(),
        }
    }

    /// Makes the spoken questions once, so they come at once when called.
    fn keep_prompts(&mut self, rt: &Runtime, state: &Arc<AppState>) {
        if self.prompts_made || self.wake.is_none() || !self.can_speak() {
            return;
        }
        self.prompts_made = true;
        let (state, cfg) = (state.clone(), self.cfg.clone());
        rt.spawn(async move {
            let needs = [Need::Permission, Need::Answer, Need::PlanDecision].map(need_line);
            for line in prompts().iter().chain(fillers()).chain(&needs) {
                if tts::cached_pcm(&state.http, &cfg, line).await.is_err() {
                    break;
                }
            }
        });
    }

    /// "Hey PUNI" since the last call of this.
    pub fn take_called(&mut self) -> bool {
        std::mem::take(&mut self.called)
    }

    /// Asks what it can do; the microphone opens right after.
    fn ask(&mut self) {
        let line = prompts()[self.prompt % prompts().len()];
        self.prompt += 1;
        self.asked = true;
        let spoken = self.can_speak();
        if spoken {
            self.speaker.say_now(line);
        } else {
            self.speaker.chime();
            self.caption = Some(line.to_string());
        }
        self.round = Round::Asking { since: Instant::now(), chimed: !spoken };
    }

    // --- recording ---

    /// Starts recording (and stops any speech).
    pub fn start(&mut self) -> bool {
        self.error = None;
        self.hush();
        if !cfg!(feature = "voice") {
            self.error = Some("This build has no voice input.".into());
            return false;
        }
        if self.recording() {
            return true;
        }
        if self.mic.as_ref().is_some_and(|m| m.error().is_some()) {
            self.mic = None;
            self.wake = None;
        }
        self.round = match self.mic.clone() {
            Some(mic) => Round::Listening(Listening::new(Recorder::start(mic, None, self.voice_db), false, Duration::ZERO)),
            None => {
                self.open_mic();
                Round::Opening
            }
        };
        true
    }

    /// Starts a hands-free conversation: listen, send, say the answer, listen again.
    pub fn start_conversation(&mut self) {
        self.begin_conversation();
        if !self.start() {
            self.conversation = false;
        }
    }

    fn begin_conversation(&mut self) {
        self.conversation = true;
        self.by_call = false;
        self.conversation_chat = None;
        self.waiting_answer = false;
        self.relisten = false;
        self.misses = 0;
        self.ended_quietly = false;
        self.asked = false;
        self.closing = false;
    }

    /// Ends the conversation and anything it was doing.
    pub fn end_conversation(&mut self) {
        self.conversation = false;
        self.conversation_chat = None;
        self.waiting_answer = false;
        self.relisten = false;
        self.closing = false;
        self.round = Round::Idle;
        self.stop_speaking();
    }

    /// Stops recording; what was said is sent once it is transcribed.
    pub fn finish(&mut self) {
        match &mut self.round {
            Round::Listening(l) => l.now = true,
            Round::Called { .. } | Round::Opening => self.round = Round::Idle,
            _ => {}
        }
    }

    /// The microphone's cancel button: stop listening (and end a conversation).
    pub fn cancel(&mut self) {
        if self.conversation {
            self.end_conversation();
        }
        self.round = Round::Idle;
    }

    /// A round that produced nothing to send: listen again, or end the
    /// conversation after a second empty round.
    fn heard_nothing(&mut self) {
        self.misses += 1;
        if self.misses >= 2 {
            self.end_conversation();
            self.ended_quietly = true;
        } else {
            self.relisten = true;
        }
    }

    /// Runs every frame: keeps the ear open, follows the round, and returns
    /// what was said once the speaker is done.
    pub fn poll(&mut self, rt: &Runtime, state: &Arc<AppState>, ctx: &egui::Context) -> Option<String> {
        self.take_opened();
        self.keep_wake();
        self.keep_prompts(rt, state);
        if self.speaker.is_busy() {
            self.last_sound = Instant::now();
        }
        if let Some(w) = &self.wake {
            w.set_deaf(!matches!(self.round, Round::Idle));
            if let (Some(call), Round::Idle, Some(mic)) = (w.take_call(), &self.round, self.mic.clone()) {
                #[cfg(debug_assertions)]
                eprintln!("talk: called{}", if call.goes_on { ", the request follows" } else { "" });
                self.hush();
                self.error = None;
                self.begin_conversation();
                self.by_call = true;
                self.called = true;
                self.voice_db = Some(call.db);
                let recorder = Recorder::start(mic, Some(call.start), self.voice_db);
                self.round = if call.goes_on {
                    Round::Listening(Listening::new(recorder, true, MIN_SPEECH))
                } else {
                    Round::Called { recorder, since: Instant::now() }
                };
            }
        }

        let mut out = None;
        match std::mem::replace(&mut self.round, Round::Idle) {
            Round::Idle => {}
            Round::Opening => self.round = Round::Opening,
            Round::Called { recorder, since } => {
                ctx.request_repaint_after(Duration::from_millis(40));
                if recorder.voiced() >= Duration::from_millis(100) {
                    self.round = Round::Listening(Listening::new(recorder, true, MIN_SPEECH));
                } else if since.elapsed() >= GOES_ON {
                    drop(recorder);
                    self.ask();
                } else {
                    self.round = Round::Called { recorder, since };
                }
            }
            Round::Asking { since, chimed } => {
                ctx.request_repaint_after(Duration::from_millis(40));
                let failed = self.speaker.take_error().is_some();
                let late = !self.speaker.is_playing() && self.speaker.is_busy() && since.elapsed() >= ASK_WITHIN;
                if !chimed && (failed || late) {
                    // The voice does not come: a chime says the microphone is open.
                    self.speaker.stop();
                    self.speaker.chime();
                    self.caption = Some(prompts()[(self.prompt + 2) % 3].to_string());
                    self.round = Round::Asking { since: Instant::now(), chimed: true };
                } else if since.elapsed() >= Duration::from_millis(250) && !self.speaker.is_busy() && self.last_sound.elapsed() >= Duration::from_millis(120) {
                    #[cfg(debug_assertions)]
                    eprintln!("talk: asked, listening");
                    self.start();
                } else {
                    self.round = Round::Asking { since, chimed };
                }
            }
            Round::Listening(mut l) => {
                ctx.request_repaint_after(Duration::from_millis(60));
                let idle = if self.conversation { CONVERSATION_IDLE } else { NOTHING_SAID };
                let auto = self.cfg.auto_stop || self.conversation;
                let said = l.step(auto, idle, &mut self.habit, |samples| {
                    let (tx, rx) = mpsc::channel();
                    let (state, ctx) = (state.clone(), ctx.clone());
                    rt.spawn(async move {
                        let r = crate::voice::transcribe(&state, samples).await;
                        #[cfg(debug_assertions)]
                        eprintln!("talk: piece {r:?}");
                        let _ = tx.send(r);
                        ctx.request_repaint();
                    });
                    rx
                });
                match said {
                    None => self.round = Round::Listening(l),
                    Some(Said::Failed(e)) => {
                        self.error = Some(e);
                        self.unsent = l.unsent();
                        if self.conversation {
                            self.end_conversation();
                        }
                    }
                    Some(Said::Nothing) => {
                        if self.conversation {
                            #[cfg(debug_assertions)]
                            eprintln!("talk: nothing said, the conversation rests");
                            self.misses = 1;
                            self.heard_nothing();
                            // Nobody spoke to PUNI: no word about it either.
                            self.ended_quietly &= !l.called;
                        } else {
                            // The app says that nothing was heard (not when it just ran out).
                            out = l.now.then(String::new);
                        }
                    }
                    Some(Said::Words(text)) => {
                        let empty = !text.chars().any(char::is_alphanumeric);
                        // Its words say whether it was a call: other talk is none of PUNI's business.
                        if l.called && talk_end::after_call(&talk_end::join(&l.parts)).is_none() {
                            #[cfg(debug_assertions)]
                            eprintln!("talk: not a call after all");
                            self.end_conversation();
                            return None;
                        }
                        if self.conversation && talk_end::is_stop(&text) {
                            self.end_conversation();
                            self.goodbye = true;
                        } else if self.conversation && talk_end::is_goodbye(&text) {
                            // Answered like anything else; then the conversation ends.
                            #[cfg(debug_assertions)]
                            eprintln!("talk: goodbye, the answer is the last word");
                            self.closing = true;
                            self.misses = 0;
                            out = Some(text);
                        } else if empty && l.called && !self.asked {
                            self.ask();
                        } else if empty && self.conversation {
                            self.heard_nothing();
                        } else {
                            self.misses = 0;
                            out = Some(text);
                        }
                    }
                }
            }
        }

        self.fill_silence(ctx, crate::docks::need);

        // In a conversation, listen again once the answer has been said, or
        // after a goodbye end it then.
        let free = matches!(self.round, Round::Idle) && !self.speaker.is_busy() && self.reading.is_empty() && out.is_none();
        if self.conversation && self.closing && !self.waiting_answer && free {
            if self.last_sound.elapsed() >= AFTER_SPEECH {
                #[cfg(debug_assertions)]
                eprintln!("talk: said goodbye, the conversation ends");
                self.end_conversation();
                self.said_goodbye = true;
            } else {
                ctx.request_repaint_after(AFTER_SPEECH);
            }
        } else if self.conversation && self.relisten && !self.waiting_answer && free {
            if self.last_sound.elapsed() >= AFTER_SPEECH {
                self.relisten = false;
                #[cfg(debug_assertions)]
                eprintln!("talk: listening again");
                self.start();
            } else {
                ctx.request_repaint_after(AFTER_SPEECH);
            }
        }
        // Without "Hey PUNI" the microphone is closed between recordings.
        if self.wake.is_none() && self.opening.is_none() && matches!(self.round, Round::Idle) {
            self.mic = None;
        }
        out
    }

    /// Says what nobody would know otherwise while an answer is awaited: that
    /// the work waits for the user on the screen, or that it takes a while.
    fn fill_silence(&mut self, ctx: &egui::Context, need: impl Fn(&str) -> Option<Need>) {
        let idle = matches!(self.round, Round::Idle);
        // After what is being said, and only if it was not settled meanwhile.
        if idle && !self.speaker.is_busy() {
            if let Some(n) = self.need.take().filter(|c| self.awaits(c)).and_then(|c| need(&c)) {
                self.say_need(n);
            }
        }
        let Some(at) = self.sent_at else { return };
        if self.speaker.is_playing() && at.elapsed() > Duration::from_millis(700) || !idle {
            self.sent_at = None;
        } else if at.elapsed() >= STILL_THINKING && !self.speaker.is_busy() {
            self.sent_at = None;
            if self.can_speak() && (self.waiting_answer || !self.reading.is_empty()) {
                // A permission is given on the screen only: "yes, do it" said
                // aloud waits behind it, so PUNI has to ask for it again.
                let chat = self.conversation_chat.as_ref().or_else(|| self.reading.keys().next());
                match chat.and_then(|c| need(c)) {
                    Some(n) => self.say_need(n),
                    None => self.speaker.say_line(fillers()[self.prompt % fillers().len()]),
                }
            }
        } else {
            ctx.request_repaint_after(Duration::from_millis(200));
        }
    }

    fn say_need(&mut self, need: Need) {
        let line = need_line(need);
        self.speaker.say_line(line);
        self.caption = Some(line.to_string());
        self.need_said = Some(Instant::now());
        self.sent_at = None;
    }

    // --- moods ---

    /// The model feels this at this point of its answer. `true`: it comes out
    /// when those words are said ([`Talk::take_moods`]); `false`: show it now.
    pub fn on_mood(&mut self, chat_id: &str, mood: &str, gesture: Option<&str>) -> bool {
        let Some(r) = self.reading.get_mut(chat_id) else { return false };
        if r.worked || r.splitter.was_cut() {
            return false;
        }
        let Some(mark) = char::from_u32(MARK + self.moods.len() as u32 % 0x1000) else { return false };
        self.moods.push((mood.to_string(), gesture.map(str::to_string)));
        let chunks = r.splitter.push(&mark.to_string());
        self.read(chat_id, chunks);
        true
    }

    fn mood_of(&self, c: char) -> Option<MoodCue> {
        self.moods.get((c as u32).checked_sub(MARK)? as usize).cloned()
    }

    fn say_chunks(&mut self, chunks: Vec<String>) {
        for chunk in chunks {
            let words: String = chunk.chars().filter(|c| !is_mark(*c)).collect();
            if words.chars().any(char::is_alphanumeric) {
                self.speaker.say(words.trim(), Some(chunk));
            } else {
                let late: Vec<MoodCue> = chunk.chars().filter_map(|c| self.mood_of(c)).collect();
                self.last_moods.extend(late);
            }
        }
    }

    /// The text that just started to be said (once), for the mascot's bubble.
    pub fn take_caption(&mut self) -> Option<String> {
        if let Some(c) = self.caption.take() {
            return Some(c);
        }
        let marked = self.speaker.take_caption()?;
        let mut text = String::with_capacity(marked.len());
        let now = Instant::now();
        for c in marked.chars() {
            if is_mark(c) {
                if let Some(m) = self.mood_of(c) {
                    let at = text.chars().count() as f32 / CHARS_PER_SECOND;
                    self.due.push((now + Duration::from_secs_f32(at), m));
                }
            } else {
                text.push(c);
            }
        }
        Some(text)
    }

    /// Moods whose words are being said now.
    pub fn take_moods(&mut self) -> Vec<MoodCue> {
        let now = Instant::now();
        if !self.last_moods.is_empty() && !self.speaker.is_busy() && self.reading.is_empty() {
            self.due.extend(self.last_moods.drain(..).map(|m| (now, m)));
        }
        let mut out = Vec::new();
        self.due.retain(|(at, m)| {
            let due = *at <= now;
            if due {
                out.push(m.clone());
            }
            !due
        });
        out
    }

    /// The model heard a goodbye (`[bye]`): end the conversation once this
    /// answer has been said.
    pub fn on_bye(&mut self, chat_id: &str) {
        if self.conversation && self.conversation_chat.as_deref() == Some(chat_id) {
            #[cfg(debug_assertions)]
            eprintln!("talk: the model heard a goodbye");
            self.closing = true;
        }
    }

    /// The model found the message cut off: go on listening for the rest.
    pub fn on_wait(&mut self, chat_id: &str) {
        if !self.conversation {
            self.begin_conversation();
        }
        self.conversation_chat = Some(chat_id.to_string());
        self.waiting_answer = true;
    }

    fn hush(&mut self) {
        self.reading.clear();
        self.moods.clear();
        self.due.clear();
        self.last_moods.clear();
        self.need = None;
        self.speaker.stop();
    }

    /// The answer of this chat is being read aloud, or a conversation waits for it.
    fn awaits(&self, chat_id: &str) -> bool {
        self.reading.contains_key(chat_id) || self.conversation && self.conversation_chat.as_deref() == Some(chat_id)
    }

    /// The work in this chat waits for the user, on the screen.
    pub fn on_need(&mut self, chat_id: &str) {
        if self.can_speak() && self.awaits(chat_id) && self.need_said.is_none_or(|t| t.elapsed() > SAID_JUST_NOW) {
            self.need = Some(chat_id.to_string());
        }
    }

    /// A spoken message was sent in this chat: a conversation waits for its answer.
    pub fn sent(&mut self, chat_id: &str) {
        // Heard and sent: the user knows that it is PUNI's turn now.
        self.speaker.blip();
        self.sent_at = Some(Instant::now());
        if self.conversation {
            self.conversation_chat = Some(chat_id.to_string());
            self.waiting_answer = true;
        }
    }

    /// The next answer in this chat is read aloud as it streams in.
    pub fn begin_reply(&mut self, chat_id: &str) {
        if !self.can_speak() {
            return;
        }
        self.hush();
        self.reading.insert(chat_id.to_string(), Reading::new(&self.cfg));
    }

    /// This reply is to be heard (the model says so in its first words).
    pub fn speak_reply(&mut self, chat_id: &str) {
        if !self.reading.contains_key(chat_id) && !self.recording() {
            self.begin_reply(chat_id);
        }
    }

    pub fn on_delta(&mut self, chat_id: &str, stream_id: &str, text: &str) {
        if let Some(r) = self.reading.get_mut(chat_id).filter(|r| !r.worked) {
            if r.stream != stream_id {
                r.begins(stream_id);
            }
            let chunks = r.splitter.push(text);
            self.read(chat_id, chunks);
        }
    }

    /// What was shown of these answers is taken back. Nothing stops yet: what
    /// comes instead mostly begins the same (Gemini Web sends every answer once
    /// more, whole, at its end).
    pub fn on_reset(&mut self, chat_id: &str, stream_ids: &[String]) {
        let new = Reading::new(&self.cfg);
        let Some(r) = self.reading.get_mut(chat_id).filter(|r| !r.worked && stream_ids.contains(&r.stream)) else { return };
        let given = r.again.take().map_or_else(|| std::mem::take(&mut r.given), |a| a.given);
        let again = (!given.is_empty()).then(|| Again { given, same: 0, held: Vec::new() });
        *r = Reading { again, ..new };
    }

    /// Hands pieces of this chat's answer to the speaker.
    fn read(&mut self, chat_id: &str, chunks: Vec<String>) {
        for chunk in chunks {
            let Some(r) = self.reading.get_mut(chat_id) else { return };
            let (say, stop) = r.next(chunk);
            if stop {
                self.stop_reading();
            }
            self.say_chunks(say);
        }
    }

    /// The answer is complete. When it is shorter than what the speaker has got,
    /// or none came, the rest is not said.
    fn settle(&mut self, chat_id: &str) {
        let Some((r, a)) = self.reading.get_mut(chat_id).and_then(|r| r.again.take().map(|a| (r, a))) else { return };
        if r.splitter.is_full() {
            // Nobody hears more of a long one, whichever it is.
            r.given = a.given;
            return;
        }
        r.given = letters(&a.held.concat());
        self.stop_reading();
        self.say_chunks(a.held);
    }

    /// What is being said belongs to an answer nobody gave.
    fn stop_reading(&mut self) {
        self.speaker.stop();
        self.due.clear();
        self.last_moods.clear();
    }

    /// The turn used a tool (or its text paused for one): from now on only the
    /// opening of the final answer is said.
    pub fn on_tool(&mut self, chat_id: &str) {
        if let Some(r) = self.reading.get_mut(chat_id) {
            // An answer before this step was not the last one.
            (r.worked, r.finished) = (true, false);
        }
    }

    /// A final answer of a turn, whole.
    pub fn on_final_answer(&mut self, chat_id: &str, stream_id: &str, text: &str) {
        let whole = Reading::new(&self.cfg);
        let Some(r) = self.reading.get_mut(chat_id) else { return };
        if r.worked {
            if !std::mem::replace(&mut r.finished, true) {
                let keep_tags = tts::supports_tags(&tts::model_id(&self.cfg));
                let summary = tts::spoken_summary(text, SUMMARY_CHARS.min(self.cfg.max_chars.max(40) as usize), keep_tags);
                if !summary.trim().is_empty() {
                    self.speaker.say(&summary, Some(summary.clone()));
                }
            }
            return;
        }
        // Said to its last word now: the turn may go on in silence for a while
        // (a check, a question that nobody sees).
        let mut chunks = Vec::new();
        if r.stream != stream_id {
            // Nothing came in pieces.
            r.begins(stream_id);
            chunks = r.splitter.push(text);
        }
        chunks.extend(r.splitter.finish());
        self.read(chat_id, chunks);
        self.settle(chat_id);
        // The owner's rules may have put an ending behind what came in pieces.
        if let Some(more) = self.reading.get_mut(chat_id).and_then(|r| r.missing(whole.splitter, text)) {
            self.say_chunks(vec![more]);
        }
    }

    /// The turn ended: read what is left, or stop when it was cancelled.
    pub fn on_turn_end(&mut self, chat_id: &str, outcome: &str) {
        if outcome == "cancelled" && self.reading.remove(chat_id).is_some() {
            self.speaker.stop();
        }
        if let Some(r) = self.reading.get_mut(chat_id).filter(|r| !r.worked) {
            let chunks = r.splitter.finish();
            self.read(chat_id, chunks);
            self.settle(chat_id);
        }
        self.reading.remove(chat_id);
        if self.conversation && self.conversation_chat.as_deref() == Some(chat_id) {
            if outcome == "cancelled" {
                self.end_conversation();
            } else {
                self.waiting_answer = false;
                self.relisten = true;
            }
        }
    }

    /// Reads a message aloud (its "Read aloud" button): all of it but code and tables.
    pub fn read_aloud(&mut self, text: &str) {
        if !tts::ready(&self.cfg) {
            self.error = Some("Spoken replies need ElevenLabs: Settings, Voice.".into());
            return;
        }
        self.hush();
        let keep_tags = tts::supports_tags(&tts::model_id(&self.cfg));
        let mut sp = tts::Splitter::new(self.cfg.max_chars.max(40) as usize * 4, keep_tags);
        let mut chunks = sp.push(text);
        chunks.extend(sp.finish());
        for c in chunks {
            self.speaker.say(&c, Some(c.clone()));
        }
    }

    /// One of the mascot's own lines, when it may speak and nothing else is said.
    pub fn mascot_line(&mut self, text: &str) {
        if tts::ready(&self.cfg) && self.cfg.mascot_voice && matches!(self.round, Round::Idle) && !self.conversation && self.reading.is_empty() {
            self.speaker.say_line(text);
        }
    }

    pub fn stop_speaking(&mut self) {
        self.hush();
    }

    /// Speaking, or about to.
    pub fn speaking(&self) -> bool {
        self.speaker.is_busy()
    }

    /// The conversation ended by itself since the last call.
    pub fn take_ended_quietly(&mut self) -> bool {
        std::mem::take(&mut self.ended_quietly)
    }

    /// The user ended the conversation with "stop" since the last call.
    pub fn take_goodbye(&mut self) -> bool {
        std::mem::take(&mut self.goodbye)
    }

    /// The conversation ended after PUNI answered a goodbye, since the last call.
    pub fn take_said_goodbye(&mut self) -> bool {
        std::mem::take(&mut self.said_goodbye)
    }

    /// [`Talk::error`] when it is new since the last call.
    pub fn take_new_error(&mut self) -> Option<String> {
        if self.error == self.reported {
            return None;
        }
        self.reported = self.error.clone();
        self.error.clone()
    }

    /// Takes a playback error, if any, into [`Talk::error`].
    pub fn collect_errors(&mut self) {
        if let Some(e) = self.speaker.take_error() {
            self.error = Some(e);
        }
    }
}

/// Why "Hey PUNI" cannot be listened for.
#[derive(Debug, Clone, PartialEq)]
pub enum WakeProblem {
    /// Windows has no English speech recognizer here, and no voice was taught.
    NoRecognizer,
    /// Nothing can transcribe what comes after the call.
    NoTranscription,
    /// Something (Windows, an antivirus) asks the user whether PUNI may use the microphone.
    Waiting,
    Failed(String),
}

/// The microphone is missing or kept from PUNI: an antivirus that refuses it
/// makes it look like either.
pub fn mic_refused(error: &str) -> bool {
    error.starts_with("No microphone found") || error.starts_with("Cannot open the microphone")
}

/// [`Talk::error`] while the microphone does not open (the app says it in the user's language).
pub const MIC_WAITS: &str = "The microphone does not open yet: if Kaspersky or another antivirus asks about it, choose Allow.";

fn is_mark(c: char) -> bool {
    (MARK..MARK + 0x1000).contains(&(c as u32))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Runs a listening round against a list of transcripts; the pieces' lengths come back.
    struct Ear {
        mic: Arc<Mic>,
        l: Listening,
        habit: Duration,
        answers: Vec<&'static str>,
        pieces: Vec<usize>,
    }

    impl Ear {
        fn new(called: bool, answers: &[&'static str]) -> Self {
            let mic = Mic::pretend();
            mic.hear(1000, 0, 0);
            let l = Listening::new(Recorder::start(mic.clone(), None, None), called, Duration::ZERO);
            Self { mic, l, habit: Duration::from_millis(700), answers: answers.iter().rev().copied().collect(), pieces: Vec::new() }
        }

        /// Time goes on: this much speech so far, this long a pause now.
        fn at(&mut self, ms: u32, voiced: u32, quiet: u32) -> Option<String> {
            self.mic.hear(ms, voiced, quiet);
            let (answers, pieces) = (&mut self.answers, &mut self.pieces);
            let said = self.l.step(true, CONVERSATION_IDLE, &mut self.habit, |samples| {
                let (tx, rx) = mpsc::channel();
                pieces.push(samples.len() / 16);
                let answer = answers.pop().expect("one transcript too many");
                tx.send(answer.strip_prefix("Err: ").map_or(Ok(answer.to_string()), |e| Err(e.to_string()))).unwrap();
                rx
            });
            match said {
                Some(Said::Words(w)) => Some(w),
                Some(Said::Nothing) => Some("(nothing)".into()),
                Some(Said::Failed(e)) => Some(e),
                None => None,
            }
        }
    }

    #[test]
    fn hesitating_does_not_cut_a_sentence() {
        let mut e = Ear::new(false, &["Mai mình muốn.", "Đi Đà Lạt chơi nhé."]);
        assert_eq!(e.at(1200, 1000, 100), None);
        // A pause: what was said is looked at, and something has to follow.
        assert_eq!(e.at(600, 1000, 650), None);
        for quiet in [900, 1500, 2500, 3100] {
            assert_eq!(e.at(100, 1000, quiet), None, "cut off after {quiet} ms");
        }
        // They go on, and are done.
        assert_eq!(e.at(1300, 2200, 0), None);
        assert_eq!(e.at(600, 2200, 640), None);
        assert_eq!(e.at(100, 2200, 700), None);
        assert_eq!(e.at(200, 2200, 1600).as_deref(), Some("Mai mình muốn đi Đà Lạt chơi nhé."));
        // Every second was transcribed once.
        assert_eq!(e.pieces, [1800, 2300]);
        assert!(e.habit > Duration::from_millis(900), "long pauses are learned: {:?}", e.habit);
    }

    #[test]
    fn a_finished_question_is_sent_soon() {
        let mut e = Ear::new(true, &["Hey Puni, mấy giờ rồi?"]);
        assert_eq!(e.at(1500, 1300, 620), None);
        assert_eq!(e.at(100, 1300, 700), None);
        assert_eq!(e.at(200, 1300, 920).as_deref(), Some("Mấy giờ rồi?"));
    }

    #[test]
    fn the_call_alone_is_answered_at_once() {
        let mut e = Ear::new(true, &["Hey Puni."]);
        assert_eq!(e.at(900, 700, 520), None);
        assert_eq!(e.at(60, 700, 580).as_deref(), Some(""));
    }

    /// The quota runs out, or the connection drops, in the middle of a request.
    #[test]
    fn what_was_understood_is_not_lost_with_the_rest() {
        let fails = |called: bool, first: &'static str| {
            let mut e = Ear::new(called, &[first, "Err: quota", "Err: quota"]);
            assert_eq!(e.at(1200, 1000, 650), None);
            assert_eq!(e.at(100, 1000, 700), None);
            assert_eq!(e.at(900, 1800, 600), None);
            // Tried once more, with all that was said since the last words.
            assert_eq!(e.at(50, 1800, 650), None);
            assert_eq!(e.at(50, 1800, 700).as_deref(), Some("quota"));
            assert_eq!(e.pieces, [1200, 1000, 1050]);
            e.l.unsent()
        };
        assert_eq!(fails(false, "Tìm giúp mình").as_deref(), Some("Tìm giúp mình"));
        assert_eq!(fails(true, "Hey Puni, tìm giúp mình").as_deref(), Some("Tìm giúp mình"));
        assert_eq!(fails(true, "Tối nay ăn gì"), None, "nobody spoke to PUNI");
        // A short break in the connection is not noticed.
        let mut e = Ear::new(false, &["Err: timeout", "Mấy giờ rồi?"]);
        assert_eq!(e.at(1200, 1000, 650), None);
        assert_eq!(e.at(50, 1000, 700), None);
        assert_eq!(e.at(200, 1000, 900).as_deref(), Some("Mấy giờ rồi?"));
    }

    #[test]
    fn noise_and_silence_end_it() {
        let mut e = Ear::new(false, &["", "", ""]);
        for i in 1..=3 {
            assert_eq!(e.at(800, i * 400, 650), None);
            let end = e.at(50, i * 400, 700);
            assert_eq!(end.as_deref(), (i == 3).then_some("(nothing)"), "round {i}");
        }
        // The button sends what there is without waiting for a pause.
        let mut e = Ear::new(false, &["Mình muốn"]);
        assert_eq!(e.at(900, 800, 0), None);
        e.l.now = true;
        assert_eq!(e.at(20, 800, 20), None);
        assert_eq!(e.at(20, 800, 40).as_deref(), Some("Mình muốn"));
    }

    /// A voice that is set up, without a sound.
    fn talk() -> (Talk, crate::speech::Heard) {
        let (speaker, heard) = Speaker::pretend();
        let cfg = TtsConfig { auth: "apiKey".into(), api_key: Some("test".into()), ..Default::default() };
        (Talk::with(speaker, egui::Context::default(), cfg), heard)
    }

    #[test]
    fn what_waits_on_the_screen_is_said_once() {
        let (mut t, mut heard) = talk();
        let ctx = egui::Context::default();
        let line = |n: Need| vec![need_line(n).to_string()];
        // Nobody talks to PUNI in this chat: not a word.
        t.on_need("a");
        t.fill_silence(&ctx, |_| Some(Need::Permission));
        assert!(heard.take().is_empty() && t.take_caption().is_none());
        // The answer is read aloud: what it says now comes first, then the line.
        t.begin_reply("a");
        t.speaker.say("Để mình dọn.", None);
        t.on_need("a");
        t.on_need("b");
        t.fill_silence(&ctx, |_| Some(Need::Permission));
        assert_eq!(heard.take(), ["Để mình dọn."]);
        t.fill_silence(&ctx, |c| (c == "a").then_some(Need::Permission));
        assert_eq!((heard.take(), t.take_caption()), (line(Need::Permission), line(Need::Permission).pop()));
        // The next one right after it does not say it again.
        t.on_need("a");
        t.fill_silence(&ctx, |_| Some(Need::Permission));
        assert!(heard.take().is_empty());
        // A question, later. One that was answered before its turn came is not mentioned.
        for (standing, said) in [(Some(Need::Answer), line(Need::Answer)), (None, vec![])] {
            t.need_said = None;
            t.on_need("a");
            t.fill_silence(&ctx, |_| standing);
            assert_eq!(heard.take(), said);
        }
        // Spoken replies are off.
        t.cfg.speak_replies = "off".into();
        t.on_need("a");
        assert!(t.need.is_none());
    }

    #[test]
    fn a_spoken_yes_to_a_permission_is_told_where_to_give_it() {
        let (mut t, mut heard) = talk();
        let ctx = egui::Context::default();
        let long_ago = || Instant::now().checked_sub(STILL_THINKING);
        t.begin_conversation();
        t.begin_reply("a");
        t.sent("a");
        t.fill_silence(&ctx, |_| Some(Need::Permission));
        assert!(heard.take().is_empty(), "the model gets a moment first");
        t.sent_at = long_ago();
        t.need_said = Some(Instant::now());
        t.fill_silence(&ctx, |c| (c == "a").then_some(Need::Permission));
        assert_eq!(heard.take(), [need_line(Need::Permission)]);
        // Nothing waits: it only takes a while.
        t.sent("a");
        t.sent_at = long_ago();
        t.fill_silence(&ctx, |_| None);
        assert_eq!(heard.take(), [fillers()[0]]);
        assert!(t.sent_at.is_none());
    }

    /// The draft had been read aloud when the owner's rules turned it down: the
    /// screen was emptied, the voice went on and read the second answer behind it.
    #[test]
    fn an_answer_that_was_taken_back_is_read_no_further() {
        let (mut t, mut heard) = talk();
        let ids = |s: &str| vec![s.to_string(), format!("r_{s}")];
        // Turned down: what counts is another answer, and it is said whole.
        t.begin_reply("a");
        t.on_delta("a", "s1", "Dạ sản phẩm này rất tốt. Bên em giao ");
        assert_eq!(heard.take(), ["Dạ sản phẩm này rất tốt."]);
        t.on_reset("a", &ids("s1"));
        t.on_delta("a", "s2", "Dạ sản phẩm này được bảo hành ");
        t.on_delta("a", "s2", "một năm. Anh cần gì thêm ạ?");
        assert_eq!(heard.take(), ["Dạ sản phẩm này được bảo hành một năm."]);
        t.on_final_answer("a", "s2", "Dạ sản phẩm này được bảo hành một năm. Anh cần gì thêm ạ?");
        t.on_turn_end("a", "completed");
        assert_eq!(heard.take(), ["Anh cần gì thêm ạ?"]);

        // The same beginning: it goes on behind it, and nothing is said twice.
        t.begin_reply("a");
        t.on_delta("a", "s1", "Chào anh. Hôm nay trời đẹp. Mai ");
        let mut said = heard.take();
        t.on_reset("a", &ids("s1"));
        for d in ["**Chào", " anh.** ", "Hôm nay trời đẹp. ", "Tối nay có mưa. ", "Nhớ mang ô."] {
            t.on_delta("a", "s1", d);
        }
        t.on_turn_end("a", "completed");
        said.extend(heard.take());
        assert_eq!(said.join(" "), "Chào anh. Hôm nay trời đẹp. Tối nay có mưa. Nhớ mang ô.");

        // It differs later on: from the start, so that nobody hears half of each.
        t.begin_reply("a");
        t.on_delta("a", "s1", "Một. Hai. Ba. ");
        heard.take();
        t.on_reset("a", &ids("s1"));
        for d in ["Một. ", "Hai. ", "Bốn. "] {
            t.on_delta("a", "s2", d);
        }
        t.on_turn_end("a", "completed");
        assert_eq!(heard.take().join(" "), "Một. Hai. Bốn.");
    }

    #[test]
    fn a_reset_stops_only_what_it_takes_back() {
        let (mut t, mut heard) = talk();
        let ids = |s: &str| vec![s.to_string()];
        // Gemini Web: the whole answer once more at its end.
        t.begin_reply("a");
        t.on_delta("a", "s1", "Xin chào! Mình là PUNI. ");
        t.on_delta("a", "s1", "Bạn cần gì?");
        let mut said = heard.take();
        t.on_reset("a", &ids("s1"));
        t.on_delta("a", "s1", "Xin chào! Mình là PUNI. Bạn cần gì?");
        t.on_final_answer("a", "s1", "Xin chào! Mình là PUNI. Bạn cần gì?");
        t.on_turn_end("a", "completed");
        said.extend(heard.take());
        assert_eq!(said.join(" "), "Xin chào! Mình là PUNI. Bạn cần gì?");

        // Another chat, or an earlier answer of this one: nothing happens.
        t.begin_reply("a");
        t.on_delta("a", "s1", "Một. Hai ");
        t.on_reset("b", &ids("s1"));
        t.on_reset("a", &ids("s0"));
        t.on_delta("a", "s1", "ba. ");
        t.on_turn_end("a", "completed");
        assert_eq!(heard.take().join(" "), "Một. Hai ba.");

        // Turned down, and the next one comes whole.
        t.begin_reply("a");
        t.on_delta("a", "s1", "Giá là 5 triệu. ");
        heard.take();
        t.on_reset("a", &ids("s1"));
        t.on_final_answer("a", "s2", "Mình chưa có giá.");
        t.on_turn_end("a", "completed");
        assert_eq!(heard.take(), ["Mình chưa có giá."]);

        // Nothing comes instead, or less than was said.
        for (then, said) in [("", vec![]), ("Một. ", vec!["Một."])] {
            t.begin_reply("a");
            t.on_delta("a", "s1", "Một. Hai. ");
            t.on_reset("a", &ids("s1"));
            t.on_delta("a", "s2", then);
            t.on_turn_end("a", "failed");
            assert_eq!(heard.take(), said, "what was queued before is not said any more");
        }

        // Words next to a tool call, and then the work: only its result is said.
        t.begin_reply("a");
        t.on_delta("a", "s1", "Để mình xem. ");
        assert_eq!(heard.take(), ["Để mình xem."]);
        t.on_reset("a", &ids("s1"));
        t.on_tool("a");
        t.on_final_answer("a", "s2", "Trời nắng.");
        t.on_turn_end("a", "completed");
        assert_eq!(heard.take(), ["Trời nắng."]);
    }

    /// "Để mình xem." and no call: the model is asked about it, unseen, and goes
    /// on. Both are heard, the first at once.
    #[test]
    fn an_answer_is_said_when_it_is_complete() {
        let (mut t, mut heard) = talk();
        t.begin_reply("a");
        t.on_delta("a", "s1", "Chào bạn. Để mình xem thời tiết nhé.");
        t.on_final_answer("a", "s1", "Chào bạn. Để mình xem thời tiết nhé.");
        assert_eq!(heard.take().join(" "), "Chào bạn. Để mình xem thời tiết nhé.");
        t.on_tool("a");
        t.on_final_answer("a", "s2", "Trời nắng.");
        // A check asked something, and nothing was done: that is not said again.
        t.on_final_answer("a", "s3", "Trời nắng thật.");
        t.on_tool("a");
        t.on_final_answer("a", "s4", "Trời nắng, chiều có mưa.");
        t.on_turn_end("a", "completed");
        assert_eq!(heard.take(), ["Trời nắng.", "Trời nắng, chiều có mưa."]);
        // Two answers in one turn do not run into each other, however they come.
        t.begin_reply("a");
        t.on_delta("a", "s1", "Xong rồi.");
        t.on_final_answer("a", "s1", "Xong rồi.");
        t.on_delta("a", "s2", "Đúng vậy, mình chưa chạy test.");
        t.on_final_answer("a", "s2", "Đúng vậy, mình chưa chạy test.");
        t.on_final_answer("a", "s3", "Mình chạy rồi, đều qua.");
        t.on_turn_end("a", "completed");
        assert_eq!(heard.take().join(" "), "Xong rồi. Đúng vậy, mình chưa chạy test. Mình chạy rồi, đều qua.");
        // The owner's rules end every answer in the same way.
        t.begin_reply("a");
        t.on_delta("a", "s1", "Áo này còn hàng. Giá 200 nghìn.");
        t.on_final_answer("a", "s1", "Áo này còn hàng. Giá 200 nghìn.\n\nEm cảm ơn ạ.");
        t.on_turn_end("a", "completed");
        assert_eq!(heard.take(), ["Áo này còn hàng.", "Giá 200 nghìn.", "Em cảm ơn ạ."]);
        // A long one is read as far as is allowed, also when it comes once more.
        let long = "Câu này nói về trà. ".repeat(80);
        t.begin_reply("a");
        t.on_delta("a", "s1", &long);
        let once = heard.take();
        t.on_reset("a", &["s1".to_string()]);
        t.on_delta("a", "s1", &long);
        t.on_final_answer("a", "s1", &long);
        t.on_turn_end("a", "completed");
        assert!(!once.is_empty() && heard.take().is_empty());
    }

    #[test]
    fn moods_of_an_answer_said_again_come_once() {
        let (mut t, mut heard) = talk();
        t.begin_reply("a");
        assert!(t.on_mood("a", "happy", None));
        t.on_delta("a", "s1", "Chào bạn. ");
        t.on_reset("a", &["s1".to_string()]);
        assert!(t.on_mood("a", "happy", None));
        t.on_delta("a", "s1", "Chào bạn. ");
        assert!(t.on_mood("a", "sad", None));
        t.on_delta("a", "s1", "Tiếc quá nhỉ. ");
        t.on_turn_end("a", "completed");
        let marks: Vec<usize> = heard.captions().iter().map(|c| c.chars().filter(|c| is_mark(*c)).count()).collect();
        assert_eq!(marks, [1, 1]);
        assert_eq!(behind("A. B\u{e001}. \u{e002}C, d", 2), "\u{e001}. \u{e002}C, d");
        assert_eq!(behind("A. B. Cd", 2), "Cd");
    }

    #[test]
    fn pauses_depend_on_the_words_and_the_speaker() {
        let calm = Duration::from_millis(700);
        assert_eq!(pause_needed("Mấy giờ rồi?", calm), AFTER_DONE);
        assert_eq!(pause_needed("Thời tiết Hà Nội", calm), AFTER_UNSURE);
        assert_eq!(pause_needed("Mình muốn", calm), AFTER_OPEN);
        // Somebody who thinks in long pauses gets more time, within reason.
        assert!(pause_needed("Mấy giờ rồi?", Duration::from_millis(1300)) > Duration::from_millis(1200));
        assert!(pause_needed("Mấy giờ rồi?", Duration::from_secs(4)) <= Duration::from_millis(1300));
    }
}
