//! Written by scripts/mascot/pack_outfit.py; do not edit by hand.

pub fn bytes(file: &str) -> Option<&'static [u8]> {
    Some(match file {
        "outfits/elegant/body.webp" => include_bytes!("../../../assets/mascot/outfits/elegant/body.webp"),
        "outfits/elegant/chest_left.webp" => include_bytes!("../../../assets/mascot/outfits/elegant/chest_left.webp"),
        "outfits/elegant/chin_right.webp" => include_bytes!("../../../assets/mascot/outfits/elegant/chin_right.webp"),
        "outfits/elegant/clasp_left.webp" => include_bytes!("../../../assets/mascot/outfits/elegant/clasp_left.webp"),
        "outfits/elegant/clasp_right.webp" => include_bytes!("../../../assets/mascot/outfits/elegant/clasp_right.webp"),
        "outfits/elegant/fist_right.webp" => include_bytes!("../../../assets/mascot/outfits/elegant/fist_right.webp"),
        "outfits/elegant/fold_left.webp" => include_bytes!("../../../assets/mascot/outfits/elegant/fold_left.webp"),
        "outfits/elegant/head_front.webp" => include_bytes!("../../../assets/mascot/outfits/elegant/head_front.webp"),
        "outfits/elegant/heart_left.webp" => include_bytes!("../../../assets/mascot/outfits/elegant/heart_left.webp"),
        "outfits/elegant/heart_right.webp" => include_bytes!("../../../assets/mascot/outfits/elegant/heart_right.webp"),
        "outfits/elegant/hip_left.webp" => include_bytes!("../../../assets/mascot/outfits/elegant/hip_left.webp"),
        "outfits/elegant/over_arms.webp" => include_bytes!("../../../assets/mascot/outfits/elegant/over_arms.webp"),
        "outfits/elegant/palm_right.webp" => include_bytes!("../../../assets/mascot/outfits/elegant/palm_right.webp"),
        "outfits/elegant/point_right.webp" => include_bytes!("../../../assets/mascot/outfits/elegant/point_right.webp"),
        "outfits/elegant/rest_left.webp" => include_bytes!("../../../assets/mascot/outfits/elegant/rest_left.webp"),
        "outfits/elegant/rest_right.webp" => include_bytes!("../../../assets/mascot/outfits/elegant/rest_right.webp"),
        "outfits/elegant/thumb.webp" => include_bytes!("../../../assets/mascot/outfits/elegant/thumb.webp"),
        "outfits/elegant/upper_right.webp" => include_bytes!("../../../assets/mascot/outfits/elegant/upper_right.webp"),
        "outfits/modern/body.webp" => include_bytes!("../../../assets/mascot/outfits/modern/body.webp"),
        "outfits/modern/chest_left.webp" => include_bytes!("../../../assets/mascot/outfits/modern/chest_left.webp"),
        "outfits/modern/chin_right.webp" => include_bytes!("../../../assets/mascot/outfits/modern/chin_right.webp"),
        "outfits/modern/clasp_left.webp" => include_bytes!("../../../assets/mascot/outfits/modern/clasp_left.webp"),
        "outfits/modern/clasp_right.webp" => include_bytes!("../../../assets/mascot/outfits/modern/clasp_right.webp"),
        "outfits/modern/fist_right.webp" => include_bytes!("../../../assets/mascot/outfits/modern/fist_right.webp"),
        "outfits/modern/fold_left.webp" => include_bytes!("../../../assets/mascot/outfits/modern/fold_left.webp"),
        "outfits/modern/head_front.webp" => include_bytes!("../../../assets/mascot/outfits/modern/head_front.webp"),
        "outfits/modern/heart_left.webp" => include_bytes!("../../../assets/mascot/outfits/modern/heart_left.webp"),
        "outfits/modern/heart_right.webp" => include_bytes!("../../../assets/mascot/outfits/modern/heart_right.webp"),
        "outfits/modern/hip_left.webp" => include_bytes!("../../../assets/mascot/outfits/modern/hip_left.webp"),
        "outfits/modern/palm_right.webp" => include_bytes!("../../../assets/mascot/outfits/modern/palm_right.webp"),
        "outfits/modern/point_right.webp" => include_bytes!("../../../assets/mascot/outfits/modern/point_right.webp"),
        "outfits/modern/rest_left.webp" => include_bytes!("../../../assets/mascot/outfits/modern/rest_left.webp"),
        "outfits/modern/rest_right.webp" => include_bytes!("../../../assets/mascot/outfits/modern/rest_right.webp"),
        "outfits/modern/thumb.webp" => include_bytes!("../../../assets/mascot/outfits/modern/thumb.webp"),
        "outfits/modern/upper_right.webp" => include_bytes!("../../../assets/mascot/outfits/modern/upper_right.webp"),
        _ => return None,
    })
}

pub fn manifest(outfit: &str) -> Option<&'static str> {
    Some(match outfit {
        "elegant" => include_str!("../../../assets/mascot/outfits/elegant/outfit.json"),
        "modern" => include_str!("../../../assets/mascot/outfits/modern/outfit.json"),
        _ => return None,
    })
}
