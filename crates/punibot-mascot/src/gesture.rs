//! What she does: gestures, talking and the dance, as goals for the two arms
//! (`crate::arms`) and a stance for the rest of the body (`crate::body`). A
//! gesture is never the arms alone: the weight shifts, the chest answers the
//! hips, the head follows a moment later.

use crate::arms::{Art, Goal};
use crate::smoothstep;
use std::f32::consts::{PI, TAU};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Gesture {
    /// Arms hanging, moved by breathing, dragging or dizziness.
    Rest,
    Wave,
    Point,
    Heart,
    Think,
    Cheer,
    Shy,
    Hips,
}

impl Gesture {
    /// Every gesture but hanging arms.
    pub const POSES: [Gesture; 7] =
        [Gesture::Wave, Gesture::Point, Gesture::Heart, Gesture::Think, Gesture::Cheer, Gesture::Shy, Gesture::Hips];

    /// The drawings of the left and the right arm.
    pub fn arts(self) -> [Art; 2] {
        match self {
            Gesture::Rest => [Art::Rest, Art::Rest],
            Gesture::Wave => [Art::Hip, Art::Palm],
            Gesture::Point => [Art::Chest, Art::Point],
            Gesture::Heart => [Art::Heart, Art::Heart],
            Gesture::Think => [Art::Fold, Art::Chin],
            Gesture::Cheer => [Art::Fist, Art::Fist],
            Gesture::Shy => [Art::Clasp, Art::Clasp],
            Gesture::Hips => [Art::Hip, Art::Hip],
        }
    }
}

/// How the body stands, added to its idle life. Angles in degrees, left/right
/// as in the picture.
#[derive(Debug, Clone, Copy, Default)]
pub struct Stance {
    /// Weight to the right (1 is a full hip swing).
    pub hip: f32,
    /// The whole body from the feet; positive leans left.
    pub lean: f32,
    /// The upper body from the waist.
    pub chest: f32,
    /// Hips and skirt.
    pub pelvis: f32,
    /// The torso turned to the right (-1..1).
    pub turn: f32,
    pub knee: f32,
    /// Feet lifted off the floor (0..1), left and right.
    pub foot: [f32; 2],
    /// Feet turned out.
    pub toe: [f32; 2],
    /// Shoulders raised (model units).
    pub shoulder: [f32; 2],
    /// Head turn, nod and tilt.
    pub head: [f32; 3],
    /// Off the ground (0..1).
    pub air: f32,
    /// The hands of a heart swelling.
    pub swell: f32,
}

impl Stance {
    pub const LEN: usize = 17;
    /// The index of `air`, which follows at once (a jump has its own curve).
    pub const AIR: usize = 15;

    pub fn to_array(self) -> [f32; Self::LEN] {
        [
            self.hip, self.lean, self.chest, self.pelvis, self.turn, self.knee, self.foot[0], self.foot[1], self.toe[0],
            self.toe[1], self.shoulder[0], self.shoulder[1], self.head[0], self.head[1], self.head[2], self.air, self.swell,
        ]
    }

    pub fn from_array(a: [f32; Self::LEN]) -> Self {
        Self {
            hip: a[0],
            lean: a[1],
            chest: a[2],
            pelvis: a[3],
            turn: a[4],
            knee: a[5],
            foot: [a[6].max(0.0), a[7].max(0.0)],
            toe: [a[8], a[9]],
            shoulder: [a[10], a[11]],
            head: [a[12], a[13], a[14]],
            air: a[15].max(0.0),
            swell: a[16],
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct Moves {
    pub arms: [Goal; 2],
    pub stance: Stance,
    /// Follow closely (a dance's accents) instead of easing in.
    pub crisp: bool,
}

impl Moves {
    fn still(g: Gesture) -> Self {
        let [l, r] = g.arts();
        Self { arms: [Goal::new(l), Goal::new(r)], stance: Stance::default(), crisp: false }
    }
}

/// Raises an upper arm outward, away from the body.
fn raise(left: bool, a: f32) -> f32 {
    if left { -a } else { a }
}

/// Lets a raised forearm fall open to the outside.
fn open(left: bool, a: f32) -> f32 {
    if left { a } else { -a }
}

/// A quick tap: 0 most of the time, 1 for a moment once per cycle.
fn tap(cycles: f32) -> f32 {
    let f = cycles.rem_euclid(1.0);
    smoothstep(0.0, 0.10, f) * (1.0 - smoothstep(0.14, 0.34, f))
}

/// One small jump: off the ground between `a` and `b` seconds.
fn leap(t: f32, a: f32, b: f32) -> f32 {
    let k = ((t - a) / (b - a)).clamp(0.0, 1.0);
    4.0 * k * (1.0 - k)
}

/// A gesture `t` seconds after it began.
pub fn gesture(g: Gesture, t: f32) -> Moves {
    let mut m = Moves::still(g);
    let s = &mut m.stance;
    let [l, r] = &mut m.arms;
    match g {
        Gesture::Rest => {}
        Gesture::Wave => {
            let w = TAU * 1.65;
            let amp = smoothstep(0.12, 0.40, t);
            let sw = (t * w).sin();
            r.upper = raise(false, 0.16 + 0.05 * (t * w - 0.5).sin() * amp);
            r.fore = open(false, 0.10 + 0.27 * sw * amp);
            r.hand = open(false, 0.10 * (t * w - 0.9).sin() * amp);
            l.upper = raise(true, 0.03 * (t * w * 0.5).sin());
            s.hip = -0.62 + 0.12 * (t * w * 0.5).sin();
            s.chest = -3.2 + 1.6 * (t * w * 0.5 - 0.4).sin();
            s.pelvis = -2.2;
            s.lean = -1.0;
            s.turn = 0.18;
            s.knee = 0.07 + 0.07 * (0.5 - 0.5 * (t * w).cos());
            s.shoulder = [0.0, 0.016];
            s.head = [2.0, 1.5, 5.5 + 2.2 * (t * w * 0.5 - 0.8).sin()];
            s.foot = [0.0, 0.16 * smoothstep(0.1, 0.4, t)];
            s.toe = [0.0, 10.0];
            s.air = 0.30 * leap(t, 0.02, 0.30);
        }
        Gesture::Point => {
            let k = tap((t - 0.45).max(0.0) / 1.15);
            r.upper = raise(false, 0.10 - 0.06 * k);
            r.fore = open(false, 0.02 + 0.17 * k);
            r.hand = open(false, 0.10 * k);
            l.upper = raise(true, 0.02 * (t * 2.0).sin());
            s.hip = 0.45;
            s.chest = 2.4 + 0.8 * (t * 1.7).sin();
            s.pelvis = 1.6;
            s.turn = -0.22;
            s.shoulder = [0.004, 0.014];
            // The idea strikes: a little jump, then nods that go with each point.
            s.air = 0.62 * leap(t, 0.05, 0.40);
            s.knee = 0.30 * leap(t, 0.36, 0.62) + 0.05 * k;
            s.head = [5.0, 5.0 - 3.6 * k, -4.0 + 1.2 * (t * 1.7 - 0.5).sin()];
            s.foot = [0.22 * smoothstep(0.5, 0.8, t), 0.0];
        }
        Gesture::Heart => {
            let sw = (t * 2.7).sin();
            let beat = (t * 5.4).sin().max(0.0).powi(2) * smoothstep(0.3, 0.6, t);
            s.swell = beat;
            s.hip = 0.55 * sw;
            s.chest = -2.6 * (t * 2.7 - 0.3).sin();
            s.pelvis = 2.0 * sw;
            s.lean = 1.2 * (t * 2.7 - 0.2).sin();
            s.knee = 0.10 + 0.09 * beat;
            s.shoulder = [0.013 + 0.004 * beat; 2];
            s.head = [0.0, 1.0, 6.0 * (t * 2.7 - 0.75).sin()];
            // One foot kicks up behind her as the hands meet.
            s.foot = [0.0, 0.62 * smoothstep(0.10, 0.34, t) * (1.0 - smoothstep(1.25, 1.7, t))];
            s.toe = [0.0, 14.0];
        }
        Gesture::Think => {
            let slow = (t * 0.95).sin();
            r.hand = 0.07 * tap(t / 1.6);
            r.fore = 0.012 * slow;
            s.hip = 0.55 + 0.10 * slow;
            s.chest = 2.0 + 1.1 * slow;
            s.pelvis = 2.2;
            s.turn = 0.10 * slow;
            s.head = [3.0 * slow, 1.6 + 0.8 * slow, -3.0 - 2.4 * (t * 0.95 - 0.6).sin()];
            // An impatient toe.
            s.foot = [0.26 * tap(t / 0.82) * smoothstep(0.7, 1.1, t), 0.0];
            s.toe = [-8.0, 0.0];
        }
        Gesture::Cheer => {
            let c = t * 1.9;
            let up = 0.5 - 0.5 * (c * TAU).cos();
            for (left, a) in [(true, &mut *l), (false, &mut *r)] {
                a.upper = raise(left, 0.10 + 0.50 * up);
                a.fore = open(left, 0.20 - 0.26 * up);
                a.hand = open(left, 0.16 * ((c - 0.12) * TAU).cos());
                a.snap = 1.25;
            }
            s.air = 0.48 * ((c - 0.22) * TAU).sin().max(0.0);
            s.knee = 0.30 * (1.0 - up).powi(2);
            s.shoulder = [0.018 * up; 2];
            s.hip = 0.22 * (c * PI).sin();
            s.chest = 1.8 * (c * PI).sin();
            s.head = [0.0, 1.0 + 4.5 * up, 3.6 * (c * PI - 0.4).sin()];
            m.crisp = true;
        }
        Gesture::Shy => {
            let sw = (t * 1.75).sin();
            let lag = (t * 1.75 - 0.55).sin();
            s.hip = 0.50 * sw;
            s.turn = 0.42 * sw;
            s.pelvis = 2.4 * sw;
            s.chest = -2.0 * lag;
            s.knee = 0.12 + 0.04 * sw * sw;
            s.shoulder = [0.010; 2];
            s.head = [-5.0 * lag, -3.8, 5.0 * lag];
            s.foot = [0.0, 0.14 + 0.08 * sw];
            s.toe = [0.0, 18.0 + 10.0 * sw];
            for (left, a) in [(true, &mut *l), (false, &mut *r)] {
                // Both hands swing together.
                let _ = left;
                a.upper = 0.030 * sw;
                a.fore = 0.030 * sw;
            }
        }
        Gesture::Hips => {
            let slow = (t * 1.25).sin();
            s.hip = 0.72 + 0.10 * slow;
            s.chest = 3.6;
            s.pelvis = 4.0;
            s.turn = -0.12 + 0.12 * slow;
            s.shoulder = [0.010, 0.004];
            s.head = [4.0 * slow, 2.2, -5.0 + 1.6 * slow];
            s.foot = [0.30 * tap(t / 0.7) * smoothstep(0.6, 1.0, t), 0.0];
            s.toe = [-14.0, 0.0];
        }
    }
    m
}

/// The hands of a spoken or streamed answer: an open palm for what is being
/// explained, the other one for what it is compared with, a raised finger for
/// the point, and rests in between. `level` is the loudness (0..1).
pub fn talking(t: f32, level: f32) -> Moves {
    let palm = |left: bool, o: f32| Goal::turned(Art::Palm, raise(left, 0.06), open(left, o), open(left, 0.16));
    let rest = |left: bool| Goal::turned(Art::Rest, raise(left, -0.16), raise(left, -0.24), 0.0);
    let plan: [(f32, [Goal; 2], f32); 8] = [
        (1.9, [rest(true), palm(false, 0.80)], 0.35),
        (1.5, [rest(true), palm(false, 0.45)], 0.25),
        (1.8, [palm(true, 0.80), palm(false, 0.80)], 0.0),
        (1.3, [rest(true), rest(false)], -0.2),
        (1.9, [Goal::new(Art::Chest), rest(false)], -0.4),
        (1.9, [Goal::new(Art::Hip), Goal::new(Art::Point)], 0.4),
        (1.7, [palm(true, 0.75), rest(false)], -0.35),
        (1.3, [Goal::new(Art::Clasp), Goal::new(Art::Clasp)], 0.0),
    ];
    let total: f32 = plan.iter().map(|p| p.0).sum();
    let mut at = t.max(0.0) % total;
    let mut now = plan[0];
    for p in plan {
        if at < p.0 {
            now = p;
            break;
        }
        at -= p.0;
    }
    let (_, mut arms, hip) = now;
    let nod = (t * 4.4).sin();
    for (left, a) in [(true, 0), (false, 1)] {
        let g = &mut arms[a];
        if matches!(g.art, Art::Palm | Art::Point) {
            // Louder words, wider hands.
            g.fore += open(left, -0.22 * level + 0.06 * (t * 4.4 + a as f32).sin());
            g.upper += raise(left, 0.10 * level);
        }
    }
    let s = Stance {
        hip: hip + 0.12 * (t * 1.3).sin(),
        chest: hip * 5.0 + 1.0 * (t * 2.2).sin(),
        pelvis: hip * 3.0,
        turn: hip * 0.4,
        knee: 0.04 + 0.05 * level,
        shoulder: [0.004 + 0.008 * level; 2],
        head: [hip * 7.0, 1.2 * nod * (0.4 + level), 2.4 * (t * 2.1).sin()],
        ..Default::default()
    };
    Moves { arms, stance: s, crisp: false }
}

/// Beats per second of the dance.
pub const BEAT: f32 = 60.0 / 122.0;
/// The whole dance: four figures of four beats.
pub const DANCE_BEATS: f32 = 16.0;
/// Where the short version (an idle moment) starts.
pub const SHORT_DANCE_FROM: f32 = 8.0;

/// -1 and 1 on alternate beats, snapping over with a little overshoot and holding.
fn alternate(b: f32) -> f32 {
    let n = b.floor();
    let f = ((b - n) / 0.62).min(1.0);
    let c = 1.35;
    let e = 1.0 + (c + 1.0) * (f - 1.0).powi(3) + c * (f - 1.0).powi(2);
    let to = if (n as i32).rem_euclid(2) == 0 { 1.0 } else { -1.0 };
    -to + 2.0 * to * e
}

/// The dance `b` beats in.
pub fn dance(b: f32) -> Moves {
    let b = b.clamp(0.0, DANCE_BEATS);
    // Down on every beat, up in between: the groove under everything.
    let bob = 0.5 + 0.5 * (b * TAU).cos();
    let mut s = Stance::default();
    let mut arms;
    if b < 4.0 {
        // Step and touch, the arm over the standing leg punching the air.
        let w = alternate(b);
        let (wr, wl) = (w.max(0.0), (-w).max(0.0));
        arms = [
            Goal::turned(Art::Fist, raise(true, 0.12 + 0.78 * wl), open(true, 0.55 - 0.62 * wl), 0.0),
            Goal::turned(Art::Fist, raise(false, 0.12 + 0.78 * wr), open(false, 0.55 - 0.62 * wr), 0.0),
        ];
        s.hip = 1.15 * w;
        s.chest = 5.0 * w;
        s.pelvis = 5.0 * w;
        s.lean = -1.6 * w;
        s.turn = 0.38 * w;
        s.foot = [0.80 * wr.powf(1.4), 0.80 * wl.powf(1.4)];
        s.toe = [-10.0 * wr, 10.0 * wl];
        s.knee = 0.10 + 0.30 * bob;
        s.shoulder = [0.020 * wl, 0.020 * wr];
        let h = alternate(b - 0.14);
        s.head = [4.0 * h, 2.0 - 4.0 * bob, 7.0 * h];
    } else if b < 8.0 {
        // Pointing high, then out; two beats to the right, two to the left.
        let left = b >= 6.0;
        let side = if left { -1.0 } else { 1.0 };
        let f = b.rem_euclid(1.0);
        let high = if (b.floor() as i32) % 2 == 0 { smoothstep(0.0, 0.42, f) } else { 1.0 - smoothstep(0.0, 0.42, f) };
        let point = Goal::turned(Art::Point, raise(left, 0.18 + 0.86 * high), open(left, 1.02 - 1.06 * high), open(left, 0.10));
        let hip = Goal::new(Art::Hip);
        arms = if left { [point, hip] } else { [hip, point] };
        s.hip = -side * (0.55 + 0.75 * high);
        s.chest = -side * (6.5 * high - 1.0);
        s.pelvis = side * 5.0 * high;
        s.lean = -side * 2.4 * high;
        s.turn = side * 0.45;
        s.knee = 0.34 * (1.0 - high) + 0.10 * bob;
        let free = 0.55 * high;
        s.foot = if left { [free, 0.0] } else { [0.0, free] };
        s.toe = [-16.0 * high, 16.0 * high];
        s.head = [side * 9.0, -3.0 + 8.0 * high, side * (3.0 - 8.0 * high)];
        s.shoulder = if left { [0.022 * high, 0.0] } else { [0.0, 0.022 * high] };
    } else if b < 12.0 {
        // Both hands high, swaying together like at a concert.
        let sw = ((b - 8.0) * PI).sin();
        let lag = ((b - 8.0) * PI - 0.5).sin();
        let turn = -0.34 * sw;
        arms = [
            Goal::turned(Art::Palm, raise(true, 1.02) + turn * 0.5, open(true, -0.16) + turn, turn * 0.6),
            Goal::turned(Art::Palm, raise(false, 1.02) + turn * 0.5, open(false, -0.16) + turn, turn * 0.6),
        ];
        s.hip = -0.95 * sw;
        s.chest = -6.5 * lag;
        s.pelvis = 4.5 * sw;
        s.lean = -2.6 * sw;
        s.turn = 0.30 * sw;
        s.knee = 0.08 + 0.20 * bob;
        s.foot = [0.34 * sw.max(0.0), 0.34 * (-sw).max(0.0)];
        s.head = [3.0 * lag, 3.0 - 2.0 * bob, -8.0 * lag];
        s.shoulder = [0.022; 2];
    } else if b < 13.5 {
        // Gather, then jump with both fists up.
        let t = b - 12.0;
        let dip = smoothstep(0.0, 0.40, t) * (1.0 - smoothstep(0.45, 0.62, t));
        let up = smoothstep(0.42, 0.75, t);
        arms = [
            Goal::turned(Art::Fist, raise(true, -0.10 + 1.15 * up), open(true, 0.70 - 0.80 * up), 0.0),
            Goal::turned(Art::Fist, raise(false, -0.10 + 1.15 * up), open(false, 0.70 - 0.80 * up), 0.0),
        ];
        s.air = 1.45 * leap(t, 0.52, 1.32);
        s.knee = 0.95 * dip + 0.55 * smoothstep(1.26, 1.36, t);
        let tuck = leap(t, 0.58, 1.26);
        s.foot = [0.62 * tuck, 0.92 * tuck];
        s.toe = [-12.0 * tuck, 12.0 * tuck];
        s.head = [0.0, -6.0 * dip + 7.0 * up, 5.0 * up];
        s.shoulder = [0.024 * up; 2];
        s.chest = 2.0 * up;
    } else {
        // And a heart to finish, held.
        let t = (b - 13.5) * BEAT;
        let m = gesture(Gesture::Heart, t + 0.1);
        arms = m.arms;
        s = m.stance;
        s.knee += 0.32 * (1.0 - smoothstep(0.0, 0.35, t)) + 0.16 * bob;
        // Two hip bumps on the last beats, and a little hop to end on.
        let w = alternate(b) * smoothstep(14.0, 14.3, b);
        s.hip += 0.30 + 0.62 * w;
        s.chest += 3.2 * w;
        s.pelvis += 3.6 * w;
        s.air = 0.55 * leap(b, 15.15, 15.75);
        s.foot[0] = 0.5 * leap(b, 15.15, 15.85);
        s.head[2] += 5.0 * alternate(b - 0.12) * smoothstep(14.0, 14.3, b) + 3.0;
    }
    for a in &mut arms {
        a.snap = 1.35;
    }
    Moves { arms, stance: s, crisp: true }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_dance_moves_all_the_time_and_everywhere() {
        let mut still = 0.0f32;
        let mut seen = [0.0f32; Stance::LEN];
        let mut last = dance(0.0);
        let steps = 400;
        for i in 1..=steps {
            let m = dance(DANCE_BEATS * i as f32 / steps as f32);
            let (a, b) = (last.stance.to_array(), m.stance.to_array());
            let body: f32 = a.iter().zip(&b).map(|(x, y)| (x - y).abs()).sum();
            let arms: f32 = (0..2).map(|k| (m.arms[k].upper - last.arms[k].upper).abs() + (m.arms[k].fore - last.arms[k].fore).abs()).sum();
            still = if body + arms < 0.01 { still + DANCE_BEATS / steps as f32 } else { 0.0 };
            assert!(still < 0.5, "she stands still at beat {}", DANCE_BEATS * i as f32 / steps as f32);
            for k in 0..Stance::LEN {
                seen[k] = seen[k].max(b[k].abs());
            }
            last = m;
        }
        // Hips, chest, both feet, the head and a jump all take part.
        for (k, least) in [(0, 0.9), (2, 4.0), (3, 4.0), (6, 0.6), (7, 0.6), (14, 6.0), (15, 1.0)] {
            assert!(seen[k] > least, "part {k} barely moves: {}", seen[k]);
        }
    }

    #[test]
    fn every_gesture_has_a_stance_of_its_own() {
        for g in Gesture::POSES {
            let m = gesture(g, 0.9).stance.to_array();
            assert!(m.iter().filter(|v| v.abs() > 1e-3).count() >= 5, "{g:?} is arms only");
        }
    }
}
