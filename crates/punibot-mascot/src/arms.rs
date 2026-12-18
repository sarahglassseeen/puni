//! The arms' skeleton. Each arm is a live pair of bones (shoulder, elbow, wrist)
//! that springs from pose to pose, and every drawn arm (`Art`) can be laid over
//! any pose of those bones. So a change of gesture is one continuous movement:
//! the old drawing starts moving at once, and where the bones are half-way the
//! next drawing takes its place, in the same position, in a single frame. Two
//! drawings of one arm are never on screen together.

use crate::smoothstep;
use std::f32::consts::{PI, TAU};

/// A drawn arm. Every one exists for both sides (some are the other side's, flipped),
/// except the pair of a thinking pose.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Art {
    /// Hanging, hand open.
    Rest,
    /// Hand on the hip.
    Hip,
    /// Open palm, forearm up.
    Palm,
    /// Index finger up.
    Point,
    /// Hand laid on the chest.
    Chest,
    Fist,
    /// One half of a heart.
    Heart,
    /// Hand at the chin (right only).
    Chin,
    /// Forearm across the waist, holding the other elbow (left only).
    Fold,
    /// Hands laid over each other in front of the apron.
    Clasp,
}

impl Art {
    pub const ALL: [Art; 10] =
        [Art::Rest, Art::Hip, Art::Palm, Art::Point, Art::Chest, Art::Fist, Art::Heart, Art::Chin, Art::Fold, Art::Clasp];

    pub fn layer(self, left: bool) -> &'static str {
        match (self, left) {
            (Art::Rest, true) => "rest_left",
            (Art::Rest, false) => "rest_right",
            (Art::Hip, true) => "hip_left",
            (Art::Hip, false) => "hip_right",
            (Art::Palm, true) => "palm_left",
            (Art::Palm, false) => "palm_right",
            (Art::Point, true) => "point_left",
            (Art::Point, false) => "point_right",
            (Art::Chest, true) => "chest_left",
            (Art::Chest, false) => "chest_right",
            (Art::Fist, true) => "fist_left",
            (Art::Fist, false) => "fist_right",
            (Art::Heart, true) => "heart_left",
            (Art::Heart, false) => "heart_right",
            (Art::Chin, _) => "chin_right",
            (Art::Fold, _) => "fold_left",
            (Art::Clasp, true) => "clasp_left",
            (Art::Clasp, false) => "clasp_right",
        }
    }

    /// The forearm reaches this pose in front of the body, so a long way round
    /// goes inward; the others are raised outward.
    fn inward(self) -> bool {
        matches!(self, Art::Chest | Art::Heart | Art::Chin | Art::Fold | Art::Clasp | Art::Hip)
    }
}

/// Where an arm is drawn, in model coordinates (y up).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Bones {
    pub shoulder: [f32; 2],
    pub elbow: [f32; 2],
    pub wrist: [f32; 2],
}

impl Bones {
    fn upper(&self) -> (f32, f32) {
        polar(self.shoulder, self.elbow)
    }
    fn fore(&self) -> (f32, f32) {
        polar(self.elbow, self.wrist)
    }
}

/// Direction (radians) and length from `a` to `b`.
fn polar(a: [f32; 2], b: [f32; 2]) -> (f32, f32) {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    (dy.atan2(dx), dx.hypot(dy).max(1e-3))
}

/// The same angle within half a turn of `near`.
fn close_to(angle: f32, near: f32) -> f32 {
    near + (angle - near + PI).rem_euclid(TAU) - PI
}

/// A spring stepped finely enough to stay smooth at any frame rate.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Spring {
    pub pos: f32,
    pub vel: f32,
}

impl Spring {
    pub fn at(pos: f32) -> Self {
        Self { pos, vel: 0.0 }
    }

    /// `omega`: how fast (rad/s); `zeta`: 1 settles without overshoot.
    pub fn step(&mut self, target: f32, omega: f32, zeta: f32, dt: f32) -> f32 {
        let n = (dt / 0.004).ceil().max(1.0);
        let h = dt / n;
        for _ in 0..n as u32 {
            self.vel += ((target - self.pos) * omega * omega - self.vel * 2.0 * zeta * omega) * h;
            self.pos += self.vel * h;
        }
        self.pos
    }
}

/// What an arm should do now: a drawing and how it is turned from the way it was drawn.
#[derive(Debug, Clone, Copy)]
pub struct Goal {
    pub art: Art,
    /// Added to the drawn directions (radians, counter-clockwise).
    pub upper: f32,
    pub fore: f32,
    pub hand: f32,
    /// How briskly the arm follows: 1 for gestures, more for a dance's accents.
    pub snap: f32,
}

impl Goal {
    pub fn new(art: Art) -> Self {
        Self { art, upper: 0.0, fore: 0.0, hand: 0.0, snap: 1.0 }
    }
    pub fn turned(art: Art, upper: f32, fore: f32, hand: f32) -> Self {
        Self { art, upper, fore, hand, snap: 1.0 }
    }
}

/// One live arm.
#[derive(Debug, Clone, Copy)]
pub struct Arm {
    /// The drawing on screen.
    pub art: Art,
    /// The drawing it is on the way to (the same one when there).
    pub want: Art,
    shoulder: [f32; 2],
    upper: Spring,
    fore: Spring,
    hand: Spring,
    upper_len: f32,
    fore_len: f32,
    /// How far the bones had to go when `want` changed.
    start_gap: f32,
    /// Seconds since `want` changed.
    pub since: f32,
}

impl Arm {
    pub fn new(rest: Bones) -> Self {
        let ((u, ul), (f, fl)) = (rest.upper(), rest.fore());
        Self {
            art: Art::Rest,
            want: Art::Rest,
            shoulder: rest.shoulder,
            upper: Spring::at(u),
            fore: Spring::at(f),
            hand: Spring::at(0.0),
            upper_len: ul,
            fore_len: fl,
            start_gap: 0.0,
            since: 10.0,
        }
    }

    /// Where the goal's directions are, seen from where the bones are now.
    fn aim(&self, goal: &Goal, b: &Bones, fresh: bool, last_fore: f32) -> (f32, f32) {
        let upper = close_to(b.upper().0 + goal.upper, self.upper.pos);
        let raw = b.fore().0 + goal.fore;
        let near = close_to(raw, if fresh { self.fore.pos } else { last_fore });
        if !fresh {
            return (upper, near);
        }
        // More than 150 degrees either way round: pick the way an arm goes.
        let d = near - self.fore.pos;
        let fore = if d.abs() > 2.62 {
            let left = b.shoulder[0] < 0.0;
            // Inward: the left forearm turns counter-clockwise from hanging.
            let ccw = goal.art.inward() == left;
            match (ccw, d > 0.0) {
                (true, false) => near + TAU,
                (false, true) => near - TAU,
                _ => near,
            }
        } else {
            near
        };
        (upper, fore)
    }

    /// Moves toward the goal, drawn at `bones`. Returns true on the frame the drawing changes.
    pub fn step(&mut self, goal: Goal, bones: &Bones, state: &mut f32, dt: f32) -> bool {
        let fresh = goal.art != self.want;
        let (upper_to, fore_to) = self.aim(&goal, bones, fresh, *state);
        *state = fore_to;
        self.since += dt;
        if fresh {
            self.want = goal.art;
            self.since = 0.0;
            self.start_gap = (fore_to - self.fore.pos).abs() + 0.6 * (upper_to - self.upper.pos).abs();
            // A breath the other way first.
            self.fore.vel -= (fore_to - self.fore.pos).clamp(-1.6, 1.6) * 1.5;
            self.upper.vel -= (upper_to - self.upper.pos).clamp(-1.0, 1.0) * 1.2;
        }
        // The shoulder leads, the forearm follows, the hand drags behind.
        let k = goal.snap;
        self.upper.step(upper_to, 13.0 * k, 0.80, dt);
        self.fore.step(fore_to, 14.5 * k, 0.66, dt);
        let drag = (-self.fore.vel * 0.042).clamp(-0.55, 0.55);
        self.hand.step(goal.hand + drag, 22.0, 0.55, dt);
        let ease = 1.0 - (-dt * 13.0 * k).exp();
        let ((_, ul), (_, fl)) = (bones.upper(), bones.fore());
        self.upper_len += (ul - self.upper_len) * ease;
        self.fore_len += (fl - self.fore_len) * ease;
        for c in 0..2 {
            self.shoulder[c] += (bones.shoulder[c] - self.shoulder[c]) * ease;
        }
        if self.art != self.want {
            let gap = (fore_to - self.fore.pos).abs() + 0.6 * (upper_to - self.upper.pos).abs();
            if gap <= self.start_gap * 0.5 || gap < 0.22 {
                self.art = self.want;
                return true;
            }
        }
        false
    }

    /// The live bones.
    pub fn bones(&self) -> Bones {
        let s = self.shoulder;
        let e = [s[0] + self.upper.pos.cos() * self.upper_len, s[1] + self.upper.pos.sin() * self.upper_len];
        let w = [e[0] + self.fore.pos.cos() * self.fore_len, e[1] + self.fore.pos.sin() * self.fore_len];
        Bones { shoulder: s, elbow: e, wrist: w }
    }

    /// How far the upper arm is raised outward from hanging (0 at rest, about 1.5 level).
    pub fn raised(&self) -> f32 {
        let out = if self.shoulder[0] < 0.0 { -1.0 } else { 1.0 };
        // Hanging points down; outward is toward this side.
        let from_down = close_to(self.upper.pos, -PI / 2.0) + PI / 2.0;
        (from_down * out).max(0.0)
    }

    /// How close the arm is to the pose as drawn: 1 there, 0 on the way.
    pub fn arrived(&self) -> f32 {
        if self.art != self.want { 0.0 } else { smoothstep(0.10, 0.42, self.since) }
    }

    /// Lays a drawing made at `drawn` over the live bones.
    pub fn skin(&self, drawn: &Bones) -> Skin {
        let ((u0, ul0), (f0, fl0)) = (drawn.upper(), drawn.fore());
        let live = self.bones();
        let du = close_to(self.upper.pos - u0, 0.0);
        // The elbow bends the short way, measured from the upper arm.
        let df = du + close_to(self.fore.pos - f0 - du, 0.0);
        let palm = [drawn.wrist[0] + f0.cos() * 0.085, drawn.wrist[1] + f0.sin() * 0.085];
        Skin {
            drawn: *drawn,
            palm,
            live,
            dir_u: [u0.cos(), u0.sin()],
            dir_f: [f0.cos(), f0.sin()],
            fore_len: fl0,
            stretch: [self.upper_len / ul0, self.fore_len / fl0],
            turn: [du, df],
            hand: self.hand.pos,
        }
    }
}

/// The map from a drawing to the live bones.
#[derive(Debug, Clone, Copy)]
pub struct Skin {
    drawn: Bones,
    /// The middle of the hand.
    palm: [f32; 2],
    live: Bones,
    dir_u: [f32; 2],
    dir_f: [f32; 2],
    fore_len: f32,
    stretch: [f32; 2],
    turn: [f32; 2],
    hand: f32,
}

impl Skin {
    /// 0 on the upper arm, 1 on the forearm and hand.
    fn fore_weight(&self, p: [f32; 2]) -> f32 {
        // The hand is wide: spread fingers belong to it even when they come near
        // the shoulder of a folded arm.
        let hand = ((p[0] - self.palm[0]).hypot(p[1] - self.palm[1]) - 0.085).max(0.0);
        let fore = segment_distance(p, self.drawn.elbow, self.drawn.wrist).min(hand);
        let d = segment_distance(p, self.drawn.shoulder, self.drawn.elbow) - fore;
        smoothstep(-0.055, 0.055, d)
    }

    pub fn apply(&self, p: [f32; 2]) -> [f32; 2] {
        self.place(p, self.fore_weight(p))
    }

    /// For a piece that is forearm and hand only: stiff, so nothing smears
    /// where the elbow opens.
    pub fn apply_fore(&self, p: [f32; 2]) -> [f32; 2] {
        self.place(p, 1.0)
    }

    /// For a piece that is upper arm only.
    pub fn apply_upper(&self, p: [f32; 2]) -> [f32; 2] {
        self.place(p, 0.0)
    }

    fn place(&self, p: [f32; 2], fw: f32) -> [f32; 2] {
        let e = self.drawn.elbow;
        let q = [p[0] - e[0], p[1] - e[1]];
        // Longer or shorter along each bone, never wider.
        let along = |d: [f32; 2], s: f32| {
            let t = (q[0] * d[0] + q[1] * d[1]) * (s - 1.0);
            [q[0] + d[0] * t, q[1] + d[1] * t]
        };
        let (qu, qf) = (along(self.dir_u, self.stretch[0]), along(self.dir_f, self.stretch[1].min(1.0 + 0.6 * (self.stretch[1] - 1.0).max(0.0)).max(0.4)));
        let q = [qu[0] + (qf[0] - qu[0]) * fw, qu[1] + (qf[1] - qu[1]) * fw];
        // One turn around the elbow that grows from the upper arm's to the
        // forearm's: the elbow rounds off instead of folding.
        let a = self.turn[0] + (self.turn[1] - self.turn[0]) * fw;
        let (s, c) = a.sin_cos();
        let r = [self.live.elbow[0] + q[0] * c - q[1] * s, self.live.elbow[1] + q[0] * s + q[1] * c];
        let reach = ((p[0] - e[0]) * self.dir_f[0] + (p[1] - e[1]) * self.dir_f[1]) / self.fore_len;
        let hw = fw * smoothstep(0.82, 1.12, reach);
        if hw <= 0.0 || self.hand == 0.0 {
            return r;
        }
        let (s, c) = (self.hand * hw).sin_cos();
        let w = self.live.wrist;
        let h = [r[0] - w[0], r[1] - w[1]];
        [w[0] + h[0] * c - h[1] * s, w[1] + h[0] * s + h[1] * c]
    }
}

pub(crate) fn segment_distance(p: [f32; 2], a: [f32; 2], b: [f32; 2]) -> f32 {
    let (dx, dy) = (b[0] - a[0], b[1] - a[1]);
    let t = (((p[0] - a[0]) * dx + (p[1] - a[1]) * dy) / (dx * dx + dy * dy).max(1e-6)).clamp(0.0, 1.0);
    (p[0] - a[0] - dx * t).hypot(p[1] - a[1] - dy * t)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rest() -> Bones {
        Bones { shoulder: [0.14, 0.40], elbow: [0.22, 0.16], wrist: [0.32, -0.04] }
    }
    fn raised() -> Bones {
        Bones { shoulder: [0.145, 0.39], elbow: [0.20, 0.15], wrist: [0.27, 0.34] }
    }

    #[test]
    fn a_drawing_at_its_own_bones_is_unchanged() {
        let mut arm = Arm::new(rest());
        let mut f = arm.fore.pos;
        for _ in 0..200 {
            arm.step(Goal::new(Art::Palm), &raised(), &mut f, 0.016);
        }
        let skin = arm.skin(&raised());
        for p in [[0.15, 0.38], [0.2, 0.15], [0.24, 0.26], [0.29, 0.42]] {
            let q = skin.apply(p);
            assert!((q[0] - p[0]).hypot(q[1] - p[1]) < 2e-3, "{p:?} moved to {q:?}");
        }
    }

    #[test]
    fn the_drawing_changes_once_and_the_hand_never_jumps() {
        let mut arm = Arm::new(rest());
        let mut f = arm.fore.pos;
        let mut changes = 0;
        let mut last = arm.bones().wrist;
        for _ in 0..60 {
            let before = (arm.art, arm.skin(&rest()).apply(rest().wrist), arm.skin(&raised()).apply(raised().wrist));
            if arm.step(Goal::new(Art::Palm), &raised(), &mut f, 1.0 / 60.0) {
                changes += 1;
                assert_eq!(before.0, Art::Rest);
                // Both drawings put the wrist in the same place.
                let (a, b) = (arm.skin(&rest()).apply(rest().wrist), arm.skin(&raised()).apply(raised().wrist));
                assert!((a[0] - b[0]).hypot(a[1] - b[1]) < 0.02, "{a:?} {b:?}");
            }
            let w = arm.bones().wrist;
            assert!((w[0] - last[0]).hypot(w[1] - last[1]) < 0.09, "the wrist jumped");
            last = w;
        }
        assert_eq!(changes, 1);
        assert!(arm.since < 1.1 && arm.art == Art::Palm);
    }

    #[test]
    fn the_first_frame_already_moves() {
        let mut arm = Arm::new(rest());
        let mut f = arm.fore.pos;
        let w0 = arm.bones().wrist;
        for _ in 0..5 {
            arm.step(Goal::new(Art::Palm), &raised(), &mut f, 1.0 / 60.0);
        }
        let w = arm.bones().wrist;
        assert!((w[0] - w0[0]).hypot(w[1] - w0[1]) > 0.02, "it must react within 5 frames");
    }
}
