//! Knows "Hey PUNI" by the user's own voice.
//!
//! A recognizer made for English does not understand everybody. But a person
//! says the same two words much the same way each time, so a few calls are
//! enough to know the next one: [`Print`] describes how a piece of speech
//! sounds, every 10 ms (the shape of its spectrum, without its loudness and
//! without what the microphone adds), and [`Print::distance`] lays one over
//! the other, stretching time where needed (dynamic time warping). Calls of
//! one voice lie 0.5 to 0.8 apart, anything else 0.85 and more. Only these
//! descriptions are kept, no sound.

use serde::{Deserialize, Serialize};

use crate::clean::bands;

/// Numbers per 10 ms: 12 cepstra, how they change, and the loudness.
const WIDTH: usize = 25;
const CEPSTRA: usize = 12;
/// The call may begin this much later than the speech (10 ms steps).
const SLACK: usize = 12;
/// What a step that stretches time costs.
const STRETCH: f32 = 0.15;
/// Stored numbers are 1/40 apart.
const SCALE: f32 = 40.0;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Print(Vec<i8>);

impl Print {
    /// How this speech sounds. It begins with the first sample and has its
    /// pauses closed; `None` when it is too short for two words.
    pub fn of(speech: &[i16]) -> Option<Self> {
        let logs = bands(speech);
        if logs.len() < 30 {
            return None;
        }
        let n = logs[0].len();
        let top = logs.iter().flatten().copied().fold(f32::MIN, f32::max) - 9.0;
        let loud: Vec<f32> = logs.iter().map(|l| l.iter().map(|v| v.max(top)).sum::<f32>() / n as f32).collect();
        let max = loud.iter().copied().fold(f32::MIN, f32::max);
        let mut cep: Vec<[f32; CEPSTRA]> = logs
            .iter()
            .map(|l| {
                let mut c = [0f32; CEPSTRA];
                for (k, c) in c.iter_mut().enumerate() {
                    *c = l.iter().enumerate().map(|(b, v)| v.max(top) * (std::f32::consts::PI / n as f32 * (b as f32 + 0.5) * (k + 1) as f32).cos()).sum::<f32>() / n as f32;
                }
                c
            })
            .collect();
        // The voice's average goes: it is the microphone and the room.
        let voiced: Vec<usize> = (0..cep.len()).filter(|&i| loud[i] > max - 6.0).collect();
        let mut mean = [0f32; CEPSTRA];
        for &i in &voiced {
            for k in 0..CEPSTRA {
                mean[k] += cep[i][k] / voiced.len() as f32;
            }
        }
        for c in &mut cep {
            for k in 0..CEPSTRA {
                c[k] -= mean[k];
            }
        }
        let mut out = Vec::with_capacity(cep.len() * WIDTH);
        let mut put = |v: f32| out.push((v * SCALE).round().clamp(-127.0, 127.0) as i8);
        for i in 0..cep.len() {
            cep[i].iter().for_each(|v| put(*v));
            for k in 0..CEPSTRA {
                let change = if i >= 2 && i + 2 < cep.len() { (cep[i + 2][k] - cep[i - 2][k]) / 2.0 } else { 0.0 };
                put(change * 0.7);
            }
            put((loud[i] - max) * 0.12);
        }
        Some(Self(out))
    }

    /// Length in 10 ms steps.
    pub fn len(&self) -> usize {
        self.0.len() / WIDTH
    }

    fn at(&self, i: usize) -> &[i8] {
        &self.0[i * WIDTH..(i + 1) * WIDTH]
    }

    /// How far this call is from the beginning of `speech` (which may go on
    /// after it), and where in it the call ends (10 ms steps).
    pub fn distance(&self, speech: &Print) -> (f32, usize) {
        let (n, m) = (self.len(), speech.len());
        let apart = |i: usize, j: usize| {
            let sum: i32 = self.at(i).iter().zip(speech.at(j)).map(|(a, b)| (*a as i32 - *b as i32).pow(2)).sum();
            (sum as f32).sqrt() / SCALE
        };
        let mut row: Vec<f32> = (0..m).map(|j| if j < SLACK { apart(0, j) } else { f32::MAX }).collect();
        let mut next = vec![f32::MAX; m];
        for i in 1..n {
            for j in 0..m {
                let mut best = row[j] + STRETCH;
                if j > 0 {
                    best = best.min(row[j - 1]);
                }
                if j > 1 {
                    best = best.min(row[j - 2] + STRETCH);
                }
                next[j] = if best < 1e6 { best + apart(i, j) } else { f32::MAX };
            }
            std::mem::swap(&mut row, &mut next);
        }
        let (end, sum) = row.iter().enumerate().min_by(|a, b| a.1.total_cmp(b.1)).map(|(j, s)| (j, *s)).unwrap_or((0, f32::MAX));
        (if sum < 1e6 { sum / n.max(1) as f32 } else { f32::MAX }, end)
    }
}

/// The closest of the known calls to this speech: its distance, and where the call ends.
pub fn closest(known: &[Print], speech: &Print) -> Option<(f32, usize)> {
    known.iter().map(|k| k.distance(speech)).min_by(|a, b| a.0.total_cmp(&b.0))
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Vowels as two formants over a buzz of the voice's pitch.
    fn say(vowels: &[(f32, f32, f32)], pitch: f32, speed: f32) -> Vec<i16> {
        let mut out = Vec::new();
        for &(f1, f2, secs) in vowels {
            let n = (secs * speed * 16_000.0) as usize;
            out.extend((0..n).map(|i| {
                let t = i as f32 / 16_000.0;
                let v: f32 = (1..28)
                    .map(|h| {
                        let f = h as f32 * pitch;
                        let gain = |c: f32| 1.0 / (1.0 + ((f - c) / 120.0).powi(2));
                        (gain(f1) + gain(f2) * 0.6) * (f * t * std::f32::consts::TAU).sin()
                    })
                    .sum();
                (v * 2500.0) as i16
            }));
        }
        out
    }

    const CALL: &[(f32, f32, f32)] = &[(450.0, 2000.0, 0.2), (330.0, 800.0, 0.18), (300.0, 2400.0, 0.22)];

    #[test]
    fn the_same_words_are_close_and_others_are_not() {
        let known = Print::of(&say(CALL, 120.0, 1.0)).unwrap();
        let (again, end) = known.distance(&Print::of(&say(CALL, 128.0, 1.2)).unwrap());
        let other = known.distance(&Print::of(&say(&[(700.0, 1200.0, 0.2), (300.0, 2400.0, 0.2), (450.0, 1000.0, 0.2)], 120.0, 1.0)).unwrap()).0;
        assert!(again < 0.6 * other, "again {again}, other {other}");
        assert!(end > 60, "{end}");
        // More words behind it do not matter, and the end is still found.
        let mut more = say(CALL, 120.0, 1.0);
        let len = more.len() / 160;
        more.extend(say(&[(700.0, 1200.0, 0.3), (450.0, 1000.0, 0.3)], 120.0, 1.0));
        let (far, end) = known.distance(&Print::of(&more).unwrap());
        assert!(far < 0.75 * other && end.abs_diff(len) < 12, "{far} {other} {end} {len}");
        assert!(Print::of(&[0; 2000]).is_none());
    }

    #[test]
    fn it_is_kept_small() {
        let p = Print::of(&say(CALL, 120.0, 1.0)).unwrap();
        let json = serde_json::to_string(&p).unwrap();
        assert!(json.len() < 12_000, "{}", json.len());
        assert_eq!(serde_json::from_str::<Print>(&json).unwrap(), p);
    }
}
