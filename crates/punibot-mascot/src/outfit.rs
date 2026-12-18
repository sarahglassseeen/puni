//! The mascot's outfits. The head (hair, ears, face, eyes, mouths) and the tails
//! are shared; an outfit brings its own body, things worn on the head, and its
//! drawn arms (`crate::arms::Art`).
//!
//! The pictures were drawn and split into layers with Nano Banana 3, then packed
//! as WebP by `scripts/mascot/pack_outfit.py`, which also writes
//! `outfit_assets.rs` and each outfit's `outfit.json`.

use crate::{LayerSpec, RigManifest};
use serde::Deserialize;
use std::collections::HashMap;

/// Where an arm bends, in canvas coordinates (0..1, y down).
#[derive(Debug, Clone, Copy, Deserialize)]
pub struct ArmBones {
    pub shoulder: [f32; 2],
    pub elbow: [f32; 2],
    pub wrist: [f32; 2],
}

#[derive(Debug, Clone, Deserialize)]
pub struct OutfitManifest {
    pub layers: Vec<LayerSpec>,
    /// Joints per arm layer id.
    pub arms: HashMap<String, ArmBones>,
    /// Where an arm layer goes in the drawing order when not simply over the
    /// body: `cape` (under what covers the sleeves, `over_arms`) or `head`
    /// (over the face and hair: a hand at the chin).
    #[serde(default)]
    pub depth: HashMap<String, String>,
    /// Arm layers without an upper arm (it was hidden under a cape in the
    /// drawing): `upper_left` / `upper_right` is drawn with them.
    #[serde(default)]
    pub forearm_only: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum Outfit {
    /// Cream cardigan over a navy pinafore, with a headset.
    #[default]
    Modern,
    /// Navy dress with gold trim and a capelet.
    Elegant,
}

impl Outfit {
    pub const ALL: [Outfit; 2] = [Outfit::Modern, Outfit::Elegant];

    /// The outfit after this one (the "change clothes" button).
    pub fn next(self) -> Outfit {
        let i = Self::ALL.iter().position(|o| *o == self).unwrap_or(0);
        Self::ALL[(i + 1) % Self::ALL.len()]
    }

    /// The name kept in settings and the asset folder's name.
    pub fn id(self) -> &'static str {
        match self {
            Outfit::Modern => "modern",
            Outfit::Elegant => "elegant",
        }
    }

    /// The outfit with this id; the default one for an unknown id.
    pub fn from_id(id: &str) -> Self {
        Self::ALL.into_iter().find(|o| o.id() == id).unwrap_or_default()
    }

    pub fn label(self, vietnamese: bool) -> &'static str {
        match (self, vietnamese) {
            (Outfit::Modern, true) => "Hiện đại",
            (Outfit::Modern, false) => "Modern",
            (Outfit::Elegant, true) => "Thanh lịch",
            (Outfit::Elegant, false) => "Elegant",
        }
    }

    pub fn manifest(self) -> Option<OutfitManifest> {
        serde_json::from_str(crate::outfit_assets::manifest(self.id())?).ok()
    }

    /// Adds this outfit's layers and joints to the shared rig.
    pub fn dress(self, rig: &mut RigManifest) -> Option<()> {
        let m = self.manifest()?;
        rig.layers.extend(m.layers);
        rig.arms = m.arms;
        rig.depth = m.depth;
        rig.forearm_only = m.forearm_only;
        Some(())
    }
}
