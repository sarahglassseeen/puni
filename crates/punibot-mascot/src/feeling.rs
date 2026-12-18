//! What she feels.
//!
//! The AI that answers decides it: the name of a mood (and, if it likes, a
//! gesture) travels with the words, and the host hands it to
//! [`crate::MascotCore::feel`] when those words are said. Here a mood gets its
//! face, the gestures that may go with it, and what she does with it later,
//! while nothing happens.

use crate::gesture::Gesture;
use crate::Expression;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mood {
    Calm,
    Happy,
    Wink,
    Love,
    Shy,
    Proud,
    Pout,
    Angry,
    Sad,
    Surprised,
    Excited,
    Thinking,
    Sleepy,
    Dizzy,
}

/// Something she does with her body.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Move {
    Gesture(Gesture),
    Dance,
}

/// Something small she does on her own while nothing happens.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum IdleAct {
    LookAround,
    Gesture(Gesture, f32),
    Face(Mood, f32),
    Dance,
}

impl Mood {
    pub const ALL: [(&'static str, Mood); 14] = [
        ("calm", Mood::Calm),
        ("happy", Mood::Happy),
        ("wink", Mood::Wink),
        ("love", Mood::Love),
        ("shy", Mood::Shy),
        ("proud", Mood::Proud),
        ("pout", Mood::Pout),
        ("angry", Mood::Angry),
        ("sad", Mood::Sad),
        ("surprised", Mood::Surprised),
        ("excited", Mood::Excited),
        ("thinking", Mood::Thinking),
        ("sleepy", Mood::Sleepy),
        ("dizzy", Mood::Dizzy),
    ];

    /// The mood with this name; models also use close synonyms.
    pub fn from_name(name: &str) -> Option<Self> {
        let n = name.trim().to_ascii_lowercase();
        if let Some((_, m)) = Self::ALL.iter().find(|(k, _)| *k == n) {
            return Some(*m);
        }
        Some(match n.as_str() {
            "neutral" | "normal" | "relaxed" | "serious" => Mood::Calm,
            "joy" | "cheerful" | "smile" | "warm" | "friendly" | "grateful" => Mood::Happy,
            "playful" | "teasing" | "cheeky" | "mischievous" => Mood::Wink,
            "loving" | "affectionate" | "caring" | "heart" => Mood::Love,
            "embarrassed" | "blush" | "bashful" => Mood::Shy,
            "smug" | "confident" => Mood::Proud,
            "annoyed" | "sulky" | "grumpy" | "disappointed" => Mood::Pout,
            "mad" | "upset" => Mood::Angry,
            "sorry" | "apologetic" | "teary" | "worried" | "empathetic" | "sympathetic" | "concerned" => Mood::Sad,
            "shocked" | "amazed" | "astonished" => Mood::Surprised,
            "thrilled" | "proud_excited" | "celebrating" | "energetic" => Mood::Excited,
            "curious" | "focused" | "pensive" | "confused" | "unsure" => Mood::Thinking,
            "tired" | "bored" => Mood::Sleepy,
            _ => return None,
        })
    }

    pub fn face(self) -> Expression {
        match self {
            Mood::Calm => Expression::Normal,
            Mood::Happy => Expression::Happy,
            Mood::Wink => Expression::Wink,
            Mood::Love => Expression::Love,
            Mood::Shy => Expression::Blush,
            Mood::Proud => Expression::Smug,
            Mood::Pout => Expression::Pout,
            Mood::Angry => Expression::Angry,
            Mood::Sad => Expression::Teary,
            Mood::Surprised => Expression::Surprised,
            Mood::Excited => Expression::Excited,
            Mood::Thinking => Expression::Thinking,
            Mood::Sleepy => Expression::Sleepy,
            Mood::Dizzy => Expression::Dizzy,
        }
    }

    /// Gestures that may go with the mood when the AI names none, taken in
    /// turn. `None`: the face alone, the hands go on talking.
    pub(crate) fn gestures(self) -> &'static [Option<Gesture>] {
        use Gesture::*;
        match self {
            Mood::Calm | Mood::Sleepy | Mood::Dizzy => &[None],
            Mood::Happy => &[None, Some(Hips), None, Some(Point)],
            Mood::Wink => &[Some(Point), None, Some(Hips)],
            Mood::Love => &[Some(Heart)],
            Mood::Shy => &[Some(Shy)],
            Mood::Proud => &[Some(Hips)],
            Mood::Pout | Mood::Angry => &[Some(Hips), None],
            Mood::Sad => &[Some(Shy), None],
            Mood::Surprised => &[None],
            Mood::Excited => &[Some(Cheer), None, Some(Hips)],
            Mood::Thinking => &[Some(Think)],
        }
    }

    /// How lively the mood is: how hard ears, hair and tail jump when it comes (-1..1).
    pub(crate) fn energy(self) -> f32 {
        match self {
            Mood::Excited | Mood::Surprised => 1.0,
            Mood::Love | Mood::Happy | Mood::Wink | Mood::Proud => 0.6,
            Mood::Angry => 0.5,
            Mood::Calm | Mood::Thinking | Mood::Dizzy => 0.15,
            Mood::Shy | Mood::Pout => -0.3,
            Mood::Sad | Mood::Sleepy => -0.7,
        }
    }

    /// What she does on her own while this mood lingers.
    pub(crate) fn idle_acts(self) -> &'static [IdleAct] {
        use IdleAct::*;
        match self {
            Mood::Calm | Mood::Thinking | Mood::Surprised | Mood::Dizzy => {
                &[LookAround, Gesture(crate::gesture::Gesture::Hips, 3.4), Face(Mood::Happy, 2.4), LookAround, Gesture(crate::gesture::Gesture::Think, 3.2)]
            }
            Mood::Happy | Mood::Excited | Mood::Proud | Mood::Wink => {
                &[Face(Mood::Happy, 3.0), Gesture(crate::gesture::Gesture::Hips, 3.4), Face(Mood::Wink, 1.8), LookAround, Dance]
            }
            Mood::Love | Mood::Shy => &[Face(Mood::Happy, 3.0), Gesture(crate::gesture::Gesture::Shy, 3.4), LookAround, Gesture(crate::gesture::Gesture::Heart, 3.0)],
            Mood::Sad | Mood::Pout | Mood::Angry => &[Gesture(crate::gesture::Gesture::Shy, 3.6), LookAround],
            Mood::Sleepy => &[Face(Mood::Sleepy, 3.4), LookAround],
        }
    }
}

impl Move {
    pub const ALL: [(&'static str, Move); 8] = [
        ("wave", Move::Gesture(Gesture::Wave)),
        ("point", Move::Gesture(Gesture::Point)),
        ("heart", Move::Gesture(Gesture::Heart)),
        ("think", Move::Gesture(Gesture::Think)),
        ("cheer", Move::Gesture(Gesture::Cheer)),
        ("shy", Move::Gesture(Gesture::Shy)),
        ("hips", Move::Gesture(Gesture::Hips)),
        ("dance", Move::Dance),
    ];

    pub fn from_name(name: &str) -> Option<Self> {
        let n = name.trim().to_ascii_lowercase();
        Self::ALL.iter().find(|(k, _)| *k == n).map(|(_, m)| *m)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_go_both_ways() {
        for (name, mood) in Mood::ALL {
            assert_eq!(Mood::from_name(name), Some(mood));
            assert!(!mood.gestures().is_empty() && !mood.idle_acts().is_empty());
        }
        for (name, mv) in Move::ALL {
            assert_eq!(Move::from_name(name), Some(mv));
        }
        assert_eq!(Mood::from_name(" Playful "), Some(Mood::Wink));
        assert_eq!(Mood::from_name("banana"), None);
    }
}
