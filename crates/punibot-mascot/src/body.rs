//! Where the body is: one function from a point of the drawing (model
//! coordinates, y up, feet near -0.97) to where it is now. Torso, skirt, arms
//! and tail use [`BodyPose::torso`]; the body's own picture also has legs.

use crate::{rotate_around, smoothstep};

/// The soles.
const FLOOR: f32 = -0.968;
/// The middle of a shoe, left and right of the body's middle.
const FOOT_X: f32 = 0.066;

#[derive(Debug, Clone, Copy, Default)]
pub struct BodyPose {
    pub waist: [f32; 2],
    pub neck_y: f32,
    /// Sideways shift that fades toward the feet.
    pub shift: f32,
    pub hip: f32,
    /// Angles in radians.
    pub bend: f32,
    pub pelvis: f32,
    pub lean: f32,
    pub turn: f32,
    pub breath: f32,
    pub knee: f32,
    pub hop: f32,
    pub foot: [f32; 2],
    pub toe: [f32; 2],
}

impl BodyPose {
    /// The torso, the skirt and what hangs on them.
    pub fn torso(&self, x: f32, y: f32) -> [f32; 2] {
        self.place(x, y)
    }

    /// The body's picture: the torso and the two legs. `left` says whose leg the
    /// point was drawn on (it may have moved across the middle since).
    pub fn whole(&self, x: f32, y: f32, left: bool) -> [f32; 2] {
        let k = smoothstep(-0.20, -0.84, y);
        if k <= 0.0 {
            return self.place(x, y);
        }
        let (side, sign) = if left { (0, -1.0) } else { (1, 1.0) };
        let lift = self.foot[side];
        let knee_at = (-((y + 0.47) / 0.15).powi(2)).exp();
        let (mut px, mut py) = (x, y);
        let turned = self.toe[side] * smoothstep(-0.76, -0.88, y);
        if turned != 0.0 {
            [px, py] = rotate_around(px, py, sign * FOOT_X, -0.80, turned);
        }
        // A lifted leg folds: the foot comes up and in, the knee goes out.
        py += lift * 0.105 * k;
        px += sign * (lift * (0.034 * knee_at + 0.016 * k) + self.knee.max(0.0) * 0.018 * knee_at);
        self.place(px, py)
    }

    fn place(&self, x: f32, y: f32) -> [f32; 2] {
        let w = self.waist;
        let floor_w = smoothstep(-0.92, -0.46, y);
        let follow = smoothstep(-0.92, w[1], y);
        let hip_w = smoothstep(-0.92, -0.32, y) * (1.0 - 0.32 * smoothstep(w[1], self.neck_y, y));
        let [mut rx, mut ry] = rotate_around(x, y, w[0], w[1], self.bend * follow);
        let tilt = self.pelvis * smoothstep(w[1] + 0.05, w[1] - 0.08, y) * smoothstep(-0.66, -0.24, y);
        if tilt != 0.0 {
            [rx, ry] = rotate_around(rx, ry, w[0], w[1], tilt);
        }
        if self.turn != 0.0 {
            // A turned chest: its middle moves across, its sides come closer.
            let u = ((x - w[0]) / 0.26).clamp(-1.0, 1.0);
            let t = self.turn * smoothstep(-0.55, -0.08, y);
            rx += t * 0.026 * (1.0 - u * u) - t.abs() * 0.055 * (x - w[0]);
        }
        rx += self.shift * follow + self.hip * hip_w;
        ry += (self.breath - self.knee * 0.048) * floor_w;
        if self.lean != 0.0 {
            [rx, ry] = rotate_around(rx, ry, w[0], FLOOR, self.lean);
        }
        [rx, ry + self.hop]
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pose() -> BodyPose {
        BodyPose { waist: [0.0, 0.056], neck_y: 0.45, ..Default::default() }
    }

    #[test]
    fn feet_stay_on_the_floor_unless_lifted() {
        let mut p = pose();
        (p.knee, p.hip, p.bend, p.pelvis) = (0.7, 0.03, 0.1, 0.08);
        for x in [-0.066, 0.066] {
            let q = p.whole(x, -0.96, x < 0.0);
            assert!((q[0] - x).abs() < 0.006 && (q[1] + 0.96).abs() < 0.006, "{q:?}");
        }
        p.foot = [0.8, 0.0];
        assert!(p.whole(-0.066, -0.94, true)[1] > -0.88, "the left foot comes up");
        assert!((p.whole(0.066, -0.94, false)[1] + 0.94).abs() < 0.006, "the right one stays");
        // What hangs at the same height (the tail) is not a leg.
        assert!((p.torso(-0.3, -0.70)[1] + 0.70).abs() < 0.04);
    }
}
