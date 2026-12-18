//! 岛仔的界面语言，在窗口和托盘线程间共享。
//!
//! PUNI adds Vietnamese: `tr!(zh, en, vi)` picks the third text; calls with
//! only two texts show the English one. `is_english()` is true for every
//! non-Chinese language (dates, numbers and word order follow English).

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Language {
    #[default]
    Chinese,
    English,
    Vietnamese,
}

impl Language {
    pub(crate) fn key(self) -> &'static str {
        match self {
            Self::Chinese => "zh-CN",
            Self::English => "en",
            Self::Vietnamese => "vi",
        }
    }

    pub(crate) fn parse(value: &str) -> Self {
        match value {
            "en" => Self::English,
            "vi" => Self::Vietnamese,
            _ => Self::Chinese,
        }
    }
}

#[cfg(not(test))]
use std::sync::atomic::{AtomicBool, Ordering};

#[cfg(not(test))]
static ENGLISH: AtomicBool = AtomicBool::new(false);
#[cfg(not(test))]
static VIETNAMESE: AtomicBool = AtomicBool::new(false);

// 界面测试可并行运行，语言切换只影响当前测试。
#[cfg(test)]
thread_local! {
    static ENGLISH: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static VIETNAMESE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

pub fn set(language: Language) {
    let english = language != Language::Chinese;
    let vietnamese = language == Language::Vietnamese;
    #[cfg(not(test))]
    {
        ENGLISH.store(english, Ordering::Relaxed);
        VIETNAMESE.store(vietnamese, Ordering::Relaxed);
    }
    #[cfg(test)]
    {
        ENGLISH.set(english);
        VIETNAMESE.set(vietnamese);
    }
}

/// Not Chinese (English or Vietnamese).
pub fn is_english() -> bool {
    #[cfg(not(test))]
    return ENGLISH.load(Ordering::Relaxed);
    #[cfg(test)]
    ENGLISH.get()
}

pub fn is_vietnamese() -> bool {
    #[cfg(not(test))]
    return VIETNAMESE.load(Ordering::Relaxed);
    #[cfg(test)]
    VIETNAMESE.get()
}

#[macro_export]
macro_rules! tr {
    ($chinese:literal, $english:literal $(,)?) => {
        if $crate::locale::is_english() { $english } else { $chinese }
    };
    ($chinese:literal, $english:literal, $vietnamese:literal $(,)?) => {
        if $crate::locale::is_vietnamese() { $vietnamese } else if $crate::locale::is_english() { $english } else { $chinese }
    };
    ($chinese:literal, $english:literal; $($args:tt)*) => {
        if $crate::locale::is_english() {
            format!($english, $($args)*)
        } else {
            format!($chinese, $($args)*)
        }
    };
    ($chinese:literal, $english:literal, $vietnamese:literal; $($args:tt)*) => {
        if $crate::locale::is_vietnamese() {
            format!($vietnamese, $($args)*)
        } else if $crate::locale::is_english() {
            format!($english, $($args)*)
        } else {
            format!($chinese, $($args)*)
        }
    };
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn three_languages_pick_their_text() {
        set(Language::Vietnamese);
        assert_eq!(crate::tr!("设置", "Settings", "Cài đặt"), "Cài đặt");
        assert_eq!(crate::tr!("设置", "Settings"), "Settings");
        assert_eq!(crate::tr!("{} 项", "{} items", "{} mục"; 3), "3 mục");
        assert!(is_english());
        set(Language::English);
        assert_eq!(crate::tr!("设置", "Settings", "Cài đặt"), "Settings");
        set(Language::Chinese);
        assert_eq!(crate::tr!("{} 项", "{} items", "{} mục"; 3), "3 项");
        assert_eq!(Language::parse(Language::Vietnamese.key()), Language::Vietnamese);
    }
}
