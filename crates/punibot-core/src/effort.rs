//! How hard the model thinks in one chat. Every model preset has its own
//! thinking level (`reasoningEffort`, Settings → Providers); a chat may choose
//! another one, right where the user writes (the chip under the composer,
//! `/effort`). "Auto" is the preset's own level.
//!
//! The choice is the user's wish for the chat, not for one model: it is kept in
//! the session's metadata as `model_options.reasoning_effort` (the shape the
//! nanobot WebUI used, see `db::SessionListRow::model_options`) and fitted to
//! each model's own levels when a turn starts ([`fit`],
//! [`crate::providers::effort_levels`], [`crate::config::resolve_for_chat`]). A
//! model that takes no level keeps the choice untouched for the next one that
//! does. A change made while a turn runs counts from the next turn: thinking
//! that changes in the middle of a turn breaks Claude's thinking blocks and
//! the encrypted reasoning of the Responses API.
//!
//! The choice is stored through `plan_mode`'s helpers, so it also works before
//! the chat's first message and in temporary chats.

use serde_json::{json, Map, Value};

use crate::events::{chat_id_from_key, BusEvent};
use crate::state::AppState;

/// The levels a chat can choose, from the least thinking to the most.
pub const LEVELS: &[&str] = &["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// Session metadata: `{"reasoning_effort": "<level>"}`; absent means Auto.
const KEY: &str = "model_options";
const FIELD: &str = "reasoning_effort";

fn rank(level: &str) -> Option<usize> {
    LEVELS.iter().position(|l| *l == level)
}

/// A level as typed: English or Vietnamese words, any case, with or without
/// accents. `Ok(None)` is Auto ("auto", "default", "tự chọn", or nothing);
/// `Err` for what is no level ("adaptive" is one only in Settings: it means
/// "let Claude decide", which is what Auto does there anyway).
pub fn normalize(s: &str) -> Result<Option<&'static str>, String> {
    use unicode_normalization::UnicodeNormalization;
    let lower = s.nfc().collect::<String>().to_lowercase();
    let key: String = crate::talk_end::plain(&lower).chars().filter(|c| c.is_alphanumeric()).collect();
    Ok(Some(match key.as_str() {
        "" | "auto" | "default" | "tuchon" | "tudong" | "macdinh" | "theomodel" => return Ok(None),
        "none" | "off" | "tat" | "khong" | "nothinking" => "none",
        "minimal" | "minimum" | "min" | "toithieu" => "minimal",
        "low" | "thap" => "low",
        "medium" | "med" | "mid" | "vua" | "trungbinh" => "medium",
        "high" | "cao" => "high",
        "xhigh" | "extrahigh" | "veryhigh" | "ratcao" => "xhigh",
        "max" | "maximum" | "toida" => "max",
        _ => return Err(format!("unknown thinking level '{}'", s.trim())),
    }))
}

/// The level a model takes that is nearest to `wanted`; on a tie the lower,
/// cheaper one. `None` when the model takes no level (or `wanted` is none).
pub fn fit(wanted: &str, levels: &[&'static str]) -> Option<&'static str> {
    let want = rank(normalize(wanted).ok()??)?;
    levels.iter().copied().filter_map(|l| Some((rank(l)?, l))).min_by_key(|(r, _)| (r.abs_diff(want), *r)).map(|(_, l)| l)
}

fn of_meta(meta: &Map<String, Value>) -> Option<&'static str> {
    normalize(meta.get(KEY)?.get(FIELD)?.as_str()?).ok().flatten()
}

/// The level chosen for this chat; `None` is Auto. Locks the database: never
/// call it while holding `state.db`.
pub fn of_chat(state: &AppState, session_key: &str) -> Option<String> {
    of_meta(&crate::plan_mode::read(state, session_key)).map(str::to_string)
}

/// Chooses the level of a chat (`None`: Auto) and tells the front end with a
/// `chat_effort` event (not stored). It counts from the chat's next turn. A
/// value that is no level changes nothing.
pub fn set(state: &AppState, session_key: &str, effort: Option<&str>) {
    let level = match effort.map(normalize) {
        None => None,
        Some(Ok(l)) => l,
        Some(Err(_)) => return,
    };
    crate::plan_mode::change(state, session_key, |m| {
        let mut opts = match m.remove(KEY) {
            Some(Value::Object(o)) => o,
            _ => Map::new(),
        };
        match level {
            Some(l) => {
                opts.insert(FIELD.into(), json!(l));
            }
            None => {
                opts.remove(FIELD);
            }
        }
        if opts.values().any(|v| !v.is_null()) {
            m.insert(KEY.into(), Value::Object(opts));
        }
    });
    let chat = chat_id_from_key(session_key).to_string();
    let payload = json!({ "event": "chat_effort", "chat_id": chat, "effort": level });
    let _ = state.events.send(BusEvent { chat_id: Some(chat), payload });
}

/// A level in words, for replies: the English level name, or the Vietnamese word.
pub fn label(level: &str, vi: bool) -> &str {
    if !vi {
        return match level {
            "none" => "off",
            "xhigh" => "extra high",
            l => l,
        };
    }
    match level {
        "none" => "tắt",
        "minimal" | "minimum" => "tối thiểu",
        "low" => "thấp",
        "medium" => "trung bình",
        "high" => "cao",
        "xhigh" => "rất cao",
        "max" => "tối đa",
        l => l,
    }
}

/// A level for display inside the composer menu popup.
pub fn menu_label(level: &str, vi: bool) -> &str {
    if !vi {
        return match level {
            "none" => "Off (none)",
            "minimal" => "Minimal",
            "low" => "Low",
            "medium" => "Medium",
            "high" => "High",
            "xhigh" => "Extra high (xhigh)",
            "max" => "Max",
            l => label(l, false),
        };
    }
    match level {
        "none" => "Tắt (off)",
        "minimal" => "Tối thiểu (minimal)",
        "low" => "Thấp (low)",
        "medium" => "Trung bình (medium)",
        "high" => "Cao (high)",
        "xhigh" => "Rất cao (xhigh)",
        "max" => "Tối đa (max)",
        l => label(l, true),
    }
}

/// What the model does when the chat leaves it to the model.
fn own_setting(preset: Option<&str>, vi: bool) -> String {
    match preset {
        Some(p) => label(p, vi).to_string(),
        None if vi => "mặc định của model".into(),
        None => "model default".into(),
    }
}

fn level_list(levels: &[&str], vi: bool) -> String {
    levels.iter().map(|l| label(l, vi)).collect::<Vec<_>>().join(", ")
}

/// The `/status` line: what the chat's model thinks at, and why.
pub fn status_line(levels: &[&'static str], preset: Option<&str>, chosen: Option<&str>, vi: bool) -> String {
    match chosen.and_then(|c| fit(c, levels)) {
        Some(l) if vi => format!("Suy luận: {} (chat này)", label(l, true)),
        Some(l) => format!("Thinking: {} (this chat)", label(l, false)),
        None if vi => format!("Suy luận: tự chọn (theo model: {})", own_setting(preset, true)),
        None => format!("Thinking: auto (model: {})", own_setting(preset, false)),
    }
}

const USAGE_EN: &str = "`/effort <level>` sets it for this chat: auto, none, minimal, low, medium, high, xhigh or max.";
const USAGE_VI: &str = "`/effort <mức>` đặt mức cho chat này: tự chọn (auto), tắt, tối thiểu, thấp, trung bình, cao, rất cao, tối đa.";

/// `/effort` without a level: the chat's level, the model's own and what it takes.
fn overview(vi: bool, model: &str, levels: &[&'static str], preset: Option<&str>, chosen: Option<&str>) -> String {
    let own = own_setting(preset, vi);
    let now = if levels.is_empty() {
        let kept = chosen.map(|c| if vi { format!(" Mức đã chọn cho chat này ({}) sẽ dùng lại khi chat chuyển sang model có mức suy luận.", label(c, true)) } else { format!(" This chat's choice ({}) applies again with a model that takes one.", label(c, false)) });
        if vi {
            format!("`{model}` không có mức suy luận để chọn: nó dùng mức của chính nó.{}", kept.unwrap_or_default())
        } else {
            format!("`{model}` takes no thinking level: it thinks at its own setting.{}", kept.unwrap_or_default())
        }
    } else {
        let list = level_list(levels, vi);
        match (chosen, chosen.and_then(|c| fit(c, levels))) {
            (Some(c), Some(f)) if f != c => {
                if vi {
                    format!("Mức suy luận của chat này: **{}** (đã chọn {}, `{model}` không có nên dùng mức gần nhất). Mức của model: {own}. `{model}` có các mức: {list}.", label(f, true), label(c, true))
                } else {
                    format!("Thinking in this chat: **{}** (chosen: {}, which `{model}` does not take, so the nearest one). The model's own setting: {own}. `{model}` takes: {list}.", label(f, false), label(c, false))
                }
            }
            (_, Some(f)) => {
                if vi {
                    format!("Mức suy luận của chat này: **{}**. Mức của model: {own}. `{model}` có các mức: {list}. `/effort auto` trả về mức của model.", label(f, true))
                } else {
                    format!("Thinking in this chat: **{}**. The model's own setting: {own}. `{model}` takes: {list}. `/effort auto` goes back to the model's setting.", label(f, false))
                }
            }
            _ => {
                if vi {
                    format!("Mức suy luận của chat này: **tự chọn**, theo model ({own}). `{model}` có các mức: {list}.")
                } else {
                    format!("Thinking in this chat: **auto**, the model's own setting ({own}). `{model}` takes: {list}.")
                }
            }
        }
    };
    format!("{now}  \n{}", if vi { USAGE_VI } else { USAGE_EN })
}

/// The reply after a level was chosen (`None`: Auto).
fn changed(vi: bool, model: &str, levels: &[&'static str], preset: Option<&str>, chosen: Option<&str>) -> String {
    let Some(c) = chosen else {
        let own = own_setting(preset, vi);
        return if vi {
            format!("Đã trả mức suy luận của chat này về tự chọn: `{model}` dùng mức của model ({own}).")
        } else {
            format!("Thinking in this chat is back to auto: `{model}` thinks at its own setting ({own}).")
        };
    };
    match fit(c, levels) {
        None if vi => format!("Đã lưu cho chat này: {}. `{model}` không có mức suy luận để chọn, nên mức này dùng khi chat chuyển sang model có.", label(c, true)),
        None => format!("Saved for this chat: {}. `{model}` takes no thinking level, so it applies once the chat uses a model that does.", label(c, false)),
        Some(f) if f != c && vi => format!("Đã lưu: {}. `{model}` không có mức này nên dùng mức gần nhất: {}, từ tin nhắn sau.", label(c, true), label(f, true)),
        Some(f) if f != c => format!("Saved: {}. `{model}` does not take it, so it thinks at {}, the nearest level it takes, from the next message.", label(c, false), label(f, false)),
        Some(_) if vi => format!("Từ tin nhắn sau, chat này suy luận ở mức {}.", label(c, true)),
        Some(_) => format!("This chat thinks at {} from the next message.", label(c, false)),
    }
}

fn unknown(vi: bool, arg: &str) -> String {
    if vi {
        format!("Không có mức suy luận `{arg}`.  \n{USAGE_VI}")
    } else {
        format!("There is no thinking level `{arg}`.  \n{USAGE_EN}")
    }
}

/// `/effort [level]`: shows or sets the chat's level. `preset` is the model
/// chosen with this message, if any; else the chat's own or the main model.
pub async fn command(state: &AppState, session_key: &str, preset: Option<&str>, arg: &str) -> String {
    let cfg = state.config.read().await.clone();
    let meta = crate::plan_mode::read(state, session_key);
    let preset = preset.map(str::to_string).or_else(|| meta.get("model_preset").and_then(Value::as_str).map(str::to_string));
    let base = crate::config::resolve_model_runtime(&cfg, preset.as_deref());
    let levels = crate::providers::effort_levels(&base);
    let model = crate::runner::model_label(&base);
    let vi = crate::island::ui_vi();
    let arg = arg.trim();
    if arg.is_empty() {
        return overview(vi, &model, &levels, base.preset_effort.as_deref(), of_meta(&meta));
    }
    match normalize(arg) {
        Err(_) => unknown(vi, arg),
        Ok(choice) => {
            set(state, session_key, choice);
            changed(vi, &model, &levels, base.preset_effort.as_deref(), choice)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ask_user::tests::state_with_chat;
    use crate::events::local_session_key;

    #[test]
    fn levels_are_read_in_both_languages() {
        for (typed, level) in [
            ("high", Some("high")),
            (" HIGH ", Some("high")),
            ("cao", Some("high")),
            ("Rất cao", Some("xhigh")),
            ("rat cao", Some("xhigh")),
            ("x-high", Some("xhigh")),
            ("extra high", Some("xhigh")),
            ("tối đa", Some("max")),
            ("TỐI ĐA", Some("max")),
            ("maximum", Some("max")),
            ("minimum", Some("minimal")),
            ("tối thiểu", Some("minimal")),
            ("thấp", Some("low")),
            ("vừa", Some("medium")),
            ("Trung bình", Some("medium")),
            ("off", Some("none")),
            ("Tắt", Some("none")),
            ("none", Some("none")),
            ("auto", None),
            ("tự chọn", None),
            ("Tự động", None),
            ("default", None),
            ("", None),
        ] {
            assert_eq!(normalize(typed), Ok(level), "{typed:?}");
        }
        // Decomposed accents read the same.
        assert_eq!(normalize("ca\u{0300}o"), Ok(Some("high")));
        assert_eq!(normalize("ta\u{0306}\u{0301}t"), Ok(Some("none")));
        for bad in ["adaptive", "ultra", "hi", "5"] {
            assert!(normalize(bad).is_err(), "{bad}");
        }
        for l in LEVELS {
            assert_eq!(normalize(l), Ok(Some(*l)));
            assert!(!label(l, true).is_empty() && !label(l, false).is_empty());
        }
    }

    #[test]
    fn menu_labels_cover_all_levels_in_both_languages() {
        assert_eq!(label("medium", true), "trung bình");
        let expected_vi = [
            ("none", "Tắt (off)"),
            ("minimal", "Tối thiểu (minimal)"),
            ("low", "Thấp (low)"),
            ("medium", "Trung bình (medium)"),
            ("high", "Cao (high)"),
            ("xhigh", "Rất cao (xhigh)"),
            ("max", "Tối đa (max)"),
        ];
        let expected_en = [
            ("none", "Off (none)"),
            ("minimal", "Minimal"),
            ("low", "Low"),
            ("medium", "Medium"),
            ("high", "High"),
            ("xhigh", "Extra high (xhigh)"),
            ("max", "Max"),
        ];
        for (l, want) in expected_vi {
            assert!(LEVELS.contains(&l));
            assert_eq!(menu_label(l, true), want, "vi {l}");
        }
        for (l, want) in expected_en {
            assert!(LEVELS.contains(&l));
            assert_eq!(menu_label(l, false), want, "en {l}");
        }
        assert_eq!(menu_label("custom", true), "custom");
        assert_eq!(menu_label("custom", false), "custom");
    }

    #[test]
    fn a_level_fits_the_model_nearest_and_cheaper_on_a_tie() {
        let gpt5: &[&'static str] = &["minimal", "low", "medium", "high"];
        assert_eq!(fit("high", gpt5), Some("high"));
        assert_eq!(fit("max", gpt5), Some("high"));
        assert_eq!(fit("none", gpt5), Some("minimal"));
        assert_eq!(fit("cao", gpt5), Some("high"), "words are levels too");
        // Thinking that cannot be switched off: as little as there is.
        let always: &[&'static str] = &["low", "medium", "high", "xhigh", "max"];
        assert_eq!(fit("none", always), Some("low"));
        assert_eq!(fit("minimal", always), Some("low"));
        // On or off: "low" is as far from both, the cheaper wins.
        let switch: &[&'static str] = &["none", "high"];
        assert_eq!(fit("low", switch), Some("none"));
        assert_eq!(fit("medium", switch), Some("high"));
        assert_eq!(fit("xhigh", switch), Some("high"));
        assert_eq!(fit("high", &[]), None, "a model without levels");
        assert_eq!(fit("auto", switch), None);
        assert_eq!(fit("adaptive", switch), None);
    }

    #[test]
    fn the_choice_is_kept_with_the_chat_and_told() {
        let (state, chat, root) = state_with_chat();
        let key = local_session_key(&chat);
        assert_eq!(of_chat(&state, &key), None);
        let mut bus = state.subscribe();
        set(&state, &key, Some("cao"));
        assert_eq!(of_chat(&state, &key).as_deref(), Some("high"));
        let ev = bus.try_recv().unwrap();
        assert_eq!((ev.chat_id.as_deref(), &ev.payload["event"], &ev.payload["effort"]), (Some(chat.as_str()), &json!("chat_effort"), &json!("high")));
        assert!(matches!(ev.parsed(), crate::events::AgentEvent::ChatEffort { effort: Some(e) } if e == "high"));
        // Stored where the WebUI kept it, next to what else is there.
        state.db.lock().unwrap().update_metadata(&key, |m| {
            m.entry("model_options").or_insert(json!({}))["codex_fast_mode"] = json!(true);
        }).unwrap();
        set(&state, &key, Some("max"));
        let meta = state.db.lock().unwrap().get_metadata(&key);
        assert_eq!(meta["model_options"], json!({ "reasoning_effort": "max", "codex_fast_mode": true }));
        // Another start of the app reads it from the database.
        let again = AppState::new(crate::config::Config::default(), crate::db::DbStore::open(&root.join("s.sqlite3")).unwrap());
        assert_eq!(of_chat(&again, &key).as_deref(), Some("max"));
        // Not a level: nothing changes, nothing is told.
        let _ = bus.try_recv();
        set(&state, &key, Some("adaptive"));
        assert!(bus.try_recv().is_err());
        assert_eq!(of_chat(&state, &key).as_deref(), Some("max"));
        // Auto takes the field away, and the object once nothing is left in it.
        set(&state, &key, None);
        assert_eq!(bus.try_recv().unwrap().payload["effort"], Value::Null);
        assert_eq!(state.db.lock().unwrap().get_metadata(&key)["model_options"], json!({ "codex_fast_mode": true }));
        state.db.lock().unwrap().update_metadata(&key, |m| {
            m.remove("model_options");
        }).unwrap();
        set(&state, &key, Some("low"));
        set(&state, &key, Some("auto"));
        assert!(state.db.lock().unwrap().get_metadata(&key).get("model_options").is_none());
        // A value somebody wrote by hand that is no level is Auto.
        state.db.lock().unwrap().update_metadata(&key, |m| {
            m.insert("model_options".into(), json!({ "reasoning_effort": "adaptive" }));
        }).unwrap();
        assert_eq!(of_chat(&state, &key), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[tokio::test]
    async fn before_the_first_message_and_in_temporary_chats() {
        let (state, _, root) = state_with_chat();
        // Chosen before anything was sent: no row yet, and none is made.
        let fresh = format!("websocket:{}", uuid::Uuid::new_v4());
        set(&state, &fresh, Some("xhigh"));
        assert!(!state.db.lock().unwrap().session_exists(&fresh));
        assert_eq!(of_chat(&state, &fresh).as_deref(), Some("xhigh"));
        state.db.lock().unwrap().ensure_session(&fresh, None, None).unwrap();
        assert_eq!(of_chat(&state, &fresh).as_deref(), Some("xhigh"));
        assert_eq!(state.db.lock().unwrap().get_metadata(&fresh)["model_options"]["reasoning_effort"], "xhigh", "it moved into the database");
        // A temporary chat keeps it in memory until it is left.
        let temp = local_session_key(&crate::sessions::new_temporary_chat(&state).await);
        set(&state, &temp, Some("low"));
        assert_eq!(of_chat(&state, &temp).as_deref(), Some("low"));
        crate::plan_mode::forget(&temp);
        assert_eq!(of_chat(&state, &temp), None);
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn replies_in_both_languages() {
        let levels: &[&'static str] = &["none", "low", "medium", "high", "xhigh"];
        let replies = |vi: bool| {
            [
                overview(vi, "gpt-5.2", levels, Some("high"), None),
                overview(vi, "gpt-5.2", levels, Some("high"), Some("low")),
                overview(vi, "gpt-5.2", levels, None, Some("max")),
                overview(vi, "gpt-4.1", &[], None, Some("high")),
                changed(vi, "gpt-5.2", levels, Some("high"), None),
                changed(vi, "gpt-5.2", levels, None, Some("low")),
                changed(vi, "gpt-5.2", levels, None, Some("max")),
                changed(vi, "gpt-4.1", &[], None, Some("high")),
                unknown(vi, "ultra"),
            ]
        };
        // The English replies are English, the Vietnamese ones Vietnamese.
        for (en, vi) in replies(false).iter().zip(replies(true).iter()) {
            assert!(en.is_ascii() && !en.is_empty(), "{en}");
            assert!(!vi.is_ascii(), "{vi}");
        }
        for vi in [false, true] {
            let all = replies(vi);
            assert!(all[0].contains("auto") || all[0].contains("tự chọn"), "{}", all[0]);
            assert!(all[2].contains(label("xhigh", vi)), "max on a model up to xhigh: {}", all[2]);
            assert!(all[3].contains("gpt-4.1") && all[3].contains(label("high", vi)), "{}", all[3]);
            assert!(all[6].contains(label("xhigh", vi)) && all[6].contains(label("max", vi)), "{}", all[6]);
            assert!(all[8].contains("ultra"));
        }
        assert_eq!(status_line(&["none", "high", "max"], Some("xhigh"), None, false), "Thinking: auto (model: extra high)");
        assert_eq!(status_line(&["none", "high", "max"], Some("xhigh"), None, true), "Suy luận: tự chọn (theo model: rất cao)");
        assert_eq!(status_line(&["none", "high", "max"], None, Some("high"), false), "Thinking: high (this chat)");
        assert_eq!(status_line(&["none", "high", "max"], None, Some("cao"), true), "Suy luận: cao (chat này)");
        assert_eq!(status_line(&[], None, Some("high"), false), "Thinking: auto (model: model default)");
    }

    #[tokio::test]
    async fn the_command_sets_and_shows_it() {
        let (state, chat, root) = state_with_chat();
        let key = local_session_key(&chat);
        let shown = command(&state, &key, None, "").await;
        assert!(!shown.is_empty() && of_chat(&state, &key).is_none());
        let unknown = command(&state, &key, None, "ultra").await;
        assert!(unknown.contains("`ultra`") && of_chat(&state, &key).is_none(), "{unknown}");
        command(&state, &key, None, "rất cao").await;
        assert_eq!(of_chat(&state, &key).as_deref(), Some("xhigh"));
        command(&state, &key, None, "auto").await;
        assert_eq!(of_chat(&state, &key), None);
        let _ = std::fs::remove_dir_all(root);
    }
}
