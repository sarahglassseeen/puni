//! Draws the mascot to PNG files without a window, to look at outfits, gestures
//! and motion frame by frame (a virtual clock, 60 frames a second):
//!
//!     cargo run --release -p punibot-mascot --example render -- <out dir> <what> [height] [outfit ...]
//!
//! what: `poses` (a sheet of every gesture, talking and moods, and
//! `<outfit>-thumb.png` for Settings), `change` (every frame of the first 0.4 s
//! of each change of gesture), `dance` (a sheet, 4 pictures per beat), or
//! `film` (`<outfit>-film/0000.png ...`, 30 a second: gestures, then the dance).

use punibot_mascot::{gesture, DecodedLayer, Expression, Gesture, LoadedRigData, MascotCore, MascotInput, MascotPhrases, Outfit};
use std::time::Duration;

struct Tex {
    w: usize,
    h: usize,
    rgba: Vec<u8>,
}

struct Canvas {
    w: usize,
    h: usize,
    px: Vec<[f32; 4]>,
}

impl Canvas {
    fn new(w: usize, h: usize, bg: [f32; 4]) -> Self {
        Self { w, h, px: vec![bg; w * h] }
    }

    /// One textured triangle: bilinear sampling, premultiplied "over".
    fn tri(&mut self, p: [[f32; 2]; 3], uv: [[f32; 2]; 3], tex: &Tex, tint: [u8; 4]) {
        let area = (p[1][0] - p[0][0]) * (p[2][1] - p[0][1]) - (p[2][0] - p[0][0]) * (p[1][1] - p[0][1]);
        if area.abs() < 1e-6 {
            return;
        }
        let min = |k: usize| p.iter().map(|v| v[k]).fold(f32::INFINITY, f32::min).floor().max(0.0) as usize;
        let max = |k: usize, lim: usize| (p.iter().map(|v| v[k]).fold(0.0, f32::max).ceil() as usize).min(lim);
        for y in min(1)..max(1, self.h) {
            for x in min(0)..max(0, self.w) {
                let q = [x as f32 + 0.5, y as f32 + 0.5];
                let edge = |a: [f32; 2], b: [f32; 2]| ((b[0] - a[0]) * (q[1] - a[1]) - (b[1] - a[1]) * (q[0] - a[0])) / area;
                let w = [edge(p[1], p[2]), edge(p[2], p[0]), edge(p[0], p[1])];
                if w.iter().any(|&v| v <= 0.0) {
                    continue;
                }
                let u = (w[0] * uv[0][0] + w[1] * uv[1][0] + w[2] * uv[2][0]) * tex.w as f32 - 0.5;
                let v = (w[0] * uv[0][1] + w[1] * uv[1][1] + w[2] * uv[2][1]) * tex.h as f32 - 0.5;
                let (fx, fy) = (u - u.floor(), v - v.floor());
                let mut s = [0.0f32; 4];
                for (dx, dy, k) in [(0, 0, (1.0 - fx) * (1.0 - fy)), (1, 0, fx * (1.0 - fy)), (0, 1, (1.0 - fx) * fy), (1, 1, fx * fy)] {
                    let sx = (u.floor() as i64 + dx).clamp(0, tex.w as i64 - 1) as usize;
                    let sy = (v.floor() as i64 + dy).clamp(0, tex.h as i64 - 1) as usize;
                    let t = &tex.rgba[(sy * tex.w + sx) * 4..][..4];
                    let a = t[3] as f32 / 255.0 * k;
                    for c in 0..3 {
                        s[c] += t[c] as f32 / 255.0 * a;
                    }
                    s[3] += a;
                }
                let ta = tint[3] as f32 / 255.0;
                let d = &mut self.px[y * self.w + x];
                let sa = s[3] * ta;
                for c in 0..3 {
                    d[c] = s[c] * (tint[c] as f32 / 255.0) * ta + d[c] * (1.0 - sa);
                }
                d[3] = sa + d[3] * (1.0 - sa);
            }
        }
    }

    fn save(&self, path: &str) {
        let bytes = self
            .px
            .iter()
            .flat_map(|p| {
                let a = p[3].max(1e-5);
                [(p[0] / a * 255.0) as u8, (p[1] / a * 255.0) as u8, (p[2] / a * 255.0) as u8, (p[3] * 255.0).round() as u8]
            })
            .collect();
        image::RgbaImage::from_raw(self.w as u32, self.h as u32, bytes).unwrap().save(path).unwrap();
    }
}

/// Pictures side by side, `cols` in a row.
fn sheet(shots: &[Canvas], cols: usize) -> Canvas {
    let (w, h) = (shots[0].w, shots[0].h);
    let mut s = Canvas::new(w * cols.min(shots.len()), h * shots.len().div_ceil(cols), [1.0; 4]);
    for (i, o) in shots.iter().enumerate() {
        let (x0, y0) = ((i % cols) * w, (i / cols) * h);
        for y in 0..h {
            let at = (y0 + y) * s.w + x0;
            s.px[at..at + w].copy_from_slice(&o.px[y * w..(y + 1) * w]);
        }
    }
    s
}

const BG: [f32; 4] = [0.93, 0.92, 0.90, 1.0];

struct Stage {
    core: MascotCore,
    tex: Vec<Tex>,
    h: usize,
    /// Seconds on her clock.
    t: f64,
}

impl Stage {
    fn new(outfit: Outfit, h: usize) -> Self {
        let mut data = LoadedRigData::decode(outfit).expect("the outfit must decode");
        let boxes: Vec<[f32; 4]> = data.manifest.layers.iter().map(|l| l.bbox).collect();
        let tex = data
            .layers
            .iter_mut()
            .zip(boxes)
            .map(|(l, b): (&mut DecodedLayer, _)| {
                // About the size it is drawn at, as the real renderers do.
                let want = ((b[3] - b[1]) * h as f32 * 1.4).ceil().max(8.0);
                let k = (want / l.height as f32).min(1.0);
                let (w, hh) = (((l.width as f32 * k) as u32).max(1), ((l.height as f32 * k) as u32).max(1));
                let rgba = punibot_mascot::resample_rgba(&std::mem::take(&mut l.rgba), l.width, l.height, w, hh);
                Tex { w: w as usize, h: hh as usize, rgba }
            })
            .collect();
        let mut s = Self { core: MascotCore::from_decoded(data), tex, h, t: 0.0 };
        s.core.set_clock(s.core.born());
        s
    }

    fn frame(&mut self, input: MascotInput) {
        self.t += 1.0 / 60.0;
        self.core.set_clock(self.core.born() + Duration::from_secs_f64(self.t));
        self.core.tick(input, None, false, false, &MascotPhrases::VI);
    }

    fn run(&mut self, secs: f32, input: MascotInput) {
        for _ in 0..(secs * 60.0).round() as usize {
            self.frame(input);
        }
    }

    fn pose(&mut self, g: Gesture, secs: f32) {
        self.core.hold_gesture(g, Duration::from_secs(30));
        self.run(secs, MascotInput::default());
    }

    fn draw(&self, bg: [f32; 4]) -> Canvas {
        let h = self.h;
        let margin = h as f32 / 9.0;
        let mut c = Canvas::new((h as f32 * self.core.manifest.aspect + margin) as usize, h + h / 12, bg);
        let half = h as f32 * 0.5;
        let cx = (h as f32 * self.core.manifest.aspect + margin) * 0.5;
        let cy = half + h as f32 / 12.0;
        for cmd in self.core.build_draw_list(h as f32).cmds {
            let g = &self.core.geometries[cmd.layer_idx];
            let at = |i: u32| {
                let d = g.deformed[i as usize];
                [cx + d[0] * half + cmd.offset_px[0], cy - d[1] * half + cmd.offset_px[1]]
            };
            let uv = |i: u32| [g.verts[i as usize].u, g.verts[i as usize].v];
            for t in g.indices.chunks_exact(3) {
                c.tri([at(t[0]), at(t[1]), at(t[2])], [uv(t[0]), uv(t[1]), uv(t[2])], &self.tex[cmd.layer_idx], cmd.tint);
            }
        }
        c
    }
}

fn poses(out: &str, outfit: Outfit, h: usize) {
    let mut s = Stage::new(outfit, h);
    s.run(3.0, MascotInput::default());
    let mut shots = Vec::new();
    for g in [Gesture::Rest].into_iter().chain(Gesture::POSES) {
        s.pose(g, 1.1);
        shots.push(s.draw(BG));
    }
    sheet(&shots, 8).save(&format!("{out}/{}-poses.png", outfit.id()));
    s.core.hold_gesture(Gesture::Rest, Duration::from_millis(1));
    let talking = MascotInput { speaking: true, speech_level: 0.5, ..Default::default() };
    let mut shots = Vec::new();
    s.run(0.2, talking);
    for _ in 0..6 {
        s.run(1.5, talking);
        shots.push(s.draw(BG));
    }
    s.core.manual_expr = Some(Expression::Angry);
    s.run(1.2, MascotInput::default());
    shots.push(s.draw(BG));
    s.core.manual_expr = None;
    s.core.trigger_dizzy(&MascotPhrases::VI);
    s.run(1.2, MascotInput::default());
    shots.push(s.draw(BG));
    sheet(&shots, 8).save(&format!("{out}/{}-talk.png", outfit.id()));
    let mut s = Stage::new(outfit, 480);
    s.run(3.0, MascotInput::default());
    s.pose(Gesture::Wave, 1.2);
    s.draw([0.0; 4]).save(&format!("{out}/{}-thumb.png", outfit.id()));
}

fn change(out: &str, outfit: Outfit, h: usize) {
    use Gesture::*;
    let mut s = Stage::new(outfit, h);
    s.run(3.0, MascotInput::default());
    s.pose(Rest, 0.8);
    let mut shots = Vec::new();
    for g in [Wave, Heart, Cheer, Think, Shy, Point, Hips, Rest] {
        s.core.hold_gesture(g, Duration::from_secs(30));
        for i in 0..24 {
            s.frame(MascotInput::default());
            if i % 2 == 1 {
                shots.push(s.draw(BG));
            }
        }
        s.run(0.9, MascotInput::default());
    }
    sheet(&shots, 12).save(&format!("{out}/{}-change.png", outfit.id()));
}

fn dance(out: &str, outfit: Outfit, h: usize) {
    let mut s = Stage::new(outfit, h);
    s.run(3.0, MascotInput::default());
    s.core.trigger_dance(&MascotPhrases::VI);
    let mut shots = Vec::new();
    let step = gesture::BEAT * 60.0 / 4.0;
    let mut next = 0.0;
    for i in 0..(gesture::DANCE_BEATS * gesture::BEAT * 60.0) as usize {
        s.frame(MascotInput::default());
        if i as f32 >= next {
            shots.push(s.draw(BG));
            next += step;
        }
    }
    sheet(&shots, 16).save(&format!("{out}/{}-dance.png", outfit.id()));
}

fn film(out: &str, outfit: Outfit, h: usize) {
    let dir = format!("{out}/{}-film", outfit.id());
    std::fs::create_dir_all(&dir).unwrap();
    let mut s = Stage::new(outfit, h);
    s.run(3.2, MascotInput::default());
    let mut n = 0;
    let mut shoot = |s: &mut Stage, secs: f32| {
        for i in 0..(secs * 60.0) as usize {
            s.frame(MascotInput::default());
            if i % 2 == 0 {
                s.draw(BG).save(&format!("{dir}/{n:04}.png"));
                n += 1;
            }
        }
    };
    for g in [Gesture::Wave, Gesture::Point, Gesture::Think, Gesture::Cheer, Gesture::Shy, Gesture::Hips, Gesture::Heart] {
        s.core.hold_gesture(g, Duration::from_secs(30));
        shoot(&mut s, 1.9);
    }
    s.core.trigger_dance(&MascotPhrases::VI);
    shoot(&mut s, gesture::DANCE_BEATS * gesture::BEAT + 0.6);
    println!("{dir}: {n} pictures");
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let out = args.first().map(String::as_str).unwrap_or(".");
    let what = args.get(1).map(String::as_str).unwrap_or("poses");
    let h: usize = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(820);
    let want: Vec<&str> = args.iter().skip(3).map(String::as_str).collect();
    for outfit in Outfit::ALL.into_iter().filter(|o| want.is_empty() || want.contains(&o.id())) {
        match what {
            "change" => change(out, outfit, h),
            "dance" => dance(out, outfit, h),
            "film" => film(out, outfit, h),
            _ => poses(out, outfit, h),
        }
    }
}
