//! Shared pure-Rust 2D Live2D-style mascot ("PUNI" fox-girl maid): rig, physics and feelings
//! (the AI that answers says what she feels, [`feeling`] gives it a face and a body).
//!
//! Zero UI-framework dependency so both `punibot-app` (egui 0.38 in-app fallback) and
//! `punibot-pet` (eframe 0.31 DX12 DirectComposition desktop overlay) share exact geometry,
//! spring physics, reactions and asset bytes.

pub mod arms;
pub mod body;
pub mod feeling;
pub mod gesture;
pub mod outfit;
mod outfit_assets;

pub use feeling::{Mood, Move};
pub use gesture::Gesture;
pub use outfit::Outfit;

use arms::{Arm, Art, Bones, Goal, Spring};
use body::BodyPose;
use feeling::IdleAct;
use gesture::{Moves, Stance};
use outfit::ArmBones;
use serde::Deserialize;
use std::collections::{HashMap, VecDeque};
use std::f32::consts::PI;
use std::time::{Duration, Instant};

pub const RIG_MANIFEST_JSON: &str = include_str!("../../../assets/mascot/rig_manifest.json");

/// A feeling stays on her face this long (seconds) at least, and usually.
const MOOD_MIN: f32 = 1.5;
const MOOD_HOLD: f32 = 5.0;
/// For this long afterwards it still colours what she does on her own.
const AFTERGLOW: f32 = 150.0;

pub fn embedded_layer_bytes(file: &str) -> Option<&'static [u8]> {
    match file {
        "fox_tails.webp" => Some(include_bytes!("../../../assets/mascot/fox_tails.webp")),
        "back_hair.webp" => Some(include_bytes!("../../../assets/mascot/back_hair.webp")),
        "ear_left.webp" => Some(include_bytes!("../../../assets/mascot/ear_left.webp")),
        "ear_right.webp" => Some(include_bytes!("../../../assets/mascot/ear_right.webp")),
        "face_base.webp" => Some(include_bytes!("../../../assets/mascot/face_base.webp")),
        "eye_left_sclera.png" => Some(include_bytes!("../../../assets/mascot/eye_left_sclera.png")),
        "eye_left_iris.png" => Some(include_bytes!("../../../assets/mascot/eye_left_iris.png")),
        "eye_left_mask.png" => Some(include_bytes!("../../../assets/mascot/eye_left_mask.png")),
        "eye_left_lid.png" => Some(include_bytes!("../../../assets/mascot/eye_left_lid.png")),
        "eye_left_lash.png" => Some(include_bytes!("../../../assets/mascot/eye_left_lash.png")),
        "eye_left_closed.png" => Some(include_bytes!("../../../assets/mascot/eye_left_closed.png")),
        "eye_left_starry.png" => Some(include_bytes!("../../../assets/mascot/eye_left_starry.png")),
        "eye_right_sclera.png" => Some(include_bytes!("../../../assets/mascot/eye_right_sclera.png")),
        "eye_right_iris.png" => Some(include_bytes!("../../../assets/mascot/eye_right_iris.png")),
        "eye_right_mask.png" => Some(include_bytes!("../../../assets/mascot/eye_right_mask.png")),
        "eye_right_lid.png" => Some(include_bytes!("../../../assets/mascot/eye_right_lid.png")),
        "eye_right_lash.png" => Some(include_bytes!("../../../assets/mascot/eye_right_lash.png")),
        "eye_right_closed.png" => Some(include_bytes!("../../../assets/mascot/eye_right_closed.png")),
        "eye_right_starry.png" => Some(include_bytes!("../../../assets/mascot/eye_right_starry.png")),
        "brow_left.png" => Some(include_bytes!("../../../assets/mascot/brow_left.png")),
        "brow_right.png" => Some(include_bytes!("../../../assets/mascot/brow_right.png")),
        "mouth_closed.png" => Some(include_bytes!("../../../assets/mascot/mouth_closed.png")),
        "mouth_open.png" => Some(include_bytes!("../../../assets/mascot/mouth_open.png")),
        "mouth_pout.png" => Some(include_bytes!("../../../assets/mascot/mouth_pout.png")),
        "mouth_surprised.png" => Some(include_bytes!("../../../assets/mascot/mouth_surprised.png")),
        "mouth_cat.png" => Some(include_bytes!("../../../assets/mascot/mouth_cat.png")),
        "mouth_smug.png" => Some(include_bytes!("../../../assets/mascot/mouth_smug.png")),
        "mouth_frown.png" => Some(include_bytes!("../../../assets/mascot/mouth_frown.png")),
        "eye_left_happy.png" => Some(include_bytes!("../../../assets/mascot/eye_left_happy.png")),
        "eye_right_happy.png" => Some(include_bytes!("../../../assets/mascot/eye_right_happy.png")),
        "eye_left_heart.png" => Some(include_bytes!("../../../assets/mascot/eye_left_heart.png")),
        "eye_right_heart.png" => Some(include_bytes!("../../../assets/mascot/eye_right_heart.png")),
        "eye_left_dizzy.png" => Some(include_bytes!("../../../assets/mascot/eye_left_dizzy.png")),
        "eye_right_dizzy.png" => Some(include_bytes!("../../../assets/mascot/eye_right_dizzy.png")),
        "tear_left.png" => Some(include_bytes!("../../../assets/mascot/tear_left.png")),
        "tear_right.png" => Some(include_bytes!("../../../assets/mascot/tear_right.png")),
        "anger_mark.png" => Some(include_bytes!("../../../assets/mascot/anger_mark.png")),
        "front_hair.webp" => Some(include_bytes!("../../../assets/mascot/front_hair.webp")),
        "ahoge.webp" => Some(include_bytes!("../../../assets/mascot/ahoge.webp")),
        _ => outfit_assets::bytes(file),
    }
}

pub const BASE_HEIGHT_PT: f32 = 410.0;
pub const SCALE_MIN: f32 = 0.55;
pub const SCALE_MAX: f32 = 3.00;
pub const SLEEP_AFTER: Duration = Duration::from_secs(240);
pub const PET_WINDOW_TITLE: &str = "PUNI Mascot Pet";

#[derive(Debug, Clone, Deserialize)]
pub struct RigManifest {
    pub aspect: f32,
    #[serde(default)]
    pub silhouette_size: [usize; 2],
    #[serde(default)]
    pub silhouette_mask: Vec<String>,
    pub anchors: RigAnchors,
    pub layers: Vec<LayerSpec>,
    /// From the outfit (see [`outfit::OutfitManifest`]).
    #[serde(default)]
    pub arms: HashMap<String, ArmBones>,
    #[serde(default)]
    pub depth: HashMap<String, String>,
    #[serde(default)]
    pub forearm_only: Vec<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct RigAnchors {
    pub neck: [f32; 2],
    pub waist: [f32; 2],
    pub shoulder_l: [f32; 2],
    pub shoulder_r: [f32; 2],
    pub head_center: [f32; 2],
    pub face_radius: [f32; 2],
    pub eye_l: [f32; 2],
    pub eye_r: [f32; 2],
    pub eye_l_lash_drop: f32,
    pub eye_r_lash_drop: f32,
    pub brow_l: [f32; 2],
    pub brow_r: [f32; 2],
    pub mouth: [f32; 2],
    pub ear_l: [f32; 2],
    pub ear_r: [f32; 2],
    pub ahoge: [f32; 2],
    pub tail_root: [f32; 2],
    pub blush_left: [f32; 2],
    pub blush_right: [f32; 2],
    pub blush_radius: [f32; 2],
}

#[derive(Debug, Clone, Deserialize)]
pub struct LayerSpec {
    pub id: String,
    pub file: String,
    pub cols: usize,
    pub rows: usize,
    pub bbox: [f32; 4],
    /// The picture is drawn flipped left to right (the other arm's).
    #[serde(default)]
    pub flip: bool,
    #[serde(rename = "wireColor", default = "default_wire")]
    pub wire_color: [f32; 4],
}

fn default_wire() -> [f32; 4] {
    [0.6, 0.85, 1.0, 0.45]
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Expression {
    Normal,
    Happy,
    Wink,
    Love,
    Blush,
    Smug,
    Pout,
    Angry,
    Teary,
    Surprised,
    Excited,
    Thinking,
    Sleepy,
    Dizzy,
}

impl Expression {
    pub const ALL: &'static [Self] = &[
        Self::Normal,
        Self::Happy,
        Self::Wink,
        Self::Love,
        Self::Blush,
        Self::Smug,
        Self::Pout,
        Self::Angry,
        Self::Teary,
        Self::Surprised,
        Self::Excited,
        Self::Thinking,
        Self::Sleepy,
        Self::Dizzy,
    ];

}

#[derive(Debug, Clone, PartialEq)]
pub enum MascotState {
    Greeting { until: Instant },
    Idle,
    Headpat { until: Instant },
    Wave { until: Instant },
    Dance { until: Instant },
    Cheer { until: Instant },
    Poke { until: Instant },
    TailFluff { until: Instant },
    CodingFocus { until: Instant },
    Curious { until: Instant },
    Apologetic { until: Instant },
    Dizzy { until: Instant },
    Thinking,
    Sleepy,
    Dragging,
}

impl MascotState {
    pub fn is_lively(&self) -> bool {
        !matches!(self, Self::Idle | Self::Sleepy)
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct MascotInput {
    pub running: bool,
    pub streaming: bool,
    pub typing: bool,
    pub dark: bool,
    /// A spoken reply is playing; `speech_level` (0..1) is its loudness right now.
    pub speaking: bool,
    pub speech_level: f32,
    /// The microphone is recording (or the recording is being transcribed).
    pub listening: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ParticleKind {
    Heart,
    Sparkle,
    Note,
    Zzz,
}

#[derive(Clone, Debug)]
pub struct Particle {
    pub norm_x: f32,
    pub norm_y: f32,
    pub vel_x: f32,
    pub vel_y: f32,
    pub born: Instant,
    pub life: f32,
    pub size: f32,
    pub kind: ParticleKind,
}

#[derive(Clone, Debug)]
pub struct SpeechBubble {
    pub text: String,
    pub until: Instant,
}

/// Bilingual mascot text table (zero emojis per project guidelines).
#[derive(Clone, Copy, Debug)]
pub struct MascotPhrases {
    pub click_through: &'static str,
    pub show_mesh: &'static str,
    pub reset_all: &'static str,
    pub outfit: &'static str,
    pub hide: &'static str,
    pub say_hello: &'static str,
    pub say_pat: &'static str,
    pub say_poke: &'static str,
    pub say_tail: &'static str,
    pub say_cheer: &'static str,
    pub say_dance: &'static str,
    pub say_think: &'static str,
    pub say_nap: &'static str,
    pub say_error: &'static str,
    pub say_sorry: &'static str,
    pub say_dizzy: &'static str,
    pub listening: &'static str,
}

impl MascotPhrases {
    pub const VI: Self = Self {
        click_through: "Khóa xuyên chuột (giữ Ctrl để kéo)",
        show_mesh: "Hiện lưới Live2D",
        reset_all: "Đặt lại vị trí & kích thước",
        outfit: "Đổi trang phục",
        hide: "Ẩn linh vật",
        say_hello: "Xin chào! PUNI sẵn sàng giúp bạn rồi đây!",
        say_pat: "Hehe, xoa đầu dễ chịu quá đi!",
        say_poke: "Ơ kìa! Cần mình giúp gì cứ nhắn nhé!",
        say_tail: "Á, đừng nghịch đuôi xù của mình chứ!",
        say_cheer: "Hoàn thành rồi! Giỏi quá đi!",
        say_dance: "Cùng thư giãn một chút nào!",
        say_think: "Để mình suy nghĩ và xử lý giúp bạn...",
        say_nap: "Mình chợp mắt một chút nhé...",
        say_error: "Ôi, có chút trục trặc rồi, thử lại nhé!",
        say_sorry: "Đừng lo nhé, mình sẽ cùng bạn kiểm tra lại từng bước!",
        say_dizzy: "Ái chà... xoay vòng vòng chóng mặt quá đi!",
        listening: "Mình đang nghe nè...",
    };

    pub const EN: Self = Self {
        click_through: "Click-through lock (hold Ctrl to interact)",
        show_mesh: "Show Live2D mesh",
        reset_all: "Reset position & size",
        outfit: "Change outfit",
        hide: "Hide mascot",
        say_hello: "Hi there! PUNI is ready to help!",
        say_pat: "Hehe, headpats feel so nice!",
        say_poke: "Hey! Just ask if you need anything!",
        say_tail: "Eep, watch the fluffy tails!",
        say_cheer: "All done! Great job!",
        say_dance: "Let's take a fun little dance break!",
        say_think: "Let me think and work on that...",
        say_nap: "Taking a quick cozy nap...",
        say_error: "Oops, hit a small snag — let's check it!",
        say_sorry: "Don't worry, let's check it together step by step!",
        say_dizzy: "Whoa... shaking so fast made me dizzy!",
        listening: "I'm listening...",
    };

    pub fn for_lang(lang: &str) -> &'static Self {
        if lang.eq_ignore_ascii_case("en") {
            &Self::EN
        } else {
            &Self::VI
        }
    }
}

#[derive(Clone, Copy, Debug)]
struct Spring1D {
    pos: f32,
    vel: f32,
    stiffness: f32,
    damping: f32,
    limit: f32,
}

impl Spring1D {
    fn new(stiffness: f32, damping: f32) -> Self {
        Self { pos: 0.0, vel: 0.0, stiffness, damping, limit: 1.6 }
    }

    fn with_limit(stiffness: f32, damping: f32, limit: f32) -> Self {
        Self { pos: 0.0, vel: 0.0, stiffness, damping, limit }
    }

    fn step(&mut self, target: f32, dt: f32, impulse: f32) -> f32 {
        let clamped_dt = dt.min(0.045);
        let acc = (target - self.pos) * self.stiffness - self.vel * self.damping + impulse;
        self.vel += acc * clamped_dt;
        self.pos += self.vel * clamped_dt;
        if self.pos > self.limit {
            self.pos = self.limit;
            self.vel *= -0.3;
        } else if self.pos < -self.limit {
            self.pos = -self.limit;
            self.vel *= -0.3;
        }
        self.pos
    }
}

#[derive(Clone, Copy, Debug)]
struct RigParams {
    head_x: f32,
    head_y: f32,
    head_z: f32,
    eye_l: f32,
    eye_r: f32,
    gaze_x: f32,
    gaze_y: f32,
    brow: f32,
    brow_ang: f32,
    brow_arch: f32,
    brow_asym: f32,
    mouth: f32,
    mouth_pout: f32,
    mouth_surp: f32,
    mouth_cat: f32,
    mouth_smug: f32,
    mouth_frown: f32,
    blush: f32,
    starry: f32,
    eye_happy: f32,
    eye_heart: f32,
    eye_dizzy: f32,
    tears: f32,
    anger_mark: f32,
    body_x: f32,
    body_z: f32,
    breath: f32,
    ear_drop: f32,
    pupil_scale: f32,
}

impl RigParams {
    fn for_expr(expr: Expression) -> Self {
        let base = Self {
            head_x: 0.0, head_y: 0.0, head_z: 2.2,
            eye_l: 1.02, eye_r: 1.02, gaze_x: 0.0, gaze_y: 0.02,
            brow: 0.08, brow_ang: 0.04, brow_arch: 0.08, brow_asym: 0.0,
            mouth: 0.0, mouth_pout: 0.0, mouth_surp: 0.0,
            mouth_cat: 0.0, mouth_smug: 0.0, mouth_frown: 0.0,
            blush: 0.16, starry: 0.0,
            eye_happy: 0.0, eye_heart: 0.0, eye_dizzy: 0.0, tears: 0.0, anger_mark: 0.0,
            body_x: 0.0, body_z: 0.0, breath: 0.5, ear_drop: 0.08, pupil_scale: 1.0,
        };
        match expr {
            Expression::Normal => base,
            Expression::Happy => Self {
                head_x: 0.0, head_y: 2.6, head_z: 5.5,
                eye_l: 0.0, eye_r: 0.0, eye_happy: 1.0,
                brow: 0.36, brow_ang: 0.25, brow_arch: 0.45,
                mouth: 0.0, mouth_cat: 1.0, blush: 0.44, ear_drop: 0.42,
                ..base
            },
            Expression::Wink => Self {
                head_x: 5.2, head_y: 2.0, head_z: 8.5,
                eye_l: 1.0, eye_r: 0.0, gaze_x: -0.05,
                brow: 0.35, brow_ang: 0.0, brow_arch: 0.35,
                mouth: 0.90, blush: 0.36, starry: 0.50, ear_drop: 0.28, pupil_scale: 1.02,
                ..base
            },
            Expression::Love => Self {
                head_x: -3.5, head_y: 1.8, head_z: 6.8,
                eye_l: 1.04, eye_r: 1.04, eye_heart: 1.0,
                brow: 0.32, brow_ang: 0.42, brow_arch: 0.45,
                mouth: 0.0, mouth_cat: 1.0, blush: 0.92, starry: 0.45, ear_drop: 0.48, pupil_scale: 1.06,
                ..base
            },
            Expression::Blush => Self {
                head_x: -5.5, head_y: -4.2, head_z: 7.5,
                eye_l: 0.88, eye_r: 0.88, gaze_x: 0.28, gaze_y: -0.10,
                brow: 0.18, brow_ang: 0.72, brow_arch: 0.45,
                mouth: 0.0, blush: 0.96, starry: 0.35, ear_drop: -0.25, pupil_scale: 1.04,
                ..base
            },
            Expression::Smug => Self {
                head_x: 6.2, head_y: 1.5, head_z: -7.0,
                eye_l: 0.72, eye_r: 0.66, gaze_x: -0.20, gaze_y: -0.04,
                brow: 0.10, brow_ang: -0.15, brow_arch: 0.22, brow_asym: 0.75,
                mouth: 0.0, mouth_smug: 1.0, blush: 0.22, ear_drop: 0.18, pupil_scale: 0.98,
                ..base
            },
            Expression::Pout => Self {
                head_x: 6.5, head_y: -2.5, head_z: -6.5,
                eye_l: 0.84, eye_r: 0.84, gaze_x: -0.28, gaze_y: 0.04,
                brow: -0.58, brow_ang: -0.82, brow_arch: -0.35,
                mouth_pout: 1.0, blush: 0.48, ear_drop: -0.45, pupil_scale: 0.98,
                ..base
            },
            Expression::Angry => Self {
                head_x: -3.0, head_y: -2.0, head_z: -5.0,
                eye_l: 0.86, eye_r: 0.86, gaze_x: 0.0, gaze_y: 0.08,
                brow: -0.74, brow_ang: -0.96, brow_arch: -0.42,
                mouth_frown: 1.0, blush: 0.42, anger_mark: 1.0, ear_drop: -0.35, pupil_scale: 0.92,
                ..base
            },
            Expression::Teary => Self {
                head_x: -4.0, head_y: -4.8, head_z: 6.0,
                eye_l: 0.84, eye_r: 0.84, gaze_x: 0.0, gaze_y: -0.12,
                brow: 0.30, brow_ang: 0.88, brow_arch: 0.55,
                mouth_frown: 1.0, blush: 0.65, tears: 1.0, ear_drop: -0.68, pupil_scale: 1.05,
                ..base
            },
            Expression::Surprised => Self {
                head_x: 0.0, head_y: 5.5, head_z: -1.8,
                eye_l: 1.07, eye_r: 1.07, gaze_x: 0.0, gaze_y: 0.03,
                brow: 0.92, brow_ang: 0.06, brow_arch: 0.85,
                mouth: 0.95, mouth_surp: 1.0, blush: 0.24, starry: 0.15, ear_drop: 0.65, pupil_scale: 0.90,
                ..base
            },
            Expression::Excited => Self {
                head_x: 0.0, head_y: 4.5, head_z: 6.5,
                eye_l: 1.05, eye_r: 1.05, gaze_x: 0.0, gaze_y: 0.06,
                brow: 0.68, brow_ang: 0.32, brow_arch: 0.65,
                mouth: 1.0, blush: 0.58, starry: 0.95, ear_drop: 0.58, pupil_scale: 1.05,
                ..base
            },
            Expression::Thinking => Self {
                head_x: 8.5, head_y: 4.5, head_z: -8.0,
                eye_l: 0.88, eye_r: 0.95, gaze_x: 0.32, gaze_y: 0.14,
                brow: -0.18, brow_ang: -0.32, brow_arch: -0.10, brow_asym: 0.45,
                mouth_pout: 0.65, blush: 0.12, ear_drop: -0.22, pupil_scale: 0.97,
                ..base
            },
            Expression::Sleepy => Self {
                head_x: -2.0, head_y: -5.5, head_z: 9.0,
                eye_l: 0.0, eye_r: 0.0, gaze_x: 0.0, gaze_y: -0.08,
                brow: -0.18, brow_ang: 0.32, brow_arch: 0.22,
                blush: 0.30, ear_drop: -0.55,
                ..base
            },
            Expression::Dizzy => Self {
                head_x: 0.0, head_y: -2.5, head_z: 10.5,
                eye_l: 0.92, eye_r: 0.92, eye_dizzy: 1.0,
                brow: 0.25, brow_ang: 0.40, brow_asym: 0.85,
                mouth_frown: 1.0, blush: 0.55, ear_drop: -0.50,
                ..base
            },
        }
    }
}

struct Springs {
    head_x: Spring1D,
    head_y: Spring1D,
    head_z: Spring1D,
    body_x: Spring1D,
    body_z: Spring1D,
    hip_x: Spring1D,
    skirt_sway: Spring1D,
    knee_bend: Spring1D,
    gaze_x: Spring1D,
    gaze_y: Spring1D,
    brow_l: Spring1D,
    brow_r: Spring1D,
    bangs_x: Spring1D,
    bangs_y: Spring1D,
    side_hair_l: Spring1D,
    side_hair_r: Spring1D,
    back_hair: Spring1D,
    back_hair_tip: Spring1D,
    ahoge: Spring1D,
    ear_l: Spring1D,
    ear_r: Spring1D,
    tail_base: Spring1D,
    tail_tip: Spring1D,
    chest_y: Spring1D,
    hop_y: Spring1D,
    eye_jelly_x: Spring1D,
    eye_jelly_y: Spring1D,
    lash_wiggle: Spring1D,
}

impl Springs {
    fn new() -> Self {
        Self {
            head_x: Spring1D::with_limit(98.0, 12.2, 28.0),
            head_y: Spring1D::with_limit(108.0, 13.0, 22.0),
            head_z: Spring1D::with_limit(84.0, 10.8, 24.0),
            body_x: Spring1D::with_limit(58.0, 8.6, 16.0),
            body_z: Spring1D::with_limit(54.0, 8.2, 14.0),
            hip_x: Spring1D::with_limit(64.0, 8.8, 1.5),
            skirt_sway: Spring1D::with_limit(40.0, 4.6, 1.5),
            knee_bend: Spring1D::with_limit(135.0, 11.8, 1.2),
            gaze_x: Spring1D::with_limit(260.0, 23.0, 1.0),
            gaze_y: Spring1D::with_limit(260.0, 23.0, 1.0),
            brow_l: Spring1D::with_limit(148.0, 12.4, 2.0),
            brow_r: Spring1D::with_limit(138.0, 11.8, 2.0),
            bangs_x: Spring1D::new(135.0, 11.5),
            bangs_y: Spring1D::new(160.0, 13.0),
            side_hair_l: Spring1D::new(92.0, 8.2),
            side_hair_r: Spring1D::new(88.0, 8.0),
            back_hair: Spring1D::new(52.0, 5.8),
            back_hair_tip: Spring1D::new(34.0, 4.4),
            ahoge: Spring1D::new(115.0, 4.8),
            ear_l: Spring1D::new(105.0, 8.5),
            ear_r: Spring1D::new(105.0, 8.5),
            tail_base: Spring1D::new(44.0, 4.8),
            tail_tip: Spring1D::new(28.0, 3.6),
            chest_y: Spring1D::new(140.0, 10.0),
            hop_y: Spring1D::new(180.0, 12.5),
            eye_jelly_x: Spring1D::new(190.0, 11.0),
            eye_jelly_y: Spring1D::new(190.0, 11.0),
            lash_wiggle: Spring1D::new(145.0, 8.0),
        }
    }
}

pub struct GridVertex {
    pub bx: f32,
    pub by: f32,
    pub u: f32,
    pub v: f32,
}

pub struct LayerGeometry {
    pub id: String,
    pub file: String,
    pub verts: Vec<GridVertex>,
    pub indices: Vec<u32>,
    pub deformed: Vec<[f32; 2]>,
    pub wire_color_rgba: [u8; 4],
}

impl LayerGeometry {
    fn deform(&mut self, mut f: impl FnMut(f32, f32, f32, f32) -> [f32; 2]) {
        for (i, gv) in self.verts.iter().enumerate() {
            self.deformed[i] = f(gv.bx, gv.by, gv.u, gv.v);
        }
    }
}

pub fn build_culled_grid(spec: &LayerSpec, aspect: f32, img: &image::RgbaImage) -> (Vec<GridVertex>, Vec<u32>) {
    let cols = spec.cols.max(2);
    let rows = spec.rows.max(2);
    let (iw, ih) = img.dimensions();
    let [bx0, by0, bx1, by1] = spec.bbox;

    let mut verts = Vec::with_capacity((cols + 1) * (rows + 1));
    for r in 0..=rows {
        let v = r as f32 / rows as f32;
        let nv = by0 + (by1 - by0) * v;
        let my = 1.0 - nv * 2.0;
        for c in 0..=cols {
            let u = c as f32 / cols as f32;
            let nu = bx0 + (bx1 - bx0) * u;
            let mx = (nu * 2.0 - 1.0) * aspect;
            verts.push(GridVertex { bx: mx, by: my, u: if spec.flip { 1.0 - u } else { u }, v });
        }
    }

    let stride = cols + 1;
    let mut indices = Vec::with_capacity(cols * rows * 6);
    for r in 0..rows {
        let py0 = ((r as f32 / rows as f32) * ih as f32).floor() as u32;
        let py1 = ((((r + 1) as f32 / rows as f32) * ih as f32).ceil() as u32).min(ih);
        for c in 0..cols {
            // The same cell in the picture.
            let pc = if spec.flip { cols - 1 - c } else { c };
            let px0 = ((pc as f32 / cols as f32) * iw as f32).floor() as u32;
            let px1 = ((((pc + 1) as f32 / cols as f32) * iw as f32).ceil() as u32).min(iw);
            let mut max_a = 0u8;
            'scan: for py in py0..py1 {
                for px in px0..px1 {
                    let a = img.get_pixel(px, py).0[3];
                    if a > max_a {
                        max_a = a;
                        if max_a >= 12 {
                            break 'scan;
                        }
                    }
                }
            }
            if max_a < 3 {
                continue;
            }
            let i00 = (r * stride + c) as u32;
            let i10 = (r * stride + c + 1) as u32;
            let i01 = ((r + 1) * stride + c) as u32;
            let i11 = ((r + 1) * stride + c + 1) as u32;
            indices.extend_from_slice(&[i00, i10, i11, i00, i11, i01]);
        }
    }
    (verts, indices)
}

#[derive(Clone, Debug)]
pub struct SilhouetteMask {
    pub w: usize,
    pub h: usize,
    pub bits: Vec<bool>,
}

impl SilhouetteMask {
    pub fn from_manifest(m: &RigManifest) -> Self {
        let w = m.silhouette_size[0].max(1);
        let h = m.silhouette_size[1].max(1);
        let mut bits = vec![false; w * h];
        for (r, row) in m.silhouette_mask.iter().take(h).enumerate() {
            for (c, ch) in row.bytes().take(w).enumerate() {
                bits[r * w + c] = ch == b'1';
            }
        }
        Self { w, h, bits }
    }

    /// Hit-test normalized coordinates `(u, v)` (`0..1`) within character bounding box.
    pub fn hit_test_norm(&self, u: f32, v: f32) -> bool {
        if !(-0.04..=1.04).contains(&u) || !(-0.04..=1.04).contains(&v) {
            return false;
        }
        let uc = u.clamp(0.0, 0.999);
        let vc = v.clamp(0.0, 0.999);
        let cx = (uc * self.w as f32) as isize;
        let cy = (vc * self.h as f32) as isize;
        for dy in -1..=1 {
            for dx in -1..=1 {
                let ny = (cy + dy).clamp(0, self.h as isize - 1) as usize;
                let nx = (cx + dx).clamp(0, self.w as isize - 1) as usize;
                if self.bits[ny * self.w + nx] {
                    return true;
                }
            }
        }
        false
    }
}

pub struct DecodedLayer {
    pub geometry: LayerGeometry,
    pub width: u32,
    pub height: u32,
    pub rgba: Vec<u8>,
}

impl DecodedLayer {
    fn decode(spec: &LayerSpec, aspect: f32) -> Option<Self> {
        let img = image::load_from_memory(embedded_layer_bytes(&spec.file)?).ok()?.into_rgba8();
        let (width, height) = img.dimensions();
        let (verts, indices) = build_culled_grid(spec, aspect, &img);
        let deformed = verts.iter().map(|v| [v.bx, v.by]).collect();
        let wc = spec.wire_color;
        let wire_color_rgba = [(wc[0] * 255.0) as u8, (wc[1] * 255.0) as u8, (wc[2] * 255.0) as u8, (wc[3] * 140.0) as u8];
        Some(Self {
            geometry: LayerGeometry { id: spec.id.clone(), file: spec.file.clone(), verts, indices, deformed, wire_color_rgba },
            width,
            height,
            rgba: img.into_raw(),
        })
    }
}

/// Shrink an RGBA (unmultiplied) layer to `w`×`h`: filtered in premultiplied
/// alpha (no dark fringes at the edges) with a kernel as wide as the shrink
/// (no aliasing). Renderers without mipmaps draw the layers several times
/// smaller than their pixels; sampling the full-size picture there sparkles
/// and shows stair steps, so they draw a copy made here instead.
pub fn resample_rgba(src: &[u8], sw: u32, sh: u32, w: u32, h: u32) -> Vec<u8> {
    let (w, h) = (w.max(1), h.max(1));
    if (w, h) == (sw, sh) || src.len() != (sw * sh * 4) as usize {
        return src.to_vec();
    }
    let pre: Vec<f32> = src
        .chunks_exact(4)
        .flat_map(|p| {
            let a = p[3] as f32 / 255.0;
            [p[0] as f32 / 255.0 * a, p[1] as f32 / 255.0 * a, p[2] as f32 / 255.0 * a, a]
        })
        .collect();
    let Some(img) = image::Rgba32FImage::from_raw(sw, sh, pre) else {
        return src.to_vec();
    };
    let out = image::imageops::resize(&img, w, h, image::imageops::FilterType::Triangle);
    out.into_raw()
        .chunks_exact(4)
        .flat_map(|p| {
            let a = p[3].clamp(0.0, 1.0);
            let un = |c: f32| if a > 1e-4 { ((c / a).clamp(0.0, 1.0) * 255.0).round() as u8 } else { 0 };
            [un(p[0]), un(p[1]), un(p[2]), (a * 255.0).round() as u8]
        })
        .collect()
}

/// The texture height (pixels) a layer needs when the whole canvas is drawn
/// `canvas_px` pixels tall: its share of the canvas, with 1.5× headroom so
/// bilinear sampling stays sharp, never more than the picture has.
pub fn layer_texture_height(bbox: [f32; 4], layer_h: u32, canvas_px: f32) -> u32 {
    let shown = (bbox[3] - bbox[1]).abs() * canvas_px;
    ((shown * 1.5).ceil() as u32).clamp(8, layer_h.max(8))
}

pub struct LoadedRigData {
    pub manifest: RigManifest,
    pub silhouette: SilhouetteMask,
    pub layers: Vec<DecodedLayer>,
}

/// One layer's picture, decoded again from the embedded PNG: (width,
/// height, unmultiplied RGBA). Renderers that keep only the size they draw
/// use it to make another size when the zoom changes.
pub fn decode_layer_rgba(file: &str) -> Option<(u32, u32, Vec<u8>)> {
    let img = image::load_from_memory(embedded_layer_bytes(file)?).ok()?.into_rgba8();
    let (w, h) = img.dimensions();
    Some((w, h, img.into_raw()))
}

impl LoadedRigData {
    /// The shared head and tails, wearing `outfit`.
    pub fn decode(outfit: Outfit) -> Option<Self> {
        let mut manifest: RigManifest = serde_json::from_str(RIG_MANIFEST_JSON).ok()?;
        outfit.dress(&mut manifest)?;
        let silhouette = SilhouetteMask::from_manifest(&manifest);
        // About fifty pictures: shared between a few threads, so a change of
        // clothes takes a blink.
        let next = std::sync::atomic::AtomicUsize::new(0);
        let (specs, aspect) = (&manifest.layers, manifest.aspect);
        let workers = std::thread::available_parallelism().map_or(2, |n| n.get()).clamp(1, 6);
        let mut done: Vec<(usize, Option<DecodedLayer>)> = std::thread::scope(|s| {
            let handles: Vec<_> = (0..workers)
                .map(|_| {
                    s.spawn(|| {
                        let mut mine = Vec::new();
                        loop {
                            let i = next.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                            let Some(spec) = specs.get(i) else { break mine };
                            mine.push((i, DecodedLayer::decode(spec, aspect)));
                        }
                    })
                })
                .collect();
            handles.into_iter().flat_map(|h| h.join().unwrap_or_default()).collect()
        });
        done.sort_by_key(|(i, _)| *i);
        let layers: Vec<DecodedLayer> = done.into_iter().map(|(_, l)| l).collect::<Option<_>>()?;
        if layers.len() != manifest.layers.len() {
            return None;
        }
        Some(Self { manifest, silhouette, layers })
    }
}

/// How wide the mouth moves for a piece of streamed text (0.35..1): more vowels, wider.
pub fn stream_chunk_energy(chunk: &str) -> f32 {
    let (mut vowels, mut total) = (0u32, 0u32);
    for ch in chunk.chars().filter(|c| !c.is_whitespace()) {
        total += 1;
        if matches!(ch.to_ascii_lowercase(), 'a' | 'e' | 'i' | 'o' | 'u' | 'y') || !ch.is_ascii() {
            vowels += 1;
        }
    }
    if total == 0 {
        0.0
    } else {
        (0.45 + (vowels as f32 / total as f32) * 0.85).clamp(0.35, 1.0)
    }
}

#[inline]
pub fn clamp(v: f32, lo: f32, hi: f32) -> f32 {
    v.max(lo).min(hi)
}

#[inline]
pub fn lerp(a: f32, b: f32, t: f32) -> f32 {
    a + (b - a) * t
}

#[inline]
pub fn smoothstep(e0: f32, e1: f32, x: f32) -> f32 {
    let t = clamp((x - e0) / (e1 - e0), 0.0, 1.0);
    t * t * (3.0 - 2.0 * t)
}

#[inline]
pub fn rotate_around(x: f32, y: f32, px: f32, py: f32, rad: f32) -> [f32; 2] {
    let dx = x - px;
    let dy = y - py;
    let (s, c) = rad.sin_cos();
    [px + dx * c - dy * s, py + dx * s + dy * c]
}

#[inline]
pub fn to_model(pt: [f32; 2], aspect: f32) -> [f32; 2] {
    [(pt[0] * 2.0 - 1.0) * aspect, 1.0 - pt[1] * 2.0]
}

#[inline]
pub fn drag_swing_offsets(vx: f32, vy: f32) -> (f32, f32, f32, f32) {
    let sw_z = clamp(-vx * 0.011, -13.0, 13.0);
    let sw_x = clamp(-vx * 0.006, -7.0, 7.0);
    let sw_hair = clamp(-vx * 0.0012, -1.2, 1.2);
    let sw_arm = clamp(-vx * 0.00028 + vy * 0.00018, -0.32, 0.32);
    (sw_z, sw_x, sw_hair, sw_arm)
}

pub struct DrawCmd {
    pub layer_idx: usize,
    pub tint: [u8; 4],
    pub offset_px: [f32; 2],
    pub wire: bool,
}

pub struct BlushDraw {
    pub model_pt: [f32; 2],
    pub rx_frac: f32,
    pub ry_frac: f32,
    pub alpha_scales: [(f32, u8); 3],
}

pub struct DrawList {
    pub cmds: Vec<DrawCmd>,
    pub blush_after: usize,
    pub blushes: Option<[BlushDraw; 2]>,
}

/// Framework-agnostic mascot state machine, spring physics, and deformed mesh vertices.
pub struct MascotCore {
    pub manifest: RigManifest,
    pub silhouette: SilhouetteMask,
    pub geometries: Vec<LayerGeometry>,
    id_to_idx: HashMap<String, usize>,
    pub state: MascotState,
    state_started: Instant,
    prev_eff_expr: Expression,
    pub manual_expr: Option<Expression>,
    /// What she feels now (it shows on her face until `mood_until`), not to be
    /// replaced before `mood_settled`, and what the AI sent meanwhile.
    mood: Mood,
    mood_until: Instant,
    mood_settled: Instant,
    feelings: VecDeque<(Mood, Option<Move>)>,
    /// The mood that lingers after her face relaxed, and until when.
    afterglow: (Mood, Instant),
    /// Counts the gestures she picked herself, to take them in turn.
    picks: usize,
    stream_energy: f32,
    last_stream_at: Instant,
    params: RigParams,
    springs: Springs,
    prev_head_x: f32,
    prev_head_y: f32,
    prev_head_z: f32,
    prev_body_x: f32,
    prev_gaze_x: f32,
    prev_gaze_y: f32,
    clock: Option<Instant>,
    start: Instant,
    last_frame: Instant,
    last_interaction: Instant,
    /// When something set her moving last (another state, a feeling, let go).
    stirred: Instant,
    blink_countdown: f32,
    blink_phase: f32,
    blink_val: f32,
    double_blink_queued: bool,
    saccade_countdown: f32,
    saccade_target: [f32; 2],
    last_cursor_gaze: [f32; 2],
    cursor_still_secs: f32,
    mouth_width_mod: f32,
    pub drag_vel: [f32; 2],
    shake_energy: f32,
    prev_drag_sign: i8,
    pub show_mesh: bool,
    pub particles: Vec<Particle>,
    pub bubble: Option<SpeechBubble>,
    /// The last line [`MascotCore::say`] said, for the host to speak aloud.
    said: Option<String>,
    was_running: bool,
    idle_act_countdown: f32,
    idle_act_idx: u8,
    click_cycle: u8,
    greeted: bool,
    hover_pat_accum: f32,
    last_pat_norm: Option<[f32; 2]>,
    /// The two live arms (left, right) and where their forearms aim.
    arms: [Arm; 2],
    arm_aim: [f32; 2],
    /// The joints of every drawn arm, left and right.
    bones: HashMap<(Art, bool), Bones>,
    /// The body's stance, easing from one gesture to the next.
    stance: [Spring; Stance::LEN],
    /// What she is doing, and for how long (seconds).
    act: Act,
    act_t: f32,
    /// Where in the dance a `Dance` state began (beats).
    dance_from: f32,
    /// The body now, for everything that hangs on it.
    body: BodyPose,
    head_roll: f32,
    /// Where the neck was and how fast it moves (hair, ears and skirt trail behind it).
    neck_at: [f32; 2],
    neck_vel: [f32; 2],
    /// The eyes and the mouth on screen; they change shape while shut.
    eyes: EyeShow,
    eye_shut: f32,
    eye_now: [f32; 2],
    mouth: MouthShow,
    mouth_pop: Spring,
    /// A gesture asked for from the menu, and when it ends.
    asked: Option<(Gesture, Instant)>,
}

/// How long until the next picture ([`MascotCore::tick`]).
const MOVING: Duration = Duration::from_millis(16);
const STILL: Duration = Duration::from_millis(48);

/// What she is doing, as far as the arms and the stance go.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Act {
    Gesture(Gesture),
    Talk,
    Dance,
}

/// The eyes on screen. Another shape takes over only while they are shut.
#[derive(Debug, Clone, Copy, PartialEq)]
enum EyeShow {
    Open,
    Heart,
    Happy,
    Dizzy,
}

/// The mouth on screen: always exactly one.
#[derive(Debug, Clone, Copy, PartialEq)]
enum MouthShow {
    Closed,
    Pout,
    Cat,
    Smug,
    Frown,
    Open,
    Surprised,
}

fn rest_arm(bones: &HashMap<(Art, bool), Bones>, left: bool) -> Arm {
    let x = if left { -0.14 } else { 0.14 };
    let fallback = Bones { shoulder: [x, 0.40], elbow: [x * 1.6, 0.16], wrist: [x * 2.2, -0.04] };
    Arm::new(bones.get(&(Art::Rest, left)).copied().unwrap_or(fallback))
}

impl MascotCore {
    pub fn from_decoded(data: LoadedRigData) -> Self {
        let now = Instant::now();
        let mut geometries = Vec::with_capacity(data.layers.len());
        let mut id_to_idx = HashMap::with_capacity(data.layers.len());
        for (i, dl) in data.layers.into_iter().enumerate() {
            id_to_idx.insert(dl.geometry.id.clone(), i);
            geometries.push(dl.geometry);
        }
        let aspect = data.manifest.aspect;
        let mut bones = HashMap::new();
        for art in Art::ALL {
            for left in [true, false] {
                if let Some(b) = data.manifest.arms.get(art.layer(left)) {
                    let b = Bones { shoulder: to_model(b.shoulder, aspect), elbow: to_model(b.elbow, aspect), wrist: to_model(b.wrist, aspect) };
                    // The other side of a thinking pose is not this art.
                    if (b.shoulder[0] < 0.0) == left {
                        bones.insert((art, left), b);
                    }
                }
            }
        }
        Self {
            manifest: data.manifest,
            silhouette: data.silhouette,
            geometries,
            id_to_idx,
            state: MascotState::Greeting { until: now + Duration::from_secs_f32(2.8) },
            state_started: now,
            prev_eff_expr: Expression::Normal,
            manual_expr: None,
            mood: Mood::Calm,
            mood_until: now,
            mood_settled: now,
            feelings: VecDeque::new(),
            afterglow: (Mood::Calm, now),
            picks: 0,
            stream_energy: 0.0,
            last_stream_at: now - Duration::from_secs(10),
            params: RigParams::for_expr(Expression::Normal),
            springs: Springs::new(),
            prev_head_x: 0.0,
            prev_head_y: 0.0,
            prev_head_z: 0.0,
            prev_body_x: 0.0,
            prev_gaze_x: 0.0,
            prev_gaze_y: 0.0,
            clock: None,
            start: now,
            last_frame: now,
            last_interaction: now,
            stirred: now,
            blink_countdown: 2.3,
            blink_phase: 0.0,
            blink_val: 1.0,
            double_blink_queued: false,
            saccade_countdown: 1.8,
            saccade_target: [0.0, 0.0],
            last_cursor_gaze: [0.0, 0.0],
            cursor_still_secs: 0.0,
            mouth_width_mod: 1.0,
            drag_vel: [0.0, 0.0],
            shake_energy: 0.0,
            prev_drag_sign: 0,
            show_mesh: false,
            particles: Vec::new(),
            bubble: None,
            said: None,
            was_running: false,
            idle_act_countdown: 12.0,
            idle_act_idx: 0,
            click_cycle: 0,
            greeted: false,
            hover_pat_accum: 0.0,
            last_pat_norm: None,
            arms: [rest_arm(&bones, true), rest_arm(&bones, false)],
            arm_aim: [0.0; 2],
            bones,
            stance: [Spring::at(0.0); Stance::LEN],
            act: Act::Gesture(Gesture::Rest),
            act_t: 0.0,
            dance_from: 0.0,
            body: BodyPose::default(),
            head_roll: 0.0,
            neck_at: [0.0; 2],
            neck_vel: [0.0; 2],
            eyes: EyeShow::Open,
            eye_shut: 0.0,
            eye_now: [1.0; 2],
            mouth: MouthShow::Closed,
            mouth_pop: Spring::at(1.0),
            asked: None,
        }
    }

    /// The time she lives by: the real one, or the one set with [`MascotCore::set_clock`].
    fn now(&self) -> Instant {
        self.clock.unwrap_or_else(Instant::now)
    }

    /// Makes time stand at `at` until set again, to draw her frame by frame.
    pub fn set_clock(&mut self, at: Instant) {
        self.clock = Some(at);
    }

    /// When she was made (the start of her clock).
    pub fn born(&self) -> Instant {
        self.start
    }

    /// Changes clothes: the new layers replace the old ones, while what she is
    /// doing, her mood and her bubble go on.
    pub fn wear(&mut self, data: LoadedRigData) {
        let next = Self::from_decoded(data);
        self.manifest = next.manifest;
        self.silhouette = next.silhouette;
        self.geometries = next.geometries;
        self.id_to_idx = next.id_to_idx;
        self.bones = next.bones;
    }

    /// Makes one gesture for a few seconds, with the face that goes with it.
    pub fn trigger_gesture(&mut self, g: Gesture) {
        self.hold_gesture(g, Duration::from_secs_f32(4.2));
        let (x, y, kind) = match g {
            Gesture::Heart => (0.5, 0.34, ParticleKind::Heart),
            Gesture::Point | Gesture::Cheer => (0.68, 0.22, ParticleKind::Sparkle),
            _ => return,
        };
        for i in 0..3 {
            self.spawn_particle(x + (i as f32 - 1.0) * 0.07, y, kind);
        }
    }

    /// Keeps one gesture for `time`.
    pub fn hold_gesture(&mut self, g: Gesture, time: Duration) {
        let now = self.now();
        self.enter_state(MascotState::Idle, now);
        self.last_interaction = now;
        self.manual_expr = None;
        self.asked = Some((g, now + time));
    }

    /// What her state, mood or speech asks for now.
    fn wanted_act(&self, expr: Expression, input: &MascotInput, st_s: f32) -> Act {
        let g = match &self.state {
            MascotState::Greeting { .. } | MascotState::Wave { .. } => if st_s < 2.45 { Gesture::Wave } else { Gesture::Rest },
            MascotState::Cheer { .. } => Gesture::Cheer,
            MascotState::Dance { .. } => return Act::Dance,
            MascotState::TailFluff { .. } => Gesture::Hips,
            MascotState::Headpat { .. } | MascotState::Apologetic { .. } | MascotState::Poke { .. } | MascotState::Sleepy => Gesture::Shy,
            MascotState::Thinking | MascotState::Curious { .. } => Gesture::Think,
            MascotState::CodingFocus { .. } => if st_s < 1.6 { Gesture::Point } else { Gesture::Think },
            MascotState::Dizzy { .. } | MascotState::Dragging => Gesture::Rest,
            MascotState::Idle => match self.asked {
                Some((g, _)) => g,
                None if input.speaking || input.streaming => return Act::Talk,
                None => match expr {
                    Expression::Love => Gesture::Heart,
                    Expression::Blush | Expression::Teary | Expression::Sleepy => Gesture::Shy,
                    Expression::Thinking => Gesture::Think,
                    Expression::Wink => Gesture::Point,
                    Expression::Excited => Gesture::Cheer,
                    Expression::Smug | Expression::Pout | Expression::Angry => Gesture::Hips,
                    _ => Gesture::Rest,
                },
            },
        };
        Act::Gesture(g)
    }

    fn bones_of(&self, art: Art, left: bool) -> Option<Bones> {
        self.bones.get(&(art, left)).copied()
    }

    fn enter_state(&mut self, next: MascotState, now: Instant) {
        self.state = next;
        (self.state_started, self.stirred) = (now, now);
        self.dance_from = 0.0;
    }

    /// Shows a line in the speech bubble and offers it to the host to say aloud
    /// ([`MascotCore::take_said`]).
    pub fn say(&mut self, text: impl Into<String>, secs: f32) {
        let text = text.into();
        self.said = Some(text.clone());
        self.show_text(text, secs);
    }

    /// Shows text in the speech bubble only.
    pub fn show_text(&mut self, text: impl Into<String>, secs: f32) {
        self.bubble = Some(SpeechBubble {
            text: text.into(),
            until: self.now() + Duration::from_secs_f32(secs),
        });
    }

    /// Shows the part of a spoken reply that is playing, long enough to read it.
    pub fn show_caption(&mut self, text: &str) {
        let mut t: String = text.chars().take(160).collect();
        if t.len() < text.len() {
            t.push('\u{2026}');
        }
        let secs = (2.5 + t.chars().count() as f32 / 13.0).min(14.0);
        self.show_text(t, secs);
    }

    /// The line [`MascotCore::say`] said last, once.
    pub fn take_said(&mut self) -> Option<String> {
        self.said.take()
    }

    pub fn spawn_particle(&mut self, norm_x: f32, norm_y: f32, kind: ParticleKind) {
        let now = self.now();
        let spread = ((self.particles.len() as f32 * 1.73).sin()) * 0.08;
        self.particles.push(Particle {
            norm_x,
            norm_y,
            vel_x: spread,
            vel_y: -0.11 - (self.particles.len() % 3) as f32 * 0.025,
            born: now,
            life: 1.35,
            size: match kind {
                ParticleKind::Heart => 11.0,
                ParticleKind::Zzz => 13.0,
                _ => 10.0,
            },
            kind,
        });
    }

    /// The AI feels this while it says what it is saying now. Each mood stays
    /// on her face for a moment; more of them wait for their turn.
    pub fn feel(&mut self, mood: Mood, mv: Option<Move>) {
        let now = self.now();
        self.last_interaction = now;
        if self.feelings.len() >= 3 {
            self.feelings.pop_front();
        }
        self.feelings.push_back((mood, mv));
        self.next_feeling(now);
    }

    fn next_feeling(&mut self, now: Instant) {
        if now >= self.mood_settled {
            if let Some((mood, mv)) = self.feelings.pop_front() {
                self.show_feeling(mood, mv, MOOD_HOLD, now);
            }
        }
    }

    fn show_feeling(&mut self, mood: Mood, mv: Option<Move>, secs: f32, now: Instant) {
        if matches!(self.state, MascotState::Dragging) {
            return;
        }
        self.stirred = now;
        self.mood = mood;
        self.mood_until = now + Duration::from_secs_f32(secs);
        self.mood_settled = now + Duration::from_secs_f32(MOOD_MIN.min(secs));
        self.afterglow = (mood, now + Duration::from_secs_f32(secs + AFTERGLOW));
        self.manual_expr = None;
        // A feeling is stronger than what she was busy with.
        self.enter_state(MascotState::Idle, now);
        self.asked = None;
        let picked = || {
            let choice = mood.gestures();
            choice[self.picks % choice.len()].map(Move::Gesture)
        };
        let mv = mv.or_else(picked);
        self.picks += 1;
        match mv {
            Some(Move::Dance) => self.dance_a_little(now),
            Some(Move::Gesture(g)) => self.asked = Some((g, now + Duration::from_secs_f32(2.8))),
            None => {}
        }
        let e = mood.energy();
        self.springs.ahoge.vel += 10.0 * e;
        self.springs.ear_l.vel += 5.0 * e;
        self.springs.ear_r.vel += 5.0 * e;
        self.springs.tail_base.vel += 8.0 * e.max(0.0);
        self.springs.knee_bend.vel += 3.5 * e.max(0.0);
        if mood == Mood::Excited || mood == Mood::Surprised {
            self.springs.hop_y.vel += 1.1;
        }
        let burst = match (mood, mv) {
            (Mood::Love, _) | (_, Some(Move::Gesture(Gesture::Heart))) => Some((0.5, 0.34, ParticleKind::Heart)),
            (Mood::Excited | Mood::Proud, _) => Some((0.62, 0.2, ParticleKind::Sparkle)),
            _ => None,
        };
        if let Some((x, y, kind)) = burst {
            for i in 0..3 {
                self.spawn_particle(x + (i as f32 - 1.0) * 0.07, y, kind);
            }
        }
    }

    /// The end of the dance: a few beats, hearts at the last one.
    fn dance_a_little(&mut self, now: Instant) {
        self.enter_state(MascotState::Dance { until: now + Duration::from_secs_f32((gesture::DANCE_BEATS - gesture::SHORT_DANCE_FROM) * gesture::BEAT) }, now);
        self.dance_from = gesture::SHORT_DANCE_FROM;
    }

    /// Her name was called: wide awake, ears up, all attention.
    pub fn called(&mut self) {
        let now = self.now();
        self.last_interaction = now;
        self.feelings.clear();
        self.bubble = None;
        self.mood_settled = now;
        self.show_feeling(Mood::Happy, None, 2.2, now);
        self.asked = None;
        self.springs.ear_l.vel += 7.0;
        self.springs.ear_r.vel += 7.0;
        self.springs.ahoge.vel += 14.0;
        self.springs.hop_y.vel += 1.2;
        self.springs.knee_bend.vel += 3.0;
    }

    /// The user wrote something: she listens. What she feels about it, the AI says.
    pub fn on_user_message(&mut self) {
        let now = self.now();
        self.last_interaction = now;
        self.manual_expr = None;
        self.feelings.clear();
        self.mood_settled = now;
        self.mood_until = self.mood_until.min(now + Duration::from_millis(700));
        if matches!(self.state, MascotState::Sleepy) {
            self.enter_state(MascotState::Idle, now);
        }
        self.springs.ear_l.vel += 3.5;
        self.springs.ear_r.vel += 3.5;
        self.springs.ahoge.vel += 6.0;
    }

    pub fn on_stream_chunk(&mut self, chunk: &str) {
        let now = self.now();
        self.last_stream_at = now;
        self.last_interaction = now;
        self.stream_energy = lerp(self.stream_energy, stream_chunk_energy(chunk), 0.72);
        if matches!(self.state, MascotState::Sleepy) {
            self.state = MascotState::Idle;
        }
    }

    pub fn on_tool_activity(&mut self, tool_name: &str) {
        let now = self.now();
        self.last_interaction = now;
        let lower = tool_name.to_lowercase();
        if lower.contains("edit") || lower.contains("write") || lower.contains("exec") || lower.contains("shell") {
            self.enter_state(MascotState::CodingFocus { until: now + Duration::from_secs_f32(3.0) }, now);
        } else {
            self.springs.ear_l.vel += 3.5;
            self.springs.ear_r.vel -= 3.5;
        }
    }

    /// The answer is complete.
    pub fn on_turn_done(&mut self) {
        let now = self.now();
        self.last_interaction = now;
        self.stream_energy = 0.0;
        if matches!(self.state, MascotState::Thinking | MascotState::CodingFocus { .. }) {
            self.enter_state(MascotState::Idle, now);
        }
    }

    /// No answer came: the one thing she has to feel about by herself.
    pub fn on_turn_error(&mut self, error: &str, p: &MascotPhrases) {
        let now = self.now();
        self.last_interaction = now;
        self.manual_expr = None;
        self.stream_energy = 0.0;
        self.feelings.clear();
        self.mood_until = now;
        self.enter_state(MascotState::Apologetic { until: now + Duration::from_secs_f32(3.2) }, now);
        self.springs.ear_l.vel -= 4.0;
        self.springs.ear_r.vel += 4.0;
        self.say(if error.is_empty() { p.say_error } else { p.say_sorry }, 3.2);
    }

    pub fn trigger_wave(&mut self, p: &MascotPhrases) {
        let now = self.now();
        self.manual_expr = None;
        self.enter_state(MascotState::Wave { until: now + Duration::from_secs_f32(2.8) }, now);
        self.springs.knee_bend.vel += 4.0;
        self.last_interaction = now;
        self.say(p.say_hello, 2.6);
    }

    pub fn trigger_dance(&mut self, p: &MascotPhrases) {
        let now = self.now();
        self.manual_expr = None;
        self.enter_state(MascotState::Dance { until: now + Duration::from_secs_f32(gesture::DANCE_BEATS * gesture::BEAT) }, now);
        self.springs.knee_bend.vel += 4.8;
        self.springs.hip_x.vel += 4.5;
        self.springs.tail_base.vel += 12.0;
        self.last_interaction = now;
        self.say(p.say_dance, 2.8);
        self.spawn_particle(0.5, 0.12, ParticleKind::Heart);
    }

    pub fn trigger_headpat(&mut self, p: &MascotPhrases) {
        let now = self.now();
        self.last_interaction = now;
        self.manual_expr = None;
        self.enter_state(MascotState::Headpat { until: now + Duration::from_secs_f32(2.8) }, now);
        self.springs.knee_bend.vel += 3.2;
        self.springs.ear_l.vel += 6.5;
        self.springs.ear_r.vel -= 6.5;
        self.springs.ahoge.vel += 14.0;
        self.springs.tail_base.vel += 10.0;
        self.say(p.say_pat, 2.8);
        self.spawn_particle(0.5, 0.08, ParticleKind::Heart);
    }

    pub fn handle_character_click(&mut self, rx: f32, ry: f32, p: &MascotPhrases) {
        let now = self.now();
        if ry < 0.24 {
            self.trigger_headpat(p);
        } else if rx < 0.36 && ry > 0.26 && ry < 0.88 {
            self.last_interaction = now;
            self.manual_expr = None;
            self.enter_state(MascotState::TailFluff { until: now + Duration::from_secs_f32(2.7) }, now);
            self.springs.knee_bend.vel += 4.5;
            self.springs.tail_base.vel += 14.0;
            self.springs.tail_tip.vel -= 12.0;
            self.springs.hop_y.vel += 1.45;
            self.springs.ahoge.vel += 14.0;
            self.say(p.say_tail, 2.8);
            self.spawn_particle(0.22, 0.50, ParticleKind::Sparkle);
        } else {
            self.last_interaction = now;
            self.manual_expr = None;
            let step = self.click_cycle % 4;
            self.click_cycle = (self.click_cycle + 1) % 4;
            match step {
                0 => {
                    self.enter_state(MascotState::Wave { until: now + Duration::from_secs_f32(2.8) }, now);
                    self.springs.knee_bend.vel += 4.0;
                    self.say(p.say_hello, 2.6);
                    self.spawn_particle(0.84, 0.20, ParticleKind::Sparkle);
                }
                1 => {
                    self.enter_state(MascotState::Dance { until: now + Duration::from_secs_f32(gesture::DANCE_BEATS * gesture::BEAT) }, now);
                    self.springs.knee_bend.vel += 4.5;
                    self.springs.hip_x.vel += 4.2;
                    self.springs.tail_base.vel += 11.0;
                    self.say(p.say_dance, 2.6);
                    self.spawn_particle(0.50, 0.14, ParticleKind::Note);
                }
                2 => {
                    self.enter_state(MascotState::Cheer { until: now + Duration::from_secs_f32(2.8) }, now);
                    self.springs.knee_bend.vel += 6.2;
                    self.say(p.say_cheer, 2.6);
                    self.spawn_particle(0.50, 0.14, ParticleKind::Heart);
                }
                _ => {
                    self.enter_state(MascotState::Poke { until: now + Duration::from_secs_f32(2.4) }, now);
                    self.springs.knee_bend.vel += 3.5;
                    self.springs.hip_x.vel -= 3.2;
                    self.springs.ahoge.vel += 12.0;
                    self.say(p.say_poke, 2.4);
                    self.spawn_particle(0.50, 0.16, ParticleKind::Heart);
                }
            }
        }
    }

    pub fn trigger_dizzy(&mut self, p: &MascotPhrases) {
        let now = self.now();
        self.manual_expr = None;
        self.enter_state(MascotState::Dizzy { until: now + Duration::from_secs_f32(3.6) }, now);
        self.springs.ear_l.vel -= 5.0;
        self.springs.ear_r.vel += 5.0;
        self.springs.ahoge.vel += 14.0;
        self.last_interaction = now;
        self.say(p.say_dizzy, 3.2);
    }

    pub fn step_headpat_scrub(&mut self, norm: Option<[f32; 2]>, char_w: f32, char_h: f32, p: &MascotPhrases) {
        let Some([rx, ry]) = norm else {
            self.last_pat_norm = None;
            self.hover_pat_accum = 0.0;
            return;
        };
        if ry < 0.24 {
            if let Some([px, py]) = self.last_pat_norm {
                let dx = (rx - px) * char_w;
                let dy = (ry - py) * char_h;
                let d = dx.hypot(dy);
                if d > 1.5 && d < 60.0 {
                    self.hover_pat_accum += d;
                    if self.hover_pat_accum > 72.0 {
                        self.hover_pat_accum = 0.0;
                        self.trigger_headpat(p);
                    }
                }
            }
            self.last_pat_norm = Some([rx, ry]);
        } else {
            self.last_pat_norm = None;
            self.hover_pat_accum = 0.0;
        }
    }

    pub fn begin_drag(&mut self) {
        self.enter_state(MascotState::Dragging, self.now());
        self.shake_energy = 0.0;
        self.prev_drag_sign = 0;
        self.last_interaction = self.now();
    }

    pub fn finish_drag(&mut self, p: &MascotPhrases) {
        let now = self.now();
        self.stirred = now;
        if self.shake_energy >= 2.8 {
            self.manual_expr = None;
            self.enter_state(MascotState::Dizzy { until: now + Duration::from_secs_f32(3.4) }, now);
            self.say(p.say_dizzy, 3.2);
        } else {
            self.enter_state(MascotState::Idle, now);
        }
        self.shake_energy = 0.0;
        self.prev_drag_sign = 0;
        self.drag_vel = [0.0, 0.0];
        self.springs.hop_y.vel = 1.35;
        self.springs.knee_bend.vel += 6.8;
        self.springs.chest_y.vel -= 0.75;
        self.springs.ahoge.vel += 12.0;
        self.last_interaction = now;
    }

    /// Advance animation state, autonomous idle actions, particles, and deform all 43 layers.
    /// Returns the recommended repaint interval (`16ms` smooth 60fps awake / `24ms` sleepy).
    pub fn tick(
        &mut self,
        input: MascotInput,
        cursor_gaze: Option<(f32, f32)>,
        hovered: bool,
        dragging: bool,
        p: &MascotPhrases,
    ) -> Duration {
        let now = self.now();
        let dt = (now - self.last_frame).as_secs_f32().clamp(0.001, 0.05);
        self.last_frame = now;
        let sim = (now - self.start).as_secs_f32();

        if !self.greeted {
            self.greeted = true;
            self.show_text(p.say_hello, 3.0);
        }

        if dragging {
            self.shake_energy *= (-dt * 1.6).exp();
            if self.drag_vel[0].abs() > 160.0 {
                let s = if self.drag_vel[0] > 0.0 { 1 } else { -1 };
                if self.prev_drag_sign != 0 && s != self.prev_drag_sign {
                    self.shake_energy = (self.shake_energy + 1.0).min(6.0);
                    if self.shake_energy >= 3.0 {
                        self.say(p.say_dizzy, 2.8);
                    }
                }
                self.prev_drag_sign = s;
            }
        } else {
            self.shake_energy *= (-dt * 2.8).exp();
        }

        if input.running && !self.was_running {
            if !matches!(self.state, MascotState::CodingFocus { .. } | MascotState::Curious { .. } | MascotState::Apologetic { .. }) {
                self.enter_state(MascotState::Thinking, now);
                if self.bubble.is_none() {
                    self.show_text(p.say_think, 2.8);
                }
            }
            self.last_interaction = now;
        } else if !input.running && self.was_running && matches!(self.state, MascotState::Thinking) {
            self.enter_state(MascotState::Idle, now);
        }
        self.was_running = input.running;

        if input.typing || input.listening || input.speaking {
            self.last_interaction = now;
            if matches!(self.state, MascotState::Sleepy) {
                self.enter_state(MascotState::Idle, now);
            }
        }
        // A feeling lasts as long as she talks about it, then her face relaxes.
        if self.mood != Mood::Calm && (input.speaking || input.streaming) {
            self.mood_until = self.mood_until.max(now + Duration::from_secs_f32(1.6));
        }
        self.next_feeling(now);
        if now >= self.mood_until {
            self.mood = Mood::Calm;
        }
        if now.duration_since(self.last_stream_at) > Duration::from_millis(240) {
            self.stream_energy = lerp(self.stream_energy, 0.0, 1.0 - (-dt * 12.0).exp());
        }

        match &self.state {
            MascotState::Greeting { until }
            | MascotState::Headpat { until }
            | MascotState::Wave { until }
            | MascotState::Dance { until }
            | MascotState::Cheer { until }
            | MascotState::Poke { until }
            | MascotState::TailFluff { until }
            | MascotState::CodingFocus { until }
            | MascotState::Curious { until }
            | MascotState::Apologetic { until }
            | MascotState::Dizzy { until } => {
                if now >= *until {
                    let next = if input.running { MascotState::Thinking } else { MascotState::Idle };
                    self.enter_state(next, now);
                }
            }
            MascotState::Thinking => {
                if !input.running {
                    self.enter_state(MascotState::Idle, now);
                }
            }
            MascotState::Idle => {
                if !input.running && now.duration_since(self.last_interaction) > SLEEP_AFTER {
                    self.enter_state(MascotState::Sleepy, now);
                    self.show_text(p.say_nap, 3.0);
                } else if !input.running && !input.streaming && !input.speaking && !input.listening && self.manual_expr.is_none() && self.asked.is_none() && !dragging {
                    self.idle_act_countdown -= dt;
                    if self.idle_act_countdown <= 0.0 {
                        // Now and then, something small that fits the mood she was left in.
                        self.idle_act_countdown = 13.0 + (sim * 3.7).sin().abs() * 15.0;
                        let mood = if now < self.afterglow.1 { self.afterglow.0 } else { Mood::Calm };
                        let acts = mood.idle_acts();
                        self.idle_act_idx = self.idle_act_idx.wrapping_add(1);
                        match acts[self.idle_act_idx as usize % acts.len()] {
                            IdleAct::LookAround => {
                                self.enter_state(MascotState::Curious { until: now + Duration::from_secs_f32(2.6) }, now);
                                self.springs.ear_l.vel += 5.5;
                                self.springs.ear_r.vel -= 5.5;
                            }
                            IdleAct::Gesture(g, secs) => self.asked = Some((g, now + Duration::from_secs_f32(secs))),
                            IdleAct::Face(m, secs) => {
                                let glow = self.afterglow;
                                self.show_feeling(m, None, secs, now);
                                self.asked = None;
                                self.afterglow = glow;
                            }
                            IdleAct::Dance => self.dance_a_little(now),
                        }
                    }
                }
            }
            MascotState::Sleepy | MascotState::Dragging => {}
        }

        if let Some(b) = &self.bubble {
            if now >= b.until {
                self.bubble = None;
            }
        }
        if !dragging {
            let decay = (-dt * 14.0).exp();
            self.drag_vel[0] *= decay;
            self.drag_vel[1] *= decay;
        }

        // Particles advance
        if matches!(self.state, MascotState::Sleepy) && ((sim * 1.1).fract() < dt * 1.15) {
            self.spawn_particle(0.75, 0.18, ParticleKind::Zzz);
        } else if matches!(self.state, MascotState::Dance { .. }) && ((sim * 2.2).fract() < dt * 2.3) {
            self.spawn_particle(0.50, 0.12, ParticleKind::Note);
        } else if matches!(self.state, MascotState::Cheer { .. }) && ((sim * 2.6).fract() < dt * 2.7) {
            self.spawn_particle(0.50, 0.14, ParticleKind::Sparkle);
        }
        self.particles.retain(|pt| now.duration_since(pt.born).as_secs_f32() < pt.life);
        for pt in &mut self.particles {
            pt.norm_x += pt.vel_x * dt;
            pt.norm_y += pt.vel_y * dt;
            pt.vel_x += (sim * 3.0 + pt.size).sin() * 0.03 * dt;
        }

        self.step_rig(dt, sim, &input, cursor_gaze, hovered);

        // egui takes one 60 Hz frame off this: 16 ms is "with every refresh of the
        // screen", the only pace that stays even for what moves fast. Asleep, or
        // standing there and breathing, she hardly moves, and may do so for
        // hours: every second refresh, about 30 pictures a second.
        let looking = cursor_gaze.is_some() && self.cursor_still_secs < 0.4;
        if !dragging && self.is_still(&input, hovered || looking) { STILL } else { MOVING }
    }

    /// Nothing about her moves but her breath, her hair and her tails. `watched`:
    /// the mouse is over her or moves, and her eyes follow it (not in her sleep).
    fn is_still(&self, input: &MascotInput, watched: bool) -> bool {
        if !self.particles.is_empty() {
            return false;
        }
        match self.state {
            MascotState::Sleepy => true,
            MascotState::Idle => {
                let busy = watched || input.speaking || input.listening || input.streaming || self.asked.is_some() || self.stream_energy > 0.02;
                // (An arm needs a moment to come to rest, and so does what trails
                // behind it; a blink is short.)
                !busy && self.act == Act::Gesture(Gesture::Rest) && self.act_t > 1.5 && self.last_frame.saturating_duration_since(self.stirred).as_secs_f32() > 1.5 && self.blink_phase == 0.0
            }
            _ => false,
        }
    }

    fn layer_mut(&mut self, id: &str) -> Option<&mut LayerGeometry> {
        let idx = *self.id_to_idx.get(id)?;
        self.geometries.get_mut(idx)
    }

    fn step_rig(
        &mut self,
        dt: f32,
        sim: f32,
        input: &MascotInput,
        cursor_gaze: Option<(f32, f32)>,
        hovered: bool,
    ) {
        let now = self.now();
        if self.asked.is_some_and(|(_, until)| now >= until) {
            self.asked = None;
        }
        let st_s = (now.saturating_duration_since(self.state_started)).as_secs_f32();
        let mood_expr = (self.mood != Mood::Calm).then(|| self.mood.face());
        let auto_expr = match &self.state {
            MascotState::Greeting { .. } | MascotState::Wave { .. } => {
                if st_s < 0.14 { Expression::Happy } else { Expression::Wink }
            }
            MascotState::Headpat { .. } => Expression::Love,
            MascotState::Sleepy => Expression::Sleepy,
            MascotState::Cheer { .. } => {
                if st_s < 0.16 { Expression::Happy } else { Expression::Excited }
            }
            MascotState::TailFluff { .. } => Expression::Surprised,
            MascotState::CodingFocus { .. } | MascotState::Thinking => mood_expr.unwrap_or(Expression::Thinking),
            MascotState::Curious { .. } => Expression::Happy,
            MascotState::Apologetic { .. } => mood_expr.unwrap_or(Expression::Teary),
            MascotState::Dizzy { .. } => Expression::Dizzy,
            MascotState::Dragging => {
                if self.shake_energy >= 2.8 {
                    Expression::Dizzy
                } else {
                    Expression::Surprised
                }
            }
            MascotState::Dance { .. } => {
                // A face per figure: bright, a wink at the pointing, eyes shut in
                // the sway, hearts at the end.
                match self.dance_from + self.act_t / gesture::BEAT {
                    b if b < 4.0 => Expression::Excited,
                    b if b < 8.0 => Expression::Wink,
                    b if b < 12.0 => Expression::Happy,
                    b if b < 13.5 => Expression::Excited,
                    _ => Expression::Love,
                }
            }
            MascotState::Poke { .. } => Expression::Blush,
            MascotState::Idle => mood_expr.unwrap_or(match self.asked.map(|(g, _)| g) {
                Some(Gesture::Heart) => Expression::Love,
                Some(Gesture::Think) => Expression::Thinking,
                Some(Gesture::Shy) => Expression::Blush,
                Some(Gesture::Cheer) => Expression::Excited,
                Some(Gesture::Point | Gesture::Wave) => Expression::Happy,
                _ => Expression::Normal,
            }),
        };
        let eff_expr = self.manual_expr.unwrap_or(auto_expr);
        if eff_expr != self.prev_eff_expr {
            self.prev_eff_expr = eff_expr;
            if !matches!(eff_expr, Expression::Sleepy | Expression::Happy | Expression::Wink | Expression::Dizzy)
                && self.blink_phase == 0.0
            {
                // Natural Live2D blink-before-transition + subtle head weight kick
                self.blink_phase = 0.001;
                self.springs.lash_wiggle.vel += 2.6;
            }
            self.springs.head_y.vel -= 15.0;
            self.springs.ahoge.vel += 8.5;
        }

        let mut target = RigParams::for_expr(eff_expr);
        if matches!(self.state, MascotState::Headpat { .. }) {
            target.blush = 0.96;
            target.head_z = (sim * 3.8).sin() * 7.8;
            target.head_y = -3.2 + (sim * 7.6).sin().abs() * 1.4;
            target.eye_heart = 0.0;
            target.eye_happy = 1.0;
            target.eye_l = 0.0;
            target.eye_r = 0.0;
            target.mouth_cat = 1.0;
        } else if matches!(self.state, MascotState::TailFluff { .. }) {
            target.blush = 0.92;
            target.mouth = 0.90;
            target.mouth_surp = 0.85;
        }

        // Rich multi-harmonic organic idle life: breathing + gentle figure-8 head/torso weight shift
        let idle_hx = (sim * 0.64).sin() * 2.4 + (sim * 0.27).sin() * 1.2;
        let idle_hy = (sim * 0.48 + 1.1).sin() * 1.6 + (sim * 1.08).cos() * 0.65;
        let idle_hz = (sim * 0.54 + 0.5).sin() * 2.1 + (sim * 0.23).cos() * 0.9;
        let breath_rate = if matches!(self.state, MascotState::Sleepy) { 1.32 } else { 2.02 };
        let breath_sin = (sim * breath_rate).sin();
        self.params.breath = 0.5 + 0.5 * breath_sin;

        let mut m_hx = 0.0;
        let mut m_hy = breath_sin * 0.85;
        let mut m_hz = 0.0;
        let mut m_mouth = 0.0;
        let mut m_body_x = (sim * 0.44).sin() * 3.2;
        let mut m_body_z = (sim * 0.64 - 0.5).sin() * 3.2;
        let mut target_hip_x = (sim * 0.44 - 0.8).sin() * 0.38;
        let mut target_knee = (0.04 + 0.04 * (sim * 1.02).sin()).max(0.0);
        let mut tail_boost = if hovered { 0.50 } else { 0.0 };

        // The hanging arms: a little inward, breathing with the torso.
        let arm_breath = (sim * breath_rate - 0.55).sin();
        let mut target_arm_l = 0.21 + arm_breath * 0.045 + (sim * 0.88).sin() * 0.03;
        let mut target_elbow_l = 0.17 + arm_breath * 0.065;
        let mut target_arm_r = -0.21 - arm_breath * 0.045 - (sim * 0.88 + 0.4).sin() * 0.03;
        let mut target_elbow_r = -0.17 - arm_breath * 0.065;
        let wrist_l_wave = (sim * 1.55 - 1.0).sin() * 0.05;
        let wrist_r_wave = -(sim * 1.55 - 0.3).sin() * 0.05;

        if hovered && matches!(self.state, MascotState::Idle) {
            m_hy += 1.8;
            target_knee += 0.05;
        }

        // All ears while the microphone records: perked ears, wide eyes, a curious head tilt.
        if input.listening && !input.speaking {
            target.ear_drop = target.ear_drop.max(0.62);
            target.pupil_scale = target.pupil_scale.max(1.05);
            m_hz += 6.5 + (sim * 1.3).sin() * 1.4;
            m_hy += 1.2;
        }

        // Dynamic phoneme width/height articulation when streaming replies
        let mut target_mouth_w = 1.0_f32;
        if input.speaking {
            // A spoken reply: the jaw follows the loudness of the audio playing.
            let lvl = clamp(input.speech_level, 0.0, 1.0);
            m_mouth = if lvl < 0.05 { 0.0 } else { clamp(0.12 + lvl * 1.0, 0.0, 1.0) };
            target_mouth_w = 0.84 + 0.20 * lvl + 0.06 * (sim * 9.3).sin();
            m_hy += (sim * 4.1).sin() * 2.0 * (0.4 + lvl);
            m_hz += (sim * 2.3).sin() * 2.8;
            m_hx += (sim * 1.7).sin() * 2.6;
        } else if input.streaming || self.stream_energy > 0.05 {
            let synth = ((sim * 11.4).sin() * 0.48 + (sim * 18.2).sin() * 0.34 + 0.34).max(0.0);
            let live_mod = (0.38 + 0.62 * self.stream_energy.max(if input.streaming { 0.68 } else { 0.0 })) * synth;
            m_mouth = clamp(live_mod, 0.0, 1.0);
            target_mouth_w = 0.82 + 0.26 * (0.5 + 0.5 * (sim * 8.1).cos());
            m_hy += (sim * 4.6).sin() * 3.8;
            m_hz += (sim * 2.6).sin() * 3.8;
            m_hx += (sim * 1.9).sin() * 3.5;
        }

        // The hands that go with talking are drawn gestures (`gesture::talking`).

        // What each state adds to the head, the knees and the tail; arms, hips
        // and feet come from the gesture (`crate::gesture`).
        match &self.state {
            MascotState::Greeting { .. } | MascotState::Wave { .. } => {
                m_mouth = m_mouth.max(0.88 * smoothstep(0.12, 0.30, st_s) * (1.0 - smoothstep(2.2, 2.5, st_s)));
            }
            MascotState::Dance { .. } => {
                tail_boost = 0.95;
                // Singing along.
                let b = self.dance_from + self.act_t / gesture::BEAT;
                if b < 8.0 || (12.0..13.5).contains(&b) {
                    m_mouth = m_mouth.max(0.45 + 0.45 * (b * PI * 2.0).cos().abs());
                }
            }
            MascotState::Cheer { .. } => {
                tail_boost = 1.0;
                m_mouth = m_mouth.max(0.95 * smoothstep(0.08, 0.2, st_s));
            }
            MascotState::TailFluff { .. } => {
                tail_boost = 1.55;
                m_hz -= (sim * 9.5).sin() * 3.0 * (1.0 - smoothstep(0.5, 1.3, st_s));
            }
            MascotState::CodingFocus { .. } => {
                m_hx += 4.2 + (sim * 1.4).sin() * 2.0;
                m_hy -= 1.8;
                m_hz -= 3.0 + (sim * 1.8).cos() * 1.5;
            }
            MascotState::Curious { .. } => {
                m_hz += 9.0 + (st_s * 2.2).sin() * 1.8;
                m_hy += 3.2;
            }
            MascotState::Apologetic { .. } => {
                m_hy -= 4.5;
                m_hz -= 5.5;
                target_knee = 0.16;
            }
            MascotState::Headpat { .. } => {
                target_knee = 0.14 + (sim * 3.8).sin().abs() * 0.08;
            }
            MascotState::Poke { .. } => {
                let recoil = 1.0 - smoothstep(0.35, 1.8, st_s);
                target_knee = 0.32 * recoil;
                target_hip_x = -0.65 * recoil;
                m_hz += 7.5 * recoil;
            }
            MascotState::Dizzy { .. } => {
                m_hz += (sim * 4.8).sin() * 10.5;
                m_body_z += (sim * 4.8).cos() * 5.2;
                target_hip_x = (sim * 4.8).sin() * 0.90;
                target_knee = 0.24 + (sim * 9.6).sin().abs() * 0.20;
                target_arm_l = 0.08 + (sim * 5.8).sin() * 0.22;
                target_elbow_l = 0.30 + (sim * 5.8 - 0.7).sin() * 0.30;
                target_arm_r = -0.08 + (sim * 5.8).sin() * 0.22;
                target_elbow_r = -0.30 + (sim * 5.8 - 0.7).sin() * 0.30;
                tail_boost = 0.65;
            }
            MascotState::Thinking => {
                m_hz -= 3.0;
                m_hx += 3.2;
            }
            MascotState::Dragging => {
                let (sw_z, sw_x, sw_hair, sw_arm) = drag_swing_offsets(self.drag_vel[0], self.drag_vel[1]);
                target_arm_l = -0.22 - (sim * 8.6).sin() * 0.16 + sw_arm;
                target_elbow_l = -0.32 - (sim * 8.6 - 0.6).sin() * 0.22 + sw_arm * 1.2;
                target_arm_r = 0.22 + (sim * 8.6).sin() * 0.16 + sw_arm;
                target_elbow_r = 0.32 + (sim * 8.6 - 0.6).sin() * 0.22 + sw_arm * 1.2;
                target_knee = -0.14;
                target_hip_x = clamp(-self.drag_vel[0] * 0.0012, -0.9, 0.9);
                m_body_z += (sim * 6.5).sin() * 5.2 + sw_z;
                m_body_x += sw_x;
                m_hz -= (sim * 6.5).sin() * 4.2 + sw_z * 0.68;
                self.springs.bangs_x.vel += sw_hair * dt * 18.0;
                self.springs.back_hair.vel += sw_hair * dt * 22.0;
                self.springs.tail_base.vel += sw_hair * dt * 26.0;
                tail_boost = 0.95;
            }
            MascotState::Sleepy => {
                m_hy -= 3.2;
                m_hz += (sim * 1.05).sin() * 3.2;
                target_knee = 0.10;
            }
            MascotState::Idle => {}
        }

        // What she is doing, as goals for the arms and a stance for the body.
        let act = self.wanted_act(eff_expr, input, st_s);
        if act == self.act {
            self.act_t += dt;
        } else {
            self.act = act;
            self.act_t = 0.0;
            // A breath before every change: the knees give a little.
            self.springs.knee_bend.vel += 1.9;
        }
        let mut moves = match act {
            Act::Gesture(Gesture::Rest) => Moves {
                arms: [
                    Goal::turned(Art::Rest, target_arm_l, target_arm_l + target_elbow_l, wrist_l_wave),
                    Goal::turned(Art::Rest, target_arm_r, target_arm_r + target_elbow_r, wrist_r_wave),
                ],
                stance: Stance::default(),
                crisp: false,
            },
            Act::Gesture(g) => gesture::gesture(g, self.act_t),
            Act::Talk => gesture::talking(self.act_t, if input.speaking { clamp(input.speech_level, 0.0, 1.0) } else { self.stream_energy * 0.6 }),
            Act::Dance => gesture::dance(self.dance_from + self.act_t / gesture::BEAT),
        };
        let stance_goal = moves.stance.to_array();
        let asleep = matches!(self.state, MascotState::Sleepy);
        let mut stance_now = [0.0; Stance::LEN];
        for (i, (sp, goal)) in self.stance.iter_mut().zip(stance_goal).enumerate() {
            let (omega, zeta) = match (i, moves.crisp) {
                (Stance::AIR, _) => (44.0, 1.0),
                (_, true) => (25.0, 0.82),
                _ => (11.5, 0.76),
            };
            stance_now[i] = sp.step(if asleep { goal * 0.35 } else { goal }, omega, zeta, dt);
        }
        let stance = Stance::from_array(stance_now);
        for (k, left) in [(0, true), (1, false)] {
            let mut goal = moves.arms[k];
            if self.bones_of(goal.art, left).is_none() {
                goal = Goal::turned(Art::Rest, if left { 0.21 } else { -0.21 }, if left { 0.38 } else { -0.38 }, 0.0);
                moves.arms[k] = goal;
            }
            if let Some(bones) = self.bones_of(goal.art, left) {
                let mut aim = self.arm_aim[k];
                self.arms[k].step(goal, &bones, &mut aim, dt);
                self.arm_aim[k] = aim;
            }
        }

        // Natural 4-phase human blink: crisp shut -> brief hold -> soft elastic open + occasional double blink
        if !matches!(eff_expr, Expression::Sleepy | Expression::Happy) {
            self.blink_countdown -= dt;
            if self.blink_countdown <= 0.0 && self.blink_phase == 0.0 {
                self.blink_phase = 0.001;
                self.springs.lash_wiggle.vel += 2.6;
            }
            if self.blink_phase > 0.0 {
                self.blink_phase += dt;
                let dur = 0.205;
                if self.blink_phase < 0.052 {
                    let t = self.blink_phase / 0.052;
                    self.blink_val = 1.0 - t * t;
                } else if self.blink_phase < 0.078 {
                    self.blink_val = 0.0;
                } else if self.blink_phase < dur {
                    let t = (self.blink_phase - 0.078) / (dur - 0.078);
                    // Smooth ease-out with slight soft 3% open overshoot
                    let s = 1.0 - (1.0 - t).powi(3);
                    self.blink_val = s + (t * PI).sin() * 0.035;
                } else {
                    self.blink_phase = 0.0;
                    self.blink_val = 1.0;
                    let pseudo = ((sim * 7.31).sin() * 0.5 + 0.5).clamp(0.0, 1.0);
                    if !self.double_blink_queued && pseudo > 0.80 {
                        self.double_blink_queued = true;
                        self.blink_countdown = 0.14;
                    } else {
                        self.double_blink_queued = false;
                        self.blink_countdown = 2.0 + pseudo * 2.8;
                    }
                }
            } else {
                self.blink_val = 1.0;
            }
        } else {
            self.blink_val = 1.0;
            self.blink_phase = 0.0;
        }

        // Autonomous saccadic fixation glances when cursor stays still
        let (ptr_hx, ptr_hy, ptr_hz, ptr_gx, ptr_gy, ptr_bx) = if let Some((cx, cy)) = cursor_gaze {
            let moved = (cx - self.last_cursor_gaze[0]).hypot(cy - self.last_cursor_gaze[1]);
            self.last_cursor_gaze = [cx, cy];
            if moved > 0.012 {
                self.cursor_still_secs = 0.0;
            } else {
                self.cursor_still_secs += dt;
            }
            if !matches!(self.state, MascotState::Sleepy | MascotState::Headpat { .. }) {
                let focus_scale = if hovered { 0.90 } else if input.typing { 0.58 } else { 0.78 };
                let sacc_blend = if hovered || self.cursor_still_secs < 1.1 {
                    0.0
                } else {
                    smoothstep(1.1, 2.2, self.cursor_still_secs)
                };
                self.saccade_countdown -= dt;
                if self.saccade_countdown <= 0.0 {
                    self.saccade_countdown = 1.3 + ((sim * 4.13).cos().abs()) * 1.6;
                    let pick = ((sim * 11.7).sin() * 3.5).abs() as u32 % 5;
                    self.saccade_target = match pick {
                        0 => [0.28, 0.14],
                        1 => [-0.26, 0.10],
                        2 => [0.06, 0.22],
                        3 => [-0.14, -0.06],
                        _ => [0.0, 0.0],
                    };
                }
                (
                    cx * 16.5 * focus_scale + self.saccade_target[0] * 6.0 * sacc_blend,
                    cy * 12.0 * focus_scale + self.saccade_target[1] * 4.5 * sacc_blend,
                    -cx * 5.2 * focus_scale,
                    clamp(cx * 0.78 + self.saccade_target[0] * 0.45 * sacc_blend, -0.82, 0.82),
                    clamp(cy * 0.74 + self.saccade_target[1] * 0.40 * sacc_blend, -0.78, 0.78),
                    cx * 4.4 * focus_scale,
                )
            } else {
                (0.0, 0.0, 0.0, 0.0, 0.0, 0.0)
            }
        } else {
            self.saccade_countdown -= dt;
            if self.saccade_countdown <= 0.0 {
                self.saccade_countdown = 1.4 + ((sim * 4.13).cos().abs()) * 1.6;
                let pick = ((sim * 11.7).sin() * 3.5).abs() as u32 % 4;
                self.saccade_target = match pick {
                    0 => [0.26, 0.10],
                    1 => [-0.24, 0.08],
                    2 => [0.08, -0.05],
                    _ => [0.0, 0.0],
                };
            }
            (
                self.saccade_target[0] * 5.0,
                self.saccade_target[1] * 3.5,
                -self.saccade_target[0] * 2.0,
                self.saccade_target[0] * 0.45,
                self.saccade_target[1] * 0.40,
                self.saccade_target[0] * 1.6,
            )
        };

        let think_gx = if eff_expr == Expression::Thinking { (sim * 1.4).sin() * 0.22 } else { 0.0 };
        let think_gy = if eff_expr == Expression::Thinking { (sim * 0.9).cos() * 0.16 } else { 0.0 };
        let think_ahoge = if eff_expr == Expression::Thinking { (sim * 9.0).sin() * 0.24 } else { 0.0 };

        let dst_hx = clamp(target.head_x + ptr_hx + idle_hx + m_hx + stance.head[0], -24.0, 24.0);
        let dst_hy = clamp(target.head_y + ptr_hy + idle_hy + m_hy + stance.head[1], -19.0, 19.0);
        let dst_hz = clamp(target.head_z + ptr_hz + idle_hz + m_hz + stance.head[2], -20.0, 20.0);
        let dst_gx = clamp(target.gaze_x + ptr_gx + think_gx, -0.88, 0.88);
        let dst_gy = clamp(target.gaze_y + ptr_gy + think_gy, -0.82, 0.82);
        let dst_bx = clamp(target.body_x + ptr_bx + m_body_x + dst_hx * 0.16, -13.0, 13.0);
        let dst_bz = clamp(target.body_z + m_body_z + dst_hz * 0.22, -12.0, 12.0);

        // 2nd-order spring kinematics: eye darts lead, head turns follow with organic weight, torso follows!
        self.params.gaze_x = self.springs.gaze_x.step(dst_gx, dt, 0.0);
        self.params.gaze_y = self.springs.gaze_y.step(dst_gy, dt, 0.0);
        self.params.head_x = self.springs.head_x.step(dst_hx, dt, 0.0);
        self.params.head_y = self.springs.head_y.step(dst_hy, dt, 0.0);
        self.params.head_z = self.springs.head_z.step(dst_hz, dt, 0.0);
        self.params.body_x = self.springs.body_x.step(dst_bx, dt, 0.0);
        self.params.body_z = self.springs.body_z.step(dst_bz, dt, 0.0);

        let rate = 1.0 - (-dt * 10.5).exp();
        self.params.brow = lerp(self.params.brow, target.brow, rate);
        self.params.brow_ang = lerp(self.params.brow_ang, target.brow_ang, rate);
        self.params.brow_arch = lerp(self.params.brow_arch, target.brow_arch, rate);
        self.params.brow_asym = lerp(self.params.brow_asym, target.brow_asym, rate);
        self.params.blush = lerp(self.params.blush, target.blush, rate);
        self.params.starry = lerp(self.params.starry, target.starry, rate * 1.2);
        self.params.mouth = lerp(self.params.mouth, target.mouth.max(m_mouth), 1.0 - (-dt * 20.0).exp());
        self.mouth_width_mod = lerp(self.mouth_width_mod, target_mouth_w, 1.0 - (-dt * 16.0).exp());
        self.params.mouth_pout = lerp(self.params.mouth_pout, target.mouth_pout, rate * 1.4);
        self.params.mouth_surp = lerp(self.params.mouth_surp, target.mouth_surp, rate * 1.4);
        self.params.mouth_cat = lerp(self.params.mouth_cat, target.mouth_cat, rate * 1.4);
        self.params.mouth_smug = lerp(self.params.mouth_smug, target.mouth_smug, rate * 1.4);
        self.params.mouth_frown = lerp(self.params.mouth_frown, target.mouth_frown, rate * 1.4);
        self.params.eye_happy = lerp(self.params.eye_happy, target.eye_happy, rate * 1.6);
        self.params.eye_heart = lerp(self.params.eye_heart, target.eye_heart, rate * 1.5);
        self.params.eye_dizzy = lerp(self.params.eye_dizzy, target.eye_dizzy, rate * 1.6);
        self.params.tears = lerp(self.params.tears, target.tears, rate * 1.3);
        self.params.anger_mark = lerp(self.params.anger_mark, target.anger_mark, rate * 1.6);
        self.params.ear_drop = lerp(self.params.ear_drop, target.ear_drop, rate);
        self.params.pupil_scale = lerp(self.params.pupil_scale, target.pupil_scale, rate);

        let eye_rate = 1.0 - (-dt * if self.blink_phase > 0.0 { 48.0 } else { 20.0 }).exp();
        let inhale_eye = (breath_sin * 0.016).max(-0.012);
        self.params.eye_l = lerp(self.params.eye_l, (target.eye_l + inhale_eye) * self.blink_val, eye_rate);
        let right_blink = if eff_expr == Expression::Wink { 1.0 } else { self.blink_val };
        self.params.eye_r = lerp(self.params.eye_r, (target.eye_r + inhale_eye) * right_blink, eye_rate);

        // Another shape of eyes takes over only while they are shut, so two
        // shapes are never seen at once; only the smiling eyes, drawn shut
        // already, change straight away.
        let want_eyes = if target.eye_dizzy > 0.5 {
            EyeShow::Dizzy
        } else if target.eye_happy > 0.5 {
            EyeShow::Happy
        } else if target.eye_heart > 0.5 {
            EyeShow::Heart
        } else {
            EyeShow::Open
        };
        if want_eyes == self.eyes {
            self.eye_shut = (self.eye_shut - dt / 0.10).max(0.0);
        } else if self.eyes == EyeShow::Happy || self.eye_shut >= 1.0 {
            self.eyes = want_eyes;
            self.eye_shut = 1.0;
        } else {
            self.eye_shut = (self.eye_shut + dt / 0.06).min(1.0);
        }
        let lids = 1.0 - smoothstep(0.0, 1.0, self.eye_shut);
        self.eye_now = [self.params.eye_l * lids, self.params.eye_r * lids];

        // One mouth at a time; a new one springs open from a small one.
        let p = &self.params;
        let open_from = if matches!(self.mouth, MouthShow::Open | MouthShow::Surprised) { 0.09 } else { 0.17 };
        let want_mouth = if p.mouth > open_from {
            if p.mouth_surp > 0.45 { MouthShow::Surprised } else { MouthShow::Open }
        } else {
            [(p.mouth_pout, MouthShow::Pout), (p.mouth_cat, MouthShow::Cat), (p.mouth_smug, MouthShow::Smug), (p.mouth_frown, MouthShow::Frown)]
                .into_iter()
                .filter(|(v, _)| *v > 0.45)
                .max_by(|a, b| a.0.total_cmp(&b.0))
                .map_or(MouthShow::Closed, |(_, m)| m)
        };
        if want_mouth != self.mouth {
            let words = matches!((self.mouth, want_mouth), (MouthShow::Open, MouthShow::Closed) | (MouthShow::Closed, MouthShow::Open));
            self.mouth = want_mouth;
            self.mouth_pop = Spring::at(if words { 0.86 } else { 0.55 });
        }
        self.mouth_pop.step(1.0, 34.0, 0.55, dt);

        let inv_dt = 1.0 / dt.max(0.005);
        let d_hx = (self.params.head_x - self.prev_head_x) * inv_dt;
        let d_hy = (self.params.head_y - self.prev_head_y) * inv_dt;
        let d_hz = (self.params.head_z - self.prev_head_z) * inv_dt;
        let d_bx = (self.params.body_x - self.prev_body_x) * inv_dt;
        let d_gx = (self.params.gaze_x - self.prev_gaze_x) * inv_dt;
        let d_gy = (self.params.gaze_y - self.prev_gaze_y) * inv_dt;
        self.prev_head_x = self.params.head_x;
        self.prev_head_y = self.params.head_y;
        self.prev_head_z = self.params.head_z;
        self.prev_body_x = self.params.body_x;
        self.prev_gaze_x = self.params.gaze_x;
        self.prev_gaze_y = self.params.gaze_y;

        let sway_idle = (sim * 1.9).sin() * 0.014;
        let [nvx, nvy] = self.neck_vel;
        let hop = self.springs.hop_y.step(0.0, dt, 0.0);
        let _hip_pos = self.springs.hip_x.step(target_hip_x, dt, 0.0);
        let _knee_pos = self.springs.knee_bend.step(target_knee, dt, -hop * 3.8);
        let skirt_sway = self.springs.skirt_sway.step(target_hip_x * 0.55 + (sim * 1.8).sin() * 0.04, dt, -d_bx * 0.032 - self.springs.hip_x.vel * 0.25 - nvx * 7.0);
        let chest_bounce = self.springs.chest_y.step(0.0, dt, -hop * 6.5 - self.springs.knee_bend.vel * 0.35 - nvy * 14.0);
        let brow_l_sp = self.springs.brow_l.step(self.params.brow + breath_sin * 0.05, dt, -d_hy * 0.014);
        let brow_r_sp = self.springs.brow_r.step(self.params.brow + breath_sin * 0.045, dt, -d_hy * 0.012);

        let bangs_sx = self.springs.bangs_x.step(sway_idle, dt, -d_hx * 0.016 - d_hz * 0.022 - nvx * 4.0);
        let bangs_sy = self.springs.bangs_y.step(0.0, dt, -d_hy * 0.012 - hop * 2.2 - nvy * 9.0);
        let side_l = self.springs.side_hair_l.step(sway_idle * 1.5, dt, -d_hx * 0.022 - d_hz * 0.034 - d_bx * 0.022 - nvx * 6.5);
        let side_r = self.springs.side_hair_r.step(-sway_idle * 1.4, dt, -d_hx * 0.020 - d_hz * 0.032 - d_bx * 0.022 - nvx * 6.5);
        let back_s = self.springs.back_hair.step((sim * 1.45).sin() * 0.022, dt, -d_hx * 0.026 - d_hz * 0.038 - d_bx * 0.032 - nvx * 8.0);
        let back_tip = self.springs.back_hair_tip.step(back_s * 1.50 + (sim * 2.3 + 0.8).sin() * 0.020, dt, 0.0);
        let ahoge_ang = self.springs.ahoge.step(think_ahoge + (sim * 2.4).sin() * 0.05, dt, -d_hz * 0.060 - d_hx * 0.036 - hop * 9.0 - nvx * 13.0);
        let ear_flick_l = if (sim * 0.62).sin() > 0.94 { (sim * 24.0).sin() * 0.11 } else { 0.0 };
        let ear_flick_r = if hovered && ((sim * 0.85).sin() > 0.90) { (sim * 22.0).sin() * 0.11 } else { 0.0 };
        let ear_l_sp = self.springs.ear_l.step(self.params.ear_drop * 0.28 + (sim * 1.75).sin() * 0.028 + ear_flick_l, dt, -d_hy * 0.014 - hop * 4.2 - nvy * 8.0);
        let ear_r_sp = self.springs.ear_r.step(self.params.ear_drop * 0.28 + (sim * 1.75 + 0.45).sin() * 0.028 - ear_flick_r, dt, -d_hy * 0.014 - hop * 4.2 - nvy * 8.0);

        let wag_freq = if tail_boost > 0.3 { 5.2 } else { 2.25 };
        let wag_amp = if tail_boost > 0.3 { 0.14 * (1.0 + tail_boost) } else { 0.125 };
        let tail_target = (sim * wag_freq).sin() * wag_amp;
        let tail_base_a = self.springs.tail_base.step(tail_target, dt, -d_bx * 0.028 - d_hz * 0.018 - nvx * 3.0);
        let tail_tip_a = self.springs.tail_tip.step(tail_base_a * 1.50 + (sim * wag_freq - 1.15).sin() * wag_amp * 0.90, dt, 0.0);

        let shoulder_lift_l = arm_breath * 0.004 + stance.shoulder[0];
        let shoulder_lift_r = arm_breath * 0.004 + stance.shoulder[1];

        let jelly_x = self.springs.eye_jelly_x.step(0.0, dt, (-d_gx * 0.022 - d_hx * 0.0025).clamp(-0.6, 0.6));
        let jelly_y = self.springs.eye_jelly_y.step(0.0, dt, (-d_gy * 0.022 - d_hy * 0.0025).clamp(-0.6, 0.6));
        let lash_wig = self.springs.lash_wiggle.step(0.0, dt, 0.0);

        let aspect = self.manifest.aspect;
        let a = self.manifest.anchors.clone();
        let neck_pivot = to_model(a.neck, aspect);
        let waist_pivot = to_model(a.waist, aspect);
        let shoulder_l = self.bones_of(Art::Rest, true).map_or_else(|| to_model(a.shoulder_l, aspect), |b| b.shoulder);
        let shoulder_r = self.bones_of(Art::Rest, false).map_or_else(|| to_model(a.shoulder_r, aspect), |b| b.shoulder);
        let body_bbox = self.manifest.layers.iter().find(|l| l.id == "body").map(|l| l.bbox).unwrap_or([0.22, 0.258, 0.78, 0.995]);
        let (body_0, body_1) = (to_model([body_bbox[0], body_bbox[1]], aspect), to_model([body_bbox[2], body_bbox[3]], aspect));
        let arms = self.arms;
        let bones_of = |art: Art, left: bool| self.bones.get(&(art, left)).copied();
        let drawn = [bones_of(arms[0].art, true), bones_of(arms[1].art, false)];
        let rest_drawn = [bones_of(Art::Rest, true), bones_of(Art::Rest, false)];
        let needs_upper = [true, false].map(|left| self.manifest.forearm_only.iter().any(|id| id == arms[if left { 0 } else { 1 }].art.layer(left)));
        let head_center = to_model(a.head_center, aspect);
        let eye_l_ctr = to_model(a.eye_l, aspect);
        let eye_r_ctr = to_model(a.eye_r, aspect);
        let brow_l_ctr = to_model(a.brow_l, aspect);
        let brow_r_ctr = to_model(a.brow_r, aspect);
        let mouth_ctr = to_model(a.mouth, aspect);
        let ear_l_pivot = to_model(a.ear_l, aspect);
        let ear_r_pivot = to_model(a.ear_r, aspect);
        let ahoge_pivot = to_model(a.ahoge, aspect);
        let tail_pivot = to_model(a.tail_root, aspect);
        let face_w = a.face_radius[0] * 2.0 * aspect;
        let face_h = a.face_radius[1] * 2.0;

        let ax = self.params.head_x * PI / 180.0;
        let ay = self.params.head_y * PI / 180.0;
        let az = self.params.head_z * PI / 180.0;
        let bx_rad = self.params.body_x * PI / 180.0;
        let bz_rad = self.params.body_z * PI / 180.0;

        let sin_x = ax.sin();
        let sin_y = ay.sin();
        let breath_shift = (self.params.breath - 0.5) * 0.018;
        let knee_pos = self.springs.knee_bend.pos + stance.knee;
        let body = BodyPose {
            waist: waist_pivot,
            neck_y: neck_pivot[1],
            shift: sin_x * 0.022 + bx_rad.sin() * 0.068,
            hip: self.springs.hip_x.pos * 0.032 + stance.hip * 0.036,
            bend: bz_rad * 0.78 + stance.chest.to_radians(),
            pelvis: stance.pelvis.to_radians(),
            lean: stance.lean.to_radians(),
            turn: stance.turn,
            breath: breath_shift * 0.65,
            knee: knee_pos,
            hop: self.springs.hop_y.pos * 0.095 + stance.air * 0.085,
            foot: stance.foot,
            toe: [stance.toe[0].to_radians(), stance.toe[1].to_radians()],
        };
        self.body = body;
        let eval_body = |x: f32, y: f32| body.torso(x, y);
        let live_neck = eval_body(neck_pivot[0], neck_pivot[1]);
        if self.neck_at != [0.0; 2] {
            let v = [0, 1].map(|c| clamp((live_neck[c] - self.neck_at[c]) * inv_dt, -1.5, 1.5));
            let k = 1.0 - (-dt * 30.0).exp();
            self.neck_vel = [lerp(self.neck_vel[0], v[0], k), lerp(self.neck_vel[1], v[1], k)];
        }
        self.neck_at = live_neck;
        // The head goes along with a leaning body, only partly.
        let az = az + body.lean + body.bend * 0.35;
        self.head_roll = az;

        let transform_head = |x: f32, y: f32, z_depth: f32| -> [f32; 2] {
            let mut lx = x - neck_pivot[0];
            let mut ly = y - neck_pivot[1];
            lx += sin_x * (0.068 * z_depth);
            ly += sin_y * (0.050 * z_depth) + breath_shift * 0.36;
            let (s, c) = az.sin_cos();
            [live_neck[0] + lx * c - ly * s, live_neck[1] + lx * s + ly * c]
        };

        let face_surface_offset = |bx: f32, by: f32| -> [f32; 2] {
            let nu = clamp((bx - head_center[0]) / (face_w * 0.52), -1.2, 1.2);
            let nv = clamp((by - head_center[1]) / (face_h * 0.52), -1.2, 1.2);
            let cos_u = (clamp(nu, -1.0, 1.0) * PI * 0.5).cos();
            let cos_v = (clamp(nv, -1.0, 1.0) * PI * 0.5).cos();
            let depth = cos_u * cos_v;
            let dx = sin_x * (0.048 * depth + 0.011);
            let dy = sin_y * (0.020 * depth + 0.004) - sin_x.abs() * 0.0035 * (1.0 - cos_u);
            let far_compress = 1.0 - 0.065 * sin_x * nu;
            [head_center[0] + (bx - head_center[0]) * far_compress + dx, by + dy]
        };

        // Facial muscle coupling: smile lifts cheeks & slightly squishes lower lids; mouth drop pulls chin
        let smile_squish = (1.0 - self.params.mouth_frown) * clamp(self.params.mouth * 0.52 + self.params.eye_happy * 0.55 + self.params.eye_heart * 0.35 + self.params.blush * 0.22, 0.0, 1.0);
        let jaw_drop = self.params.mouth * 0.0055 + self.params.mouth_surp * 0.0038;
        let jump_flare = clamp(hop * 1.4 + knee_pos * 0.45 + stance.air * 0.55, -0.1, 1.2);
        let knee_flex_x = knee_pos * 0.012;

        if let Some(l) = self.layer_mut("fox_tails") {
            l.deform(|bx, by, _, _| {
                let dist = clamp((bx - tail_pivot[0]).hypot(by - tail_pivot[1]) / 0.92, 0.0, 1.38);
                let ang = tail_base_a * dist + tail_tip_a * dist * dist * 0.62;
                let [mut tx, ty] = rotate_around(bx, by, tail_pivot[0], tail_pivot[1], ang);
                tx -= sin_x * 0.022;
                eval_body(tx, ty)
            });
        }

        if let Some(l) = self.layer_mut("back_hair") {
            l.deform(|bx, by, _, lv| {
                let w1 = lv * lv;
                let w2 = w1 * lv;
                let wave = (lv * PI * 1.4 - sim * 2.0).sin() * 0.008 * lv;
                let x = bx + (back_s * w1 + (back_tip - back_s) * w2) * 0.40 + wave;
                let y = by + back_s.abs() * w1 * 0.038;
                let top_follow = clamp(1.0 - lv * 0.68, 0.18, 1.0);
                let [hx, hy] = transform_head(x, y, -1.08 * top_follow);
                let [btx, bty] = eval_body(x - sin_x * 0.036, y);
                [lerp(btx, hx, top_follow), lerp(bty, hy, top_follow)]
            });
        }

        // The torso, skirt and legs at any point; what is worn or sewn onto them
        // (a cape, the sleeves' shoulders) moves with the same function.
        let deform_body = |bx: f32, by: f32| -> [f32; 2] {
            let lu = (bx - body_0[0]) / (body_1[0] - body_0[0]);
            let lv = (by - body_0[1]) / (body_1[1] - body_0[1]);
            let chest_band = (-((lv - 0.17) / 0.14).powi(2)).exp();
            let shoulder_band = (-((lv - 0.07) / 0.06).powi(2)).exp();
            // The hem is near 0.5 of the picture's height; below it are legs, which
            // neither sway nor flutter with it.
            let skirt_w = smoothstep(0.26, 0.50, lv) * (1.0 - smoothstep(0.53, 0.60, lv));
            let hem_flutter = smoothstep(0.38, 0.48, lv) * (1.0 - smoothstep(0.52, 0.57, lv)) * (lu * PI * 3.0 + sim * 3.4).sin() * 0.0055;
            let knee_band = (-((lv - 0.63) / 0.09).powi(2)).exp();
            let shoulder_lift = if lu < 0.5 { shoulder_lift_l } else { shoulder_lift_r };

            let mut x = bx + (lu - 0.5) * (chest_band * breath_shift * 0.65 + skirt_w * jump_flare * 0.055);
            x += (lu - 0.5).signum() * knee_band * knee_flex_x;
            let mut y = by + chest_band * (breath_shift * 1.25 + chest_bounce * 0.020) + shoulder_band * (shoulder_lift * 0.75) + hem_flutter;
            x += sin_x * 0.014 * (1.0 - smoothstep(0.30, 0.65, lv));
            x += skirt_w * (back_s * 0.07 + skirt_sway * 0.088);
            y += skirt_w * skirt_sway.abs() * 0.016;

            let neck_blend = (1.0 - smoothstep(0.0, 0.11, lv)) * 0.58;
            let [bx_out, by_out] = body.whole(x, y, bx < 0.0);
            if neck_blend > 0.005 {
                let [hx_out, hy_out] = transform_head(x, y, 0.05);
                [lerp(bx_out, hx_out, neck_blend), lerp(by_out, hy_out, neck_blend)]
            } else {
                [bx_out, by_out]
            }
        };
        // How far the breathing chest carries each shoulder.
        let shoulder_carry = |sh: [f32; 2]| -> [f32; 2] {
            let (d, e) = (deform_body(sh[0], sh[1]), eval_body(sh[0], sh[1]));
            [d[0] - e[0], d[1] - e[1]]
        };
        let (carry_l, carry_r) = (shoulder_carry(shoulder_l), shoulder_carry(shoulder_r));

        // The arms: the drawing each one wears right now, laid over its live bones.
        let pair = matches!((arms[0].art, arms[1].art), (Art::Heart, Art::Heart) | (Art::Clasp, Art::Clasp) | (Art::Fold, Art::Chin));
        let together = if pair { arms[0].arrived().min(arms[1].arrived()) } else { 0.0 };
        let (wl, wr) = (arms[0].bones().wrist, arms[1].bones().wrist);
        let hands = [lerp(wl[0], wr[0], 0.5), lerp(wl[1], wr[1], 0.5) + 0.03];
        let mid = [lerp(carry_l[0], carry_r[0], 0.5), lerp(carry_l[1] + shoulder_lift_l, carry_r[1] + shoulder_lift_r, 0.5)];
        for (k, left) in [(0, true), (1, false)] {
            let arm = arms[k];
            let Some(at) = drawn[k] else { continue };
            let own = if left { [carry_l[0], carry_l[1] + shoulder_lift_l] } else { [carry_r[0], carry_r[1] + shoulder_lift_r] };
            let carry = [lerp(own[0], mid[0], together), lerp(own[1], mid[1], together)];
            let swell = if arm.art == Art::Heart { stance.swell * 0.085 * together } else { 0.0 };
            let follow = if arm.art == Art::Chin { 0.66 * arm.arrived() } else { 0.0 };
            let wrist = arm.bones().wrist;
            let place = |[x, y]: [f32; 2]| -> [f32; 2] {
                let near = |c: [f32; 2], r: f32| (-((x - c[0]).hypot(y - c[1]) / r).powi(2)).exp();
                let sc = 1.0 + swell * near(hands, 0.13);
                let (x, y) = (hands[0] + (x - hands[0]) * sc, hands[1] + (y - hands[1]) * sc);
                let [bx, by] = eval_body(x + carry[0], y + carry[1]);
                if follow > 0.0 {
                    let [hx, hy] = transform_head(x, y, 0.12);
                    let k = follow * near([wrist[0], wrist[1] + 0.05], 0.13);
                    [lerp(bx, hx, k), lerp(by, hy, k)]
                } else {
                    [bx, by]
                }
            };
            let skin = arm.skin(&at);
            if let Some(l) = self.layer_mut(arm.art.layer(left)) {
                let stiff = needs_upper[k];
                l.deform(|bx, by, _, _| place(if stiff { skin.apply_fore([bx, by]) } else { skin.apply([bx, by]) }));
            }
            if let (true, Some(rest)) = (needs_upper[k], rest_drawn[k]) {
                let skin = arm.skin(&rest);
                if let Some(l) = self.layer_mut(if left { "upper_left" } else { "upper_right" }) {
                    l.deform(|bx, by, _, _| place(skin.apply_upper([bx, by])));
                }
            }
        }

        if let Some(l) = self.layer_mut("body") {
            l.deform(|bx, by, _, _| deform_body(bx, by));
        }
        // A cape's side lifts with the arm under it.
        let flap = [0, 1].map(|k| clamp((arms[k].raised() - 0.36) * 0.92, 0.0, 1.0));
        if let Some(l) = self.layer_mut("over_arms") {
            l.deform(|bx, by, _, _| {
                let (sh, up, out) = if bx < 0.0 { (shoulder_l, flap[0], -1.0) } else { (shoulder_r, flap[1], 1.0) };
                let w = smoothstep(-0.03, 0.12, sh[1] - by) * smoothstep(0.07, 0.19, bx.abs());
                let [x, y] = if up * w > 0.0 { rotate_around(bx, by, sh[0], sh[1], out * up * w) } else { [bx, by] };
                deform_body(x, y)
            });
        }

        if let Some(l) = self.layer_mut("ear_left") {
            l.deform(|bx, by, _, _| {
                let dist = clamp((bx - ear_l_pivot[0]).hypot(by - ear_l_pivot[1]) / 0.22, 0.0, 1.3);
                let ang = -ear_l_sp * (0.55 + 0.75 * dist.powf(1.35));
                let [mut ex, ey] = rotate_around(bx, by, ear_l_pivot[0], ear_l_pivot[1], ang);
                ex = ear_l_pivot[0] + (ex - ear_l_pivot[0]) * (1.0 + sin_x * 0.24);
                transform_head(ex, ey, -0.26)
            });
        }
        if let Some(l) = self.layer_mut("ear_right") {
            l.deform(|bx, by, _, _| {
                let dist = clamp((bx - ear_r_pivot[0]).hypot(by - ear_r_pivot[1]) / 0.22, 0.0, 1.3);
                let ang = ear_r_sp * (0.55 + 0.75 * dist.powf(1.35));
                let [mut ex, ey] = rotate_around(bx, by, ear_r_pivot[0], ear_r_pivot[1], ang);
                ex = ear_r_pivot[0] + (ex - ear_r_pivot[0]) * (1.0 - sin_x * 0.24);
                transform_head(ex, ey, -0.26)
            });
        }

        if let Some(l) = self.layer_mut("maid_headdress") {
            l.deform(|bx, by, _, lv| {
                transform_head(bx + bangs_sx * 0.075 * (1.0 - lv), by + bangs_sy * 0.04, 0.22)
            });
        }

        // Things worn on the face side of the hair (a headset, a clip, ribbons).
        if let Some(l) = self.layer_mut("head_front") {
            l.deform(|bx, by, _, _| {
                let [fx, fy] = face_surface_offset(bx, by);
                transform_head(fx, fy, 0.36)
            });
        }

        let pout_val = self.params.mouth_pout;
        if let Some(l) = self.layer_mut("face_base") {
            l.deform(|bx, by, lu, lv| {
                let mut px = bx;
                let mut py = by;
                if pout_val > 0.01 {
                    let cheek_y = (-((lv - 0.72) / 0.16).powi(2)).exp();
                    px += (lu - 0.5) * 2.0 * cheek_y * pout_val * 0.007;
                }
                if smile_squish > 0.01 {
                    let smile_cheek = (-((lv - 0.65) / 0.14).powi(2)).exp();
                    px += (lu - 0.5) * smile_cheek * smile_squish * 0.0055;
                    py += smile_cheek * smile_squish * 0.0028;
                }
                if jaw_drop > 0.0005 {
                    let chin_w = smoothstep(0.68, 0.96, lv) * (1.0 - 0.5 * (lu - 0.5).abs());
                    py -= chin_w * jaw_drop;
                }
                let [fx, fy] = face_surface_offset(px, py);
                transform_head(fx, fy, 0.12)
            });
        }

        let gaze_x = self.params.gaze_x;
        let gaze_y = self.params.gaze_y;
        let pscale = self.params.pupil_scale;
        let [eye_l_v, eye_r_v] = self.eye_now;
        let eye_shut = self.eye_shut;
        let deform_eye = |core: &mut MascotCore, left: bool, center: [f32; 2], open_amt: f32, lash_drop: f32| {
            let side_sign = if left { -1.0_f32 } else { 1.0_f32 };
            let eye_scale_x = 1.0 - clamp(side_sign * sin_x, -0.5, 0.5) * 0.16;
            let squash_y = clamp(open_amt, 0.06, 1.12);
            let lower_lift = smile_squish * 0.0032;
            let lower_anchor_y = center[1] - 0.014 + lower_lift;
            let gaze_lid_shift = clamp(gaze_y, -1.0, 1.0) * 0.0024 * smoothstep(0.25, 0.90, squash_y);
            let close_frac = clamp((1.0 - squash_y) / 0.84, 0.0, 1.08);
            let widen_lift = (squash_y - 1.0).max(0.0) * 0.022;
            let upper_drop = close_frac * (lash_drop + 0.0045) - widen_lift - gaze_lid_shift;
            let sc_y = if squash_y <= 1.0 {
                lerp(0.08, 1.0, clamp((squash_y - 0.12) / 0.88, 0.0, 1.0))
            } else {
                squash_y
            };
            let prefix = if left { "eye_left" } else { "eye_right" };
            for suffix in ["sclera", "mask"] {
                if let Some(l) = core.layer_mut(&format!("{prefix}_{suffix}")) {
                    l.deform(|bx, by, _, lv| {
                        let ex = center[0] + (bx - center[0]) * eye_scale_x;
                        let ey = lower_anchor_y + (by - lower_anchor_y) * sc_y + gaze_lid_shift * (1.0 - lv) * 0.55;
                        let [fx, fy] = face_surface_offset(ex, ey);
                        transform_head(fx, fy, if suffix == "sclera" { 0.18 } else { 0.195 })
                    });
                }
            }
            let gx = gaze_x * 0.0088;
            let gy = gaze_y * 0.0040 + lower_lift * 0.35;
            if let Some(l) = core.layer_mut(&format!("{prefix}_iris")) {
                l.deform(|bx, by, _, _| {
                    let ex = center[0] + (bx - center[0]) * eye_scale_x * pscale + gx;
                    let mut ey = center[1] + (by - center[1]) * pscale + gy;
                    if squash_y < 0.95 {
                        ey -= (0.95 - squash_y) * 0.0035;
                    }
                    let [fx, fy] = face_surface_offset(ex, ey);
                    transform_head(fx, fy, 0.19)
                });
            }
            if let Some(l) = core.layer_mut(&format!("{prefix}_starry")) {
                l.deform(|bx, by, _, _| {
                    let ex = center[0] + (bx - center[0]) * eye_scale_x * pscale + gx + jelly_x * 0.0045;
                    let mut ey = center[1] + (by - center[1]) * pscale + gy + jelly_y * 0.0045;
                    if squash_y < 0.95 {
                        ey -= (0.95 - squash_y) * 0.0035;
                    }
                    let [fx, fy] = face_surface_offset(ex, ey);
                    transform_head(fx, fy, 0.192)
                });
            }
            if let Some(l) = core.layer_mut(&format!("{prefix}_lid")) {
                l.deform(|bx, by, _, _| {
                    let ex = center[0] + (bx - center[0]) * eye_scale_x;
                    let [fx, fy] = face_surface_offset(ex, by - upper_drop);
                    transform_head(fx, fy, 0.20)
                });
            }
            if let Some(l) = core.layer_mut(&format!("{prefix}_lash")) {
                l.deform(|bx, by, lu, _| {
                    let ex = center[0] + (bx - center[0]) * eye_scale_x;
                    let outer_u = if left { 1.0 - lu } else { lu };
                    let flatten = clamp(1.0 - squash_y, 0.0, 0.45) * (lu * PI).sin() * 0.003;
                    let wigg = outer_u * lash_wig * 0.0024;
                    let [fx, fy] = face_surface_offset(ex, by - upper_drop - flatten + wigg);
                    transform_head(fx, fy, 0.21)
                });
            }
            if let Some(l) = core.layer_mut(&format!("{prefix}_closed")) {
                let shut_settle = (1.0 - clamp(open_amt / 0.16, 0.0, 1.0)) * 0.0014;
                l.deform(|bx, by, _, _| {
                    let ex = center[0] + (bx - center[0]) * eye_scale_x;
                    let [fx, fy] = face_surface_offset(ex, by - shut_settle + lower_lift * 0.45);
                    transform_head(fx, fy, 0.21)
                });
            }
            if let Some(l) = core.layer_mut(&format!("{prefix}_happy")) {
                let squish_bounce = (sim * 4.5).sin() * 0.0012;
                l.deform(|bx, by, _, _| {
                    let ex = center[0] + (bx - center[0]) * eye_scale_x;
                    let [fx, fy] = face_surface_offset(ex, by + lower_lift * 0.6 + squish_bounce);
                    transform_head(fx, fy, 0.21)
                });
            }
            if let Some(l) = core.layer_mut(&format!("{prefix}_heart")) {
                let pulse = 1.0 + (sim * 6.4).sin() * 0.08;
                l.deform(|bx, by, _, _| {
                    let ex = center[0] + (bx - center[0]) * eye_scale_x * pscale * pulse + gx + jelly_x * 0.0035;
                    let ey = center[1] + (by - center[1]) * pscale * pulse + gy + jelly_y * 0.0035;
                    let [fx, fy] = face_surface_offset(ex, ey);
                    transform_head(fx, fy, 0.194)
                });
            }
            if let Some(l) = core.layer_mut(&format!("{prefix}_dizzy")) {
                let spin = sim * if left { 5.2 } else { -5.2 };
                let grow = 1.0 - 0.8 * eye_shut;
                l.deform(|bx, by, _, _| {
                    let [sx, sy] = rotate_around(bx, by, center[0], center[1], spin);
                    let ex = center[0] + (sx - center[0]) * eye_scale_x * grow;
                    let [fx, fy] = face_surface_offset(ex, center[1] + (sy - center[1]) * grow);
                    transform_head(fx, fy, 0.196)
                });
            }
        };

        deform_eye(self, true, eye_l_ctr, eye_l_v, a.eye_l_lash_drop);
        deform_eye(self, false, eye_r_ctr, eye_r_v, a.eye_r_lash_drop);

        let tear_bob = (sim * 4.2).sin().abs() * 0.0022;
        for id in ["tear_left", "tear_right"] {
            if let Some(l) = self.layer_mut(id) {
                l.deform(|bx, by, _, lv| {
                    let [fx, fy] = face_surface_offset(bx, by - tear_bob * lv);
                    transform_head(fx, fy, 0.205)
                });
            }
        }
        if let Some(l) = self.layer_mut("anger_mark") {
            let pop = 1.0 + (sim * 9.0).sin() * 0.09;
            let ctr = l.verts.iter().fold([0.0f32, 0.0f32], |acc, v| [acc[0] + v.bx, acc[1] + v.by]);
            let n = l.verts.len().max(1) as f32;
            let (ax_c, ay_c) = (ctr[0] / n, ctr[1] / n);
            l.deform(|bx, by, _, _| {
                let px = ax_c + (bx - ax_c) * pop;
                let py = ay_c + (by - ay_c) * pop;
                let [fx, fy] = face_surface_offset(px, py);
                transform_head(fx, fy, 0.44)
            });
        }

        let brow_ang = self.params.brow_ang;
        let brow_arch = self.params.brow_arch;
        let brow_asym = self.params.brow_asym;
        for (id, sign, b_ctr, my_eye, brow_p) in [
            ("brow_left", -1.0_f32, brow_l_ctr, eye_l_v, brow_l_sp),
            ("brow_right", 1.0_f32, brow_r_ctr, eye_r_v, brow_r_sp),
        ] {
            if let Some(l) = self.layer_mut(id) {
                let brow_scale_x = 1.0 - clamp(sign * sin_x, -0.5, 0.5) * 0.14;
                let asym_shift = brow_asym * if sign < 0.0 { -0.004 } else { 0.007 };
                let asym_tilt = brow_asym * if sign < 0.0 { -0.065 } else { 0.060 };
                let blink_follow = -(1.0 - clamp(my_eye, 0.0, 1.0)) * 0.0034;
                let wink_relax = if sign > 0.0 && eye_r_v < 0.3 && eye_l_v > 0.7 { -0.0028 } else { 0.0 };
                let y_off = brow_p * 0.011 + asym_shift + blink_follow + wink_relax;
                let ang = -sign * brow_ang * 0.17 + asym_tilt;
                let arch_amp = brow_arch * 0.0068 + brow_asym * if sign < 0.0 { -0.0018 } else { 0.0024 };

                l.deform(|bx, by, lu, _| {
                    let arch = (lu * PI).sin() * arch_amp;
                    let sx = b_ctr[0] + (bx - b_ctr[0]) * brow_scale_x;
                    let sy = by + y_off + arch;
                    let [px, py] = rotate_around(sx, sy, b_ctr[0], b_ctr[1] + y_off, ang);
                    let [fx, fy] = face_surface_offset(px, py);
                    transform_head(fx, fy, 0.235)
                });
            }
        }

        let smile_corner = clamp(smile_squish * 0.0018, 0.0, 0.0022);
        let pop = self.mouth_pop.pos;
        let popped = |x: f32, y: f32| [mouth_ctr[0] + (x - mouth_ctr[0]) * (1.0 + (1.0 - pop) * 0.22), mouth_ctr[1] + (y - mouth_ctr[1]) * pop];
        for id in ["mouth_closed", "mouth_pout", "mouth_cat", "mouth_smug", "mouth_frown"] {
            if let Some(l) = self.layer_mut(id) {
                l.deform(|bx, by, lu, _| {
                    let corner_lift = if id == "mouth_closed" || id == "mouth_cat" {
                        (lu - 0.5).abs() * 2.0 * smile_corner
                    } else {
                        0.0
                    };
                    let [px, py] = popped(bx, by + corner_lift);
                    let [fx, fy] = face_surface_offset(px, py);
                    transform_head(fx, fy, 0.225)
                });
            }
        }
        let mouth_p = self.params.mouth;
        let mw_mod = self.mouth_width_mod;
        if let Some(l) = self.layer_mut("mouth_open") {
            let m_scale_y = 0.28 + mouth_p * 0.80;
            let m_scale_x = (0.86 + mouth_p * 0.18) * mw_mod;
            l.deform(|bx, by, _, _| {
                let mx = mouth_ctr[0] + (bx - mouth_ctr[0]) * m_scale_x;
                let my = mouth_ctr[1] + (by - mouth_ctr[1]) * m_scale_y - mouth_p * 0.0022;
                let [mx, my] = popped(mx, my);
                let [fx, fy] = face_surface_offset(mx, my);
                transform_head(fx, fy, 0.235)
            });
        }
        if let Some(l) = self.layer_mut("mouth_surprised") {
            let s_scale = 0.72 + mouth_p * 0.32;
            l.deform(|bx, by, _, _| {
                let mx = mouth_ctr[0] + (bx - mouth_ctr[0]) * s_scale;
                let my = mouth_ctr[1] + (by - mouth_ctr[1]) * s_scale;
                let [mx, my] = popped(mx, my);
                let [fx, fy] = face_surface_offset(mx, my);
                transform_head(fx, fy, 0.235)
            });
        }

        if let Some(l) = self.layer_mut("front_hair") {
            l.deform(|bx, by, lu, lv| {
                let is_l = smoothstep(0.42, 0.12, lu);
                let is_r = smoothstep(0.58, 0.88, lu);
                let center_mask = clamp(1.0 - is_l - is_r, 0.0, 1.0);
                let w = lv * lv;
                let s_wave = (lv * PI * 1.35 - sim * 2.3).sin() * 0.0045 * lv;
                let dx = center_mask * (bangs_sx * 0.32 * w) + is_l * (side_l * 0.44 * w + s_wave) + is_r * (side_r * 0.44 * w - s_wave);
                let dy = bangs_sy * 0.15 * w + sin_y * 0.018 * (0.35 + 0.65 * center_mask);
                let z_depth = 0.44 * center_mask + 0.32 * (1.0 - center_mask);
                transform_head(bx + dx, by + dy, z_depth)
            });
        }

        if let Some(l) = self.layer_mut("ahoge") {
            l.deform(|bx, by, _, _| {
                let dist = clamp((bx - ahoge_pivot[0]).hypot(by - ahoge_pivot[1]) / 0.20, 0.0, 1.35);
                let ang = ahoge_ang * (0.52 + 0.74 * dist.powf(1.25));
                let [axp, ayp] = rotate_around(bx, by, ahoge_pivot[0], ahoge_pivot[1], ang);
                transform_head(axp, ayp, 0.28)
            });
        }
    }

    /// Back-to-front draw commands preserving exact blush layering behind hair/eyes.
    pub fn build_draw_list(&self, char_h: f32) -> DrawList {
        // Exactly one shape of eyes and one mouth: nothing is ever half there.
        let on = |b: bool| if b { 1.0 } else { 0.0 };
        let [eye_l, eye_r] = self.eye_now;
        let lidded = matches!(self.eyes, EyeShow::Open | EyeShow::Heart);
        let (l_open, r_open) = (lidded && eye_l > 0.15, lidded && eye_r > 0.15);
        let (eye_l_open_a, eye_r_open_a) = (on(l_open), on(r_open));
        let (eye_l_closed_a, eye_r_closed_a) = (on(lidded && !l_open), on(lidded && !r_open));
        let lid_l_a = eye_l_open_a * smoothstep(0.97, 0.86, eye_l);
        let lid_r_a = eye_r_open_a * smoothstep(0.97, 0.86, eye_r);
        let starry_l_a = eye_l_open_a * self.params.starry;
        let starry_r_a = eye_r_open_a * self.params.starry;
        let hearts = on(self.eyes == EyeShow::Heart);
        let (heart_l_a, heart_r_a) = (eye_l_open_a * hearts, eye_r_open_a * hearts);
        let happy_w = on(self.eyes == EyeShow::Happy);
        let dizzy_w = on(self.eyes == EyeShow::Dizzy);
        let mouth = |m: MouthShow| on(self.mouth == m);

        let mut cmds = Vec::with_capacity(44);
        let push = |cmds: &mut Vec<DrawCmd>, id: &str, alpha: f32, wire: bool| {
            if alpha <= 0.015 {
                return;
            }
            if let Some(&idx) = self.id_to_idx.get(id) {
                let a = (alpha.clamp(0.0, 1.0) * 255.0).round() as u8;
                cmds.push(DrawCmd { layer_idx: idx, tint: [255, 255, 255, a], offset_px: [0.0, 0.0], wire });
            }
        };

        // The arm layers at one place in the order: under the cape, over the
        // body, or over the head. Each arm is one drawing, never two.
        let arm_layers = |cmds: &mut Vec<DrawCmd>, at: &str| {
            // The hand that holds the thinking arm's elbow lies over it.
            let order = if self.arms[1].art == Art::Chin { [1, 0] } else { [0, 1] };
            for k in order {
                let left = k == 0;
                let id = self.arms[k].art.layer(left);
                if at == "cape" && self.manifest.forearm_only.iter().any(|x| x == id) {
                    push(cmds, if left { "upper_left" } else { "upper_right" }, 1.0, self.show_mesh);
                }
                if self.manifest.depth.get(id).map_or("body", String::as_str) == at {
                    push(cmds, id, 1.0, self.show_mesh);
                }
            }
        };
        push(&mut cmds, "fox_tails", 1.0, self.show_mesh);
        push(&mut cmds, "back_hair", 1.0, self.show_mesh);
        push(&mut cmds, "body", 1.0, self.show_mesh);
        arm_layers(&mut cmds, "cape");
        push(&mut cmds, "over_arms", 1.0, self.show_mesh);
        arm_layers(&mut cmds, "body");
        for id in ["ear_left", "ear_right", "maid_headdress", "face_base"] {
            push(&mut cmds, id, 1.0, self.show_mesh);
        }
        let blush_after = cmds.len();

        // Dynamic bangs cast shadow over forehead
        if let Some(&idx) = self.id_to_idx.get("front_hair") {
            let sx = self.params.head_x * 0.06;
            let sy = char_h * 0.003 - self.params.head_y * 0.03;
            cmds.push(DrawCmd { layer_idx: idx, tint: [64, 42, 86, 16], offset_px: [sx, sy], wire: false });
        }

        for (id, alpha, wire) in [
            ("eye_left_sclera", eye_l_open_a, false),
            ("eye_left_iris", eye_l_open_a, false),
            ("eye_left_starry", starry_l_a, false),
            ("eye_left_heart", heart_l_a, false),
            ("eye_left_mask", eye_l_open_a, false),
            ("eye_left_lid", lid_l_a, false),
            ("eye_left_lash", eye_l_open_a, false),
            ("eye_left_closed", eye_l_closed_a, false),
            ("eye_left_happy", happy_w, false),
            ("eye_left_dizzy", dizzy_w, false),
            ("tear_left", self.params.tears, false),
            ("eye_right_sclera", eye_r_open_a, false),
            ("eye_right_iris", eye_r_open_a, false),
            ("eye_right_starry", starry_r_a, false),
            ("eye_right_heart", heart_r_a, false),
            ("eye_right_mask", eye_r_open_a, false),
            ("eye_right_lid", lid_r_a, false),
            ("eye_right_lash", eye_r_open_a, false),
            ("eye_right_closed", eye_r_closed_a, false),
            ("eye_right_happy", happy_w, false),
            ("eye_right_dizzy", dizzy_w, false),
            ("tear_right", self.params.tears, false),
            ("mouth_closed", mouth(MouthShow::Closed), false),
            ("mouth_pout", mouth(MouthShow::Pout), false),
            ("mouth_cat", mouth(MouthShow::Cat), false),
            ("mouth_smug", mouth(MouthShow::Smug), false),
            ("mouth_frown", mouth(MouthShow::Frown), false),
            ("mouth_open", mouth(MouthShow::Open), false),
            ("mouth_surprised", mouth(MouthShow::Surprised), false),
            ("front_hair", 1.0, self.show_mesh),
            ("anger_mark", self.params.anger_mark, false),
            ("eye_left_lash", eye_l_open_a * 0.25, false),
            ("eye_right_lash", eye_r_open_a * 0.25, false),
            ("brow_left", 0.72, false),
            ("brow_right", 0.72, false),
            ("head_front", 1.0, self.show_mesh),
            ("ahoge", 1.0, self.show_mesh),
        ] {
            push(&mut cmds, id, alpha, wire);
        }
        arm_layers(&mut cmds, "head");

        let blushes = if self.params.blush > 0.03 {
            let a = &self.manifest.anchors;
            let aspect = self.manifest.aspect;
            let neck_pivot = to_model(a.neck, aspect);
            let ax = (self.params.head_x * PI / 180.0).sin();
            let ay = (self.params.head_y * PI / 180.0).sin();
            let az = self.head_roll;
            let breath_shift = (self.params.breath - 0.5) * 0.018;
            let [npx, npy] = self.body.torso(neck_pivot[0], neck_pivot[1]);
            let (s_az, c_az) = az.sin_cos();
            let smile_lift = (1.0 - self.params.mouth_frown) * clamp(self.params.mouth * 0.52 + self.params.eye_happy * 0.55 + self.params.blush * 0.22, 0.0, 1.0) * 0.0024;
            let mk = |pt: [f32; 2]| {
                let mut m = to_model(pt, aspect);
                m[0] += ax * 0.048;
                m[1] += ay * 0.032 + smile_lift;
                let lx = (m[0] - neck_pivot[0]) + ax * 0.009;
                let ly = (m[1] - neck_pivot[1]) + ay * 0.006 + breath_shift * 0.36;
                BlushDraw {
                    model_pt: [npx + lx * c_az - ly * s_az, npy + lx * s_az + ly * c_az],
                    rx_frac: a.blush_radius[0] * aspect,
                    ry_frac: a.blush_radius[1],
                    alpha_scales: [
                        (1.35, (self.params.blush * 0.16 * 255.0).clamp(0.0, 145.0) as u8),
                        (0.95, (self.params.blush * 0.28 * 255.0).clamp(0.0, 145.0) as u8),
                        (0.58, (self.params.blush * 0.36 * 255.0).clamp(0.0, 145.0) as u8),
                    ],
                }
            };
            Some([mk(a.blush_left), mk(a.blush_right)])
        } else {
            None
        };

        DrawList { cmds, blush_after, blushes }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shrinking_a_layer_keeps_edge_colours_and_drops_no_coverage() {
        // An orange square on a transparent field whose hidden pixels are black:
        // shrinking must not darken the orange at the edge (premultiplied filtering).
        let (w, h) = (64u32, 64u32);
        let mut src = vec![0u8; (w * h * 4) as usize];
        for y in 16..48 {
            for x in 16..48 {
                let i = ((y * w + x) * 4) as usize;
                src[i..i + 4].copy_from_slice(&[240, 140, 40, 255]);
            }
        }
        let out = resample_rgba(&src, w, h, 16, 16);
        assert_eq!(out.len(), 16 * 16 * 4);
        let edge = &out[((4 * 16 + 3) * 4) as usize..((4 * 16 + 3) * 4 + 4) as usize];
        assert!(edge[3] > 0 && edge[3] < 255, "the edge is partly covered: {edge:?}");
        assert!(edge[0] >= 230 && edge[1] >= 130, "no dark fringe at the edge: {edge:?}");
        let coverage: u32 = out.chunks_exact(4).map(|p| p[3] as u32).sum();
        assert!((coverage as f32 / 255.0 - 64.0).abs() < 3.0, "area is kept: {coverage}");
        assert_eq!(layer_texture_height([0.0, 0.2, 1.0, 0.7], 2000, 400.0), 300);
        assert_eq!(layer_texture_height([0.0, 0.0, 1.0, 1.0], 500, 4000.0), 500);
    }

    #[test]
    fn every_outfit_has_every_arm_with_its_joints() {
        for outfit in Outfit::ALL {
            let id = outfit.id();
            assert_eq!(Outfit::from_id(id), outfit);
            let mut round = outfit;
            for _ in 0..Outfit::ALL.len() {
                round = round.next();
            }
            assert_eq!(round, outfit, "the button goes through every outfit and comes back");
            let data = LoadedRigData::decode(outfit).unwrap_or_else(|| panic!("{id} must decode"));
            assert!(data.silhouette.bits.iter().filter(|&&b| b).count() > 800);
            for dl in &data.layers {
                let name = &dl.geometry.id;
                assert!(!dl.geometry.indices.is_empty() && dl.geometry.indices.len() % 3 == 0, "{id}/{name} has no mesh");
            }
            let has = |layer: &str| data.layers.iter().any(|l| l.geometry.id == layer);
            let core = MascotCore::from_decoded(LoadedRigData::decode(outfit).unwrap());
            let dance = (0..64).map(|i| gesture::dance(i as f32 * 0.25).arms);
            let talk = (0..80).map(|i| gesture::talking(i as f32 * 0.2, 0.5).arms);
            let poses = Gesture::POSES.into_iter().map(|g| gesture::gesture(g, 0.5).arms);
            for arms in dance.chain(talk).chain(poses) {
                for (goal, left) in arms.into_iter().zip([true, false]) {
                    let layer = goal.art.layer(left);
                    assert!(has(layer), "{id} lacks {layer}");
                    assert!(core.bones_of(goal.art, left).is_some(), "{id}: {layer} has no joints on its side");
                    if data.manifest.forearm_only.iter().any(|x| x == layer) {
                        assert!(has(if left { "upper_left" } else { "upper_right" }), "{id}: {layer} needs an upper arm");
                    }
                }
            }
            assert!(decode_layer_rgba(&format!("outfits/{id}/thumb.webp")).is_some(), "{id} has no picture for Settings");
        }
        assert_eq!(Outfit::from_id("gone"), Outfit::default());
    }

    /// Runs her on a clock of its own, 60 frames a second.
    struct Film {
        core: MascotCore,
        t: f64,
    }

    impl Film {
        fn new(outfit: Outfit) -> Self {
            let mut core = MascotCore::from_decoded(LoadedRigData::decode(outfit).unwrap());
            core.set_clock(core.born());
            Self { core, t: 0.0 }
        }

        fn frame(&mut self, input: MascotInput) {
            self.t += 1.0 / 60.0;
            self.core.set_clock(self.core.born() + Duration::from_secs_f64(self.t));
            self.core.tick(input, None, false, false, &MascotPhrases::VI);
        }

        /// The share of the next `secs` she is content with half the pictures.
        fn still(&mut self, secs: f64, input: &MascotInput, gaze: impl Fn(f64) -> Option<(f32, f32)>) -> f64 {
            let n = (secs * 60.0) as u32;
            let still = (0..n)
                .filter(|_| {
                    self.t += 1.0 / 60.0;
                    self.core.set_clock(self.core.born() + Duration::from_secs_f64(self.t));
                    self.core.tick(input.clone(), gaze(self.t), false, false, &MascotPhrases::VI) == STILL
                })
                .count();
            still as f64 / n as f64
        }

        /// What is drawn now: layer names with their opacity.
        fn drawn(&self) -> Vec<(&str, u8)> {
            self.core.build_draw_list(410.0).cmds.iter().map(|c| (self.core.geometries[c.layer_idx].id.as_str(), c.tint[3])).collect()
        }

        /// One arm a side, one shape of eyes, one mouth, all of them solid.
        fn assert_single(&self, when: &str) {
            let drawn = self.drawn();
            for side in ["left", "right"] {
                let arms: Vec<_> = Art::ALL.iter().map(|a| a.layer(side == "left")).filter(|l| l.ends_with(side)).filter(|l| drawn.iter().any(|(d, _)| d == l)).collect();
                assert_eq!(arms.len(), 1, "{when}: the {side} arm is drawn as {arms:?}");
                let eyes: Vec<_> = ["iris", "closed", "happy", "dizzy"].iter().map(|e| format!("eye_{side}_{e}")).filter(|l| drawn.iter().any(|(d, _)| d == l)).collect();
                assert_eq!(eyes.len(), 1, "{when}: the {side} eye is drawn as {eyes:?}");
            }
            let mouths: Vec<_> = drawn.iter().filter(|(d, _)| d.starts_with("mouth_")).collect();
            assert_eq!(mouths.len(), 1, "{when}: mouths {mouths:?}");
            for (layer, alpha) in &drawn {
                let solid = Art::ALL.iter().any(|a| a.layer(true) == *layer || a.layer(false) == *layer)
                    || layer.starts_with("mouth_")
                    || ["iris", "closed", "happy", "dizzy", "heart"].iter().any(|e| layer.ends_with(e));
                assert!(!solid || *alpha == 255, "{when}: {layer} is half there ({alpha})");
            }
        }

        fn wrist(&self, k: usize) -> [f32; 2] {
            let w = self.core.arms[k].bones().wrist;
            self.core.body.torso(w[0], w[1])
        }
    }

    /// Standing there for hours costs half of what moving does.
    #[test]
    fn standing_still_takes_fewer_pictures() {
        let mut film = Film::new(Outfit::ALL[0]);
        let quiet = MascotInput::default();
        // The greeting is over.
        film.still(8.0, &quiet, |_| None);
        let mut most = 0.0f64;
        for _ in 0..6 {
            most = most.max(film.still(2.0, &quiet, |_| Some((0.2, 0.1))));
        }
        assert!(most > 0.8, "{most}");
        // Her mouth follows her voice, her eyes a mouse that moves.
        let talking = MascotInput { speaking: true, speech_level: 0.5, ..Default::default() };
        assert_eq!(film.still(2.0, &talking, |_| None), 0.0);
        film.still(3.0, &quiet, |_| None);
        assert_eq!(film.still(1.0, &quiet, |t| Some(((t * 5.0).sin() as f32, 0.0))), 0.0);
    }

    #[test]
    fn a_change_of_pose_never_shows_two_drawings_and_never_jumps() {
        for outfit in Outfit::ALL {
            let mut film = Film::new(outfit);
            for _ in 0..180 {
                film.frame(MascotInput::default());
            }
            let all = [Gesture::Rest].into_iter().chain(Gesture::POSES).collect::<Vec<_>>();
            for &from in &all {
                for &to in &all {
                    film.core.hold_gesture(from, Duration::from_secs(30));
                    for _ in 0..40 {
                        film.frame(MascotInput::default());
                    }
                    film.core.hold_gesture(to, Duration::from_secs(30));
                    let mut last = [film.wrist(0), film.wrist(1)];
                    for i in 0..40 {
                        film.frame(MascotInput::default());
                        let when = format!("{} {from:?} to {to:?}, frame {i}", outfit.id());
                        film.assert_single(&when);
                        for k in 0..2 {
                            let w = film.wrist(k);
                            let step = (w[0] - last[k][0]).hypot(w[1] - last[k][1]);
                            assert!(step < 0.14, "{when}: hand {k} jumped by {step}");
                            last[k] = w;
                        }
                    }
                    // Within 0.67 s the new drawing is there.
                    assert_eq!([film.core.arms[0].art, film.core.arms[1].art], to.arts(), "{from:?} to {to:?}");
                }
            }
        }
    }

    #[test]
    fn the_whole_dance_is_one_movement() {
        for outfit in Outfit::ALL {
            let mut film = Film::new(outfit);
            for _ in 0..180 {
                film.frame(MascotInput::default());
            }
            film.core.trigger_dance(&MascotPhrases::VI);
            let frames = (gesture::DANCE_BEATS * gesture::BEAT * 60.0) as usize;
            let (mut travel, mut still, mut last) = (0.0f32, 0, [film.wrist(0), film.wrist(1)]);
            let (mut low, mut high) = (f32::MAX, f32::MIN);
            for i in 0..frames {
                film.frame(MascotInput::default());
                film.assert_single(&format!("{} dance, frame {i}", outfit.id()));
                let body = film.core.body;
                let mut moved = 0.0;
                for k in 0..2 {
                    let w = film.wrist(k);
                    let step = (w[0] - last[k][0]).hypot(w[1] - last[k][1]);
                    assert!(step < 0.14, "dance frame {i}: hand {k} jumped by {step}");
                    moved += step;
                    last[k] = w;
                }
                travel += moved;
                still = if moved < 0.0012 { still + 1 } else { 0 };
                assert!(still < 14, "she freezes at dance frame {i}");
                let foot = body.whole(-0.066, -0.94, true)[1];
                low = low.min(foot);
                high = high.max(foot);
            }
            assert!(travel > 12.0, "the hands travel too little: {travel}");
            assert!(high - low > 0.07, "the feet hardly leave the floor: {}", high - low);
        }
    }

    #[test]
    fn changing_clothes_keeps_what_she_is_doing() {
        let mut core = MascotCore::from_decoded(LoadedRigData::decode(Outfit::Modern).unwrap());
        core.trigger_wave(&MascotPhrases::VI);
        core.manual_expr = Some(Expression::Love);
        core.wear(LoadedRigData::decode(Outfit::Elegant).unwrap());
        assert!(matches!(core.state, MascotState::Wave { .. }));
        assert_eq!(core.manual_expr, Some(Expression::Love));
        assert!(core.bubble.is_some());
        core.step_rig(0.016, 0.0, &MascotInput::default(), None, false);
        assert!(!core.build_draw_list(410.0).cmds.is_empty());
    }

    #[test]
    fn states_moods_and_speech_pick_what_she_does() {
        let mut core = MascotCore::from_decoded(LoadedRigData::decode(Outfit::Modern).unwrap());
        let quiet = MascotInput::default();
        let pick = |core: &mut MascotCore, state: MascotState, expr: Expression, input: &MascotInput, s: f32| {
            core.state = state;
            core.wanted_act(expr, input, s)
        };
        let until = Instant::now() + Duration::from_secs(60);
        assert_eq!(pick(&mut core, MascotState::Wave { until }, Expression::Wink, &quiet, 0.5), Act::Gesture(Gesture::Wave));
        assert_eq!(pick(&mut core, MascotState::Thinking, Expression::Thinking, &quiet, 0.5), Act::Gesture(Gesture::Think));
        assert_eq!(pick(&mut core, MascotState::Dance { until }, Expression::Happy, &quiet, 0.5), Act::Dance);
        assert_eq!(pick(&mut core, MascotState::Idle, Expression::Love, &quiet, 0.5), Act::Gesture(Gesture::Heart));
        assert_eq!(pick(&mut core, MascotState::Dragging, Expression::Surprised, &quiet, 0.5), Act::Gesture(Gesture::Rest));
        let talking = MascotInput { speaking: true, ..Default::default() };
        assert_eq!(pick(&mut core, MascotState::Idle, Expression::Normal, &talking, 0.5), Act::Talk);
        core.trigger_gesture(Gesture::Shy);
        assert_eq!(core.wanted_act(Expression::Normal, &talking, 0.5), Act::Gesture(Gesture::Shy));
    }

    #[test]
    fn all_14_expressions_render_with_one_face() {
        let mut film = Film::new(Outfit::Modern);
        assert_eq!(Expression::ALL.len(), 14);
        for &expr in Expression::ALL {
            film.core.manual_expr = Some(expr);
            for i in 0..40 {
                film.frame(MascotInput::default());
                film.assert_single(&format!("{expr:?}, frame {i}"));
            }
        }
        let talking = MascotInput { speaking: true, speech_level: 0.6, ..Default::default() };
        film.core.manual_expr = None;
        for i in 0..900 {
            film.frame(talking);
            film.assert_single(&format!("talking, frame {i}"));
        }
    }

    #[test]
    fn feelings_show_one_after_the_other_and_fade() {
        let mut film = Film::new(Outfit::Modern);
        for _ in 0..60 {
            film.frame(MascotInput::default());
        }
        let talking = MascotInput { speaking: true, speech_level: 0.5, ..Default::default() };
        // Two feelings in one breath: the second waits until the first was seen.
        film.core.feel(Mood::Surprised, None);
        film.core.feel(Mood::Love, Some(Move::Gesture(Gesture::Heart)));
        film.frame(talking);
        assert_eq!(film.core.prev_eff_expr, Expression::Surprised);
        for _ in 0..60 {
            film.frame(talking);
            assert_eq!(film.core.mood, Mood::Surprised);
        }
        for i in 0..120 {
            film.frame(talking);
            film.assert_single(&format!("surprised to love, frame {i}"));
        }
        assert_eq!((film.core.mood, film.core.prev_eff_expr), (Mood::Love, Expression::Love));
        assert_eq!(film.core.arms[0].art, Art::Heart);
        // It lasts while she talks about it …
        for _ in 0..600 {
            film.frame(talking);
        }
        assert_eq!(film.core.mood, Mood::Love);
        // … and her face relaxes afterwards, the new message first of all.
        film.core.on_user_message();
        for _ in 0..90 {
            film.frame(MascotInput::default());
        }
        assert_eq!((film.core.mood, film.core.prev_eff_expr), (Mood::Calm, Expression::Normal));
    }

    #[test]
    fn every_feeling_is_drawn_whole_and_ten_idle_minutes_too() {
        for outfit in Outfit::ALL {
            let mut film = Film::new(outfit);
            let talking = MascotInput { speaking: true, speech_level: 0.5, ..Default::default() };
            for (name, mood) in Mood::ALL {
                for (_, mv) in std::iter::once(("", None)).chain(Move::ALL.map(|(n, m)| (n, Some(m)))) {
                    film.core.on_user_message();
                    film.core.feel(mood, mv);
                    for i in 0..100 {
                        film.frame(talking);
                        film.assert_single(&format!("{} {name} {mv:?}, frame {i}", outfit.id()));
                    }
                }
            }
        }
        let mut film = Film::new(Outfit::Modern);
        film.core.feel(Mood::Happy, None);
        let mut faces = std::collections::HashSet::new();
        for i in 0..60 * 600 {
            // The mouse moves now and then, so she does not fall asleep.
            if i % 3600 == 0 {
                film.core.last_interaction = film.core.now();
            }
            film.frame(MascotInput::default());
            film.assert_single(&format!("idle, frame {i}"));
            faces.insert(format!("{:?}", film.core.prev_eff_expr));
        }
        assert!(faces.len() >= 4, "idle she only showed {faces:?}");
    }

    #[test]
    fn her_name_wakes_her_up() {
        let mut film = Film::new(Outfit::Modern);
        for _ in 0..30 {
            film.frame(MascotInput::default());
        }
        film.core.enter_state(MascotState::Sleepy, film.core.now());
        film.frame(MascotInput::default());
        film.core.called();
        film.frame(MascotInput { listening: true, ..Default::default() });
        assert_eq!(film.core.state, MascotState::Idle);
        assert_eq!(film.core.prev_eff_expr, Expression::Happy);
    }

    #[test]
    fn the_mouth_opens_wider_for_vowels() {
        assert!(stream_chunk_energy("aoi") > stream_chunk_energy("grr"));
        assert_eq!(stream_chunk_energy("  "), 0.0);
    }

    #[test]
    fn drag_swing_clamps_within_bounds() {
        let (sz, sx, sh, sa) = drag_swing_offsets(99_999.0, -99_999.0);
        assert!(sz.abs() <= 13.0 && sz.is_finite());
        assert!(sx.abs() <= 7.0 && sx.is_finite());
        assert!(sh.abs() <= 1.2 && sh.is_finite());
        assert!(sa.abs() <= 0.32 && sa.is_finite());
    }
}
