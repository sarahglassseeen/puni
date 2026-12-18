//! Cleans up microphone sound before it is recognized: rumble and steady noise
//! (a fan, hiss, hum) out, the voice at a level recognizers like.

use std::f32::consts::PI;

const N: usize = 512;
const HOP: usize = 128;

/// Takes out what lies below a voice: the offset and the rumble of cheap
/// microphones, which can be stronger than the voice and spoil every measure of
/// loudness. A second-order high-pass at 90 Hz for 16 kHz sound.
#[derive(Debug, Clone, Default)]
pub struct HighPass {
    x: [f32; 2],
    y: [f32; 2],
    begun: bool,
}

impl HighPass {
    pub fn run(&mut self, samples: &[i16]) -> Vec<i16> {
        // Butterworth, from the usual bilinear design.
        let w = (PI * 90.0 / 16_000.0).tan();
        let n = 1.0 / (1.0 + std::f32::consts::SQRT_2 * w + w * w);
        let (a1, a2) = (2.0 * n * (w * w - 1.0), n * (1.0 - std::f32::consts::SQRT_2 * w + w * w));
        if let (false, Some(&first)) = (self.begun, samples.first()) {
            // Begin at the offset, not with a jump to it.
            self.x = [first as f32; 2];
            self.begun = true;
        }
        samples
            .iter()
            .map(|&s| {
                let s = s as f32;
                let y = n * (s - 2.0 * self.x[0] + self.x[1]) - a1 * self.y[0] - a2 * self.y[1];
                self.x = [s, self.x[0]];
                self.y = [y, self.y[0]];
                y.round().clamp(-32_768.0, 32_767.0) as i16
            })
            .collect()
    }
}

/// In-place radix-2 FFT of `N` complex numbers (`inverse` without the 1/N).
fn fft(re: &mut [f32; N], im: &mut [f32; N], inverse: bool) {
    let mut j = 0;
    for i in 1..N {
        let mut bit = N >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j |= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }
    let mut len = 2;
    while len <= N {
        let angle = if inverse { 2.0 * PI } else { -2.0 * PI } / len as f32;
        let (ws, wc) = angle.sin_cos();
        for start in (0..N).step_by(len) {
            let (mut cr, mut ci) = (1.0f32, 0.0f32);
            for k in start..start + len / 2 {
                let m = k + len / 2;
                let (tr, ti) = (re[m] * cr - im[m] * ci, re[m] * ci + im[m] * cr);
                re[m] = re[k] - tr;
                im[m] = im[k] - ti;
                re[k] += tr;
                im[k] += ti;
                (cr, ci) = (cr * wc - ci * ws, cr * ws + ci * wc);
            }
        }
        len <<= 1;
    }
}

/// The spectrum of the sound every 10 ms in 24 bands as wide as the ear's
/// (120 Hz to 6 kHz), as natural logarithms of their power.
pub fn bands(x: &[i16]) -> Vec<[f32; 24]> {
    const WINDOW: usize = 400;
    let mel = |f: f32| 1127.0 * (1.0 + f / 700.0).ln();
    let edge: Vec<f32> = (0..26).map(|i| 700.0 * (((mel(120.0) + (mel(6000.0) - mel(120.0)) * i as f32 / 25.0) / 1127.0).exp() - 1.0)).collect();
    let weight = |b: usize, f: f32| ((f - edge[b]) / (edge[b + 1] - edge[b])).min((edge[b + 2] - f) / (edge[b + 2] - edge[b + 1])).max(0.0);
    let weights: Vec<Vec<(usize, f32)>> = (0..24).map(|b| (0..=N / 2).map(|k| (k, weight(b, k as f32 * 16_000.0 / N as f32))).filter(|(_, w)| *w > 0.0).collect()).collect();
    let frames = if x.len() < WINDOW { 0 } else { (x.len() - WINDOW) / 160 + 1 };
    (0..frames)
        .map(|f| {
            let (mut re, mut im) = ([0f32; N], [0f32; N]);
            for i in 0..WINDOW {
                let at = f * 160 + i;
                // Brightened a little, as high sounds are weaker.
                let before = if at > 0 { x[at - 1] as f32 } else { x[0] as f32 };
                re[i] = (x[at] as f32 - 0.97 * before) * (0.5 - 0.5 * (2.0 * PI * i as f32 / (WINDOW - 1) as f32).cos());
            }
            fft(&mut re, &mut im, false);
            let mut out = [0f32; 24];
            for (b, o) in out.iter_mut().enumerate() {
                *o = (weights[b].iter().map(|&(k, w)| (re[k] * re[k] + im[k] * im[k]) * w).sum::<f32>() + 1.0).ln();
            }
            out
        })
        .collect()
}

/// Shortens every pause inside the speech to 50 ms. Also where (in the new
/// sound) something was cut and how much, to find the old places again
/// ([`before_cuts`]). `from`: the speech begins here, the room before it stays.
pub fn close_pauses(x: &[i16], from: usize) -> (Vec<i16>, Vec<(usize, usize)>) {
    const STEP: usize = 160;
    const KEEP: usize = 5;
    let level: Vec<f32> = x.chunks(STEP).map(|c| 10.0 * (c.iter().map(|&s| (s as f32).powi(2)).sum::<f32>() / c.len() as f32 + 1.0).log10()).collect();
    let first = from / STEP;
    let loud = level.iter().skip(first).fold(f32::MIN, |a, b| a.max(*b));
    let quiet = |i: usize| level[i] < loud - 22.0;
    let (mut out, mut cuts) = (Vec::with_capacity(x.len()), Vec::new());
    let mut i = 0;
    while i < level.len() {
        let run = if i >= first { (i..level.len()).take_while(|&k| quiet(k)).count() } else { 0 };
        let keep = if run > KEEP + 3 { KEEP } else { run.max(1) };
        out.extend_from_slice(&x[i * STEP..((i + keep) * STEP).min(x.len())]);
        if run > keep {
            cuts.push((out.len(), (run - keep) * STEP));
        }
        i += run.max(keep);
    }
    (out, cuts)
}

/// Where a place in the shortened sound was before [`close_pauses`].
pub fn before_cuts(at: usize, cuts: &[(usize, usize)]) -> usize {
    at + cuts.iter().filter(|(p, _)| *p < at).map(|(_, n)| n).sum::<usize>()
}

/// How a sound goes, every 10 ms: its loudness (dB), and how bright it is:
/// the power where the second formant of "i" lies (1.7 to 3.4 kHz) against
/// that of the first formants (200 to 900 Hz), in dB. "ee" is bright, "oo" is dark.
pub fn shape(x: &[i16]) -> Vec<(f32, f32)> {
    const STEP: usize = 160;
    let bin = |hz: usize| hz * N / 16_000;
    (0..x.len().saturating_sub(N / 2) / STEP)
        .map(|f| {
            let (mut re, mut im) = ([0f32; N], [0f32; N]);
            for i in 0..N {
                let w = 0.5 - 0.5 * (2.0 * PI * i as f32 / N as f32).cos();
                re[i] = x.get(f * STEP + i).copied().unwrap_or(0) as f32 * w;
            }
            fft(&mut re, &mut im, false);
            let power = |a: usize, b: usize| (bin(a)..bin(b)).map(|k| re[k] * re[k] + im[k] * im[k]).sum::<f32>() + 1.0;
            (10.0 * power(120, 4000).log10(), 10.0 * (power(1700, 3400) / power(200, 900)).log10())
        })
        .collect()
}

/// Loudness (RMS) of the louder parts: the 90th percentile of 20 ms pieces.
pub fn speech_level(x: &[i16]) -> f32 {
    let mut e: Vec<f32> = x.chunks(320).map(|c| (c.iter().map(|&s| (s as f32).powi(2)).sum::<f32>() / c.len() as f32).sqrt()).collect();
    if e.is_empty() {
        return 0.0;
    }
    e.sort_by(f32::total_cmp);
    e[(e.len() * 9 / 10).min(e.len() - 1)]
}

/// Brings the louder parts to `level` (RMS, full scale 32768), without clipping the peaks.
pub fn set_level(x: &mut [i16], level: f32) {
    let now = speech_level(x);
    let peak = x.iter().map(|s| s.unsigned_abs()).max().unwrap_or(0) as f32;
    if now < 1.0 || peak < 1.0 {
        return;
    }
    let gain = (level / now).clamp(0.25, 60.0).min(31_000.0 / peak);
    for s in x {
        *s = (*s as f32 * gain) as i16;
    }
}

/// Takes steady noise out of 16 kHz speech. The noise is what the quietest
/// quarter of the sound has in each band, so some of it must be without a voice.
pub fn denoise(x: &[i16]) -> Vec<i16> {
    if x.len() < N * 4 {
        return x.to_vec();
    }
    let window: Vec<f32> = (0..N).map(|i| (0.5 - 0.5 * (2.0 * PI * i as f32 / N as f32).cos()).sqrt()).collect();
    let padded = x.len() + 2 * N;
    let at = |i: usize| if i < N || i >= N + x.len() { 0.0 } else { x[i - N] as f32 };
    let frames = (padded - N) / HOP + 1;
    let bins = N / 2 + 1;
    let mut spectra: Vec<([f32; N], [f32; N])> = Vec::with_capacity(frames);
    let mut power = vec![[0f32; N / 2 + 1]; frames];
    for (f, p) in power.iter_mut().enumerate() {
        let (mut re, mut im) = ([0f32; N], [0f32; N]);
        for i in 0..N {
            re[i] = at(f * HOP + i) * window[i];
        }
        fft(&mut re, &mut im, false);
        for b in 0..bins {
            p[b] = re[b] * re[b] + im[b] * im[b];
        }
        spectra.push((re, im));
    }
    // Whole frames only (the padding is silent) for the noise estimate.
    let inner = N / HOP..frames - N / HOP;
    let mut order: Vec<usize> = inner.collect();
    if order.len() < 8 {
        return x.to_vec();
    }
    let total = |f: usize| power[f].iter().skip(3).sum::<f32>();
    order.sort_by(|a, b| total(*a).total_cmp(&total(*b)));
    let quiet = &order[..(order.len() / 4).max(4)];
    let mut noise = [0f32; N / 2 + 1];
    for &f in quiet {
        for b in 0..bins {
            noise[b] += power[f][b] / quiet.len() as f32;
        }
    }
    // Decision-directed Wiener filter: smooth in time, so it does not warble.
    let mut kept = [0f32; N / 2 + 1];
    let mut out = vec![0f32; padded];
    for (f, (re, im)) in spectra.iter_mut().enumerate() {
        let mut gain = [0f32; N / 2 + 1];
        for b in 0..bins {
            let n = noise[b] * 1.5 + 1.0;
            let snr = 0.94 * kept[b] + 0.06 * (power[f][b] / n - 1.0).max(0.0);
            // Below 80 Hz there is no voice, only rumble.
            let low = if b < 3 { 0.02 } else { 1.0 };
            gain[b] = (snr / (1.0 + snr)).max(0.08) * low;
            kept[b] = gain[b] * gain[b] * power[f][b] / n;
        }
        for i in 0..N {
            let g = gain[if i < bins { i } else { N - i }];
            re[i] *= g;
            im[i] *= g;
        }
        fft(re, im, true);
        for i in 0..N {
            // The windows of four overlapping frames add up to 2.
            out[f * HOP + i] += re[i] * window[i] / (2.0 * N as f32);
        }
    }
    out[N..N + x.len()].iter().map(|s| s.clamp(-32_768.0, 32_767.0) as i16).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rms(x: &[i16]) -> f32 {
        (x.iter().map(|&s| (s as f32).powi(2)).sum::<f32>() / x.len() as f32).sqrt()
    }

    #[test]
    fn noise_goes_and_the_voice_stays() {
        // A second of hiss, then a 440 Hz tone over the hiss.
        let mut seed = 1u32;
        let mut hiss = || {
            seed = seed.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
            ((seed >> 16) as f32 / 65_536.0 - 0.5) * 1200.0
        };
        let x: Vec<i16> = (0..32_000)
            .map(|i| {
                let tone = if i >= 16_000 { (i as f32 * 440.0 * 2.0 * PI / 16_000.0).sin() * 6000.0 } else { 0.0 };
                (tone + hiss()) as i16
            })
            .collect();
        let y = denoise(&x);
        assert_eq!(y.len(), x.len());
        assert!(rms(&y[2000..14_000]) < rms(&x[2000..14_000]) * 0.2, "hiss {} -> {}", rms(&x[2000..14_000]), rms(&y[2000..14_000]));
        assert!((rms(&y[18_000..30_000]) / 4243.0 - 1.0).abs() < 0.08, "the tone keeps its level: {}", rms(&y[18_000..30_000]));
        assert_eq!(denoise(&x[..500]).len(), 500);
    }

    #[test]
    fn offset_and_rumble_go_and_the_voice_stays() {
        let mut hp = HighPass::default();
        let sound = |hz: f32, strength: f32, offset: f32| -> Vec<i16> { (0..16_000).map(|i| ((i as f32 * hz * 2.0 * PI / 16_000.0).sin() * strength + offset) as i16).collect() };
        assert!(rms(&hp.run(&sound(20.0, 900.0, 400.0))[4000..]) < 60.0);
        let mut hp = HighPass::default();
        let kept = rms(&hp.run(&sound(220.0, 1000.0, 400.0))[4000..]);
        assert!((kept / 707.0 - 1.0).abs() < 0.05, "{kept}");
        // In pieces it is the same.
        let (mut a, mut b) = (HighPass::default(), HighPass::default());
        let x = sound(300.0, 500.0, -200.0);
        assert_eq!(a.run(&x), x.chunks(333).flat_map(|c| b.run(c)).collect::<Vec<_>>());
    }

    #[test]
    fn pauses_are_closed_and_places_found_again() {
        let tone = |n: usize| (0..n).map(|i| ((i as f32 * 0.3).sin() * 4000.0) as i16);
        // 0.2 s of room, a word, 0.5 s of nothing, a word, 0.3 s of nothing.
        let x: Vec<i16> = std::iter::repeat_n(2, 3200).chain(tone(3200)).chain(std::iter::repeat_n(2, 8000)).chain(tone(3200)).chain(std::iter::repeat_n(2, 4800)).collect();
        let (y, cuts) = close_pauses(&x, 3200);
        assert_eq!(cuts.len(), 2);
        assert_eq!(y.len(), 3200 + 3200 + 800 + 3200 + 800);
        // The second word's end.
        assert_eq!(before_cuts(3200 + 3200 + 800 + 3200, &cuts), 3200 + 3200 + 8000 + 3200);
        assert_eq!(before_cuts(5000, &cuts), 5000);
    }

    #[test]
    fn level_is_set_without_clipping() {
        let mut x: Vec<i16> = (0..16_000).map(|i| ((i as f32 * 0.2).sin() * 90.0) as i16).collect();
        set_level(&mut x, 3500.0);
        assert!((speech_level(&x) / 3500.0 - 1.0).abs() < 0.05);
        let mut spiky = vec![10i16; 8000];
        spiky[4000] = 16_000;
        set_level(&mut spiky, 3500.0);
        assert!(spiky.iter().all(|s| s.unsigned_abs() <= 31_000));
        set_level(&mut [], 3500.0);
    }
}
