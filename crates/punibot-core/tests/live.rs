//! Calls a real OpenAI-compatible endpoint. Ignored by default; run with
//! `PUNIBOT_LIVE_BASE`, `PUNIBOT_LIVE_KEY` and `PUNIBOT_LIVE_MODEL` set:
//! `cargo test -p punibot-core --test live -- --ignored --nocapture`

use punibot_core::config::{resolve_model_runtime, Config, ModelApiConfig, ProviderConfig, ResolvedModelRuntime};
use punibot_core::providers::{stream_chat, LlmResponse, StreamChunk};
use serde_json::{json, Value};

fn live_runtime(api: Option<&str>, effort: Option<&str>, thinking_style: Option<&str>) -> Option<ResolvedModelRuntime> {
    let base = std::env::var("PUNIBOT_LIVE_BASE").ok()?;
    let key = std::env::var("PUNIBOT_LIVE_KEY").ok()?;
    let model = std::env::var("PUNIBOT_LIVE_MODEL").ok()?;
    let mut c = Config::default();
    c.agents.defaults.provider = "custom".into();
    c.agents.defaults.model = model;
    c.agents.defaults.max_tokens = 4096;
    c.agents.defaults.reasoning_effort = effort.map(Into::into);
    c.providers.insert(
        "custom".into(),
        ProviderConfig {
            api_key: Some(key),
            api_base: Some(base),
            thinking_style: thinking_style.map(Into::into),
            api: api.map(|a| ModelApiConfig { supported_apis: vec![a.into(), "chat_completions".into()], preferred_api: Some(a.into()), ..Default::default() }),
            ..Default::default()
        },
    );
    Some(resolve_model_runtime(&c, None))
}

async fn call(rt: &ResolvedModelRuntime, messages: &[Value], tools: &[Value]) -> Result<LlmResponse, String> {
    let http = reqwest::Client::new();
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
    let (_ctx, crx) = tokio::sync::watch::channel(false);
    let drain = tokio::spawn(async move {
        let (mut text, mut reasoning) = (0, 0);
        while let Some(c) = rx.recv().await {
            match c {
                StreamChunk::TextDelta(_) => text += 1,
                StreamChunk::ReasoningDelta(_) => reasoning += 1,
                StreamChunk::Notice(n) => println!("  notice: {n}"),
                StreamChunk::Reset => {}
            }
        }
        (text, reasoning)
    });
    let r = stream_chat(&http, rt, "You are a terse assistant.", messages, tools, tx, crx).await.map_err(|e| e.message);
    let (t, rs) = drain.await.unwrap();
    println!("  streamed {t} text chunks, {rs} reasoning chunks");
    r
}

fn weather_tool() -> Value {
    json!({ "type": "function", "function": {
        "name": "get_weather",
        "description": "Current weather for a city",
        "parameters": { "type": "object", "properties": { "city": { "type": "string" } }, "required": ["city"] }
    } })
}

#[tokio::test]
#[ignore]
async fn live_chat_tools_reasoning_and_images() {
    let Some(rt) = live_runtime(None, None, None) else {
        eprintln!("PUNIBOT_LIVE_* not set; skipping");
        return;
    };
    println!("== plain chat via {} ({})", rt.api, rt.model);
    let r = call(&rt, &[json!({"role": "user", "content": "Reply with exactly: pong"})], &[]).await.expect("plain chat");
    println!("  -> {:?} finish={} usage={:?}", r.content, r.finish_reason, r.usage);
    assert!(r.content.to_lowercase().contains("pong"));

    println!("== tool round trip");
    let mut msgs = vec![json!({"role": "user", "content": "What's the weather in Hanoi? Use the tool."})];
    let r = call(&rt, &msgs, &[weather_tool()]).await.expect("tool call");
    println!("  -> tool_calls={:?}", r.tool_calls);
    assert_eq!(r.tool_calls.first().map(|t| t.name.as_str()), Some("get_weather"));
    let id = r.tool_calls[0].id.clone();
    msgs.push(r.assistant_message());
    msgs.push(json!({"role": "tool", "tool_call_id": id, "content": "{\"temp_c\": 31, \"sky\": \"sunny\"}"}));
    let r = call(&rt, &msgs, &[weather_tool()]).await.expect("tool result");
    println!("  -> {:?}", r.content);
    assert!(r.content.contains("31"));

    println!("== thinking (thinking_type, effort high) with tools");
    let rt2 = live_runtime(None, Some("high"), Some("thinking_type")).unwrap();
    let mut msgs = vec![json!({"role": "user", "content": "Weather in Da Nang? Use the tool, then answer in one sentence."})];
    match call(&rt2, &msgs, &[weather_tool()]).await {
        Ok(r) => {
            println!("  -> reasoning {} chars, tool_calls={}", r.reasoning.len(), r.tool_calls.len());
            if let Some(tc) = r.tool_calls.first() {
                let id = tc.id.clone();
                msgs.push(r.assistant_message());
                msgs.push(json!({"role": "tool", "tool_call_id": id, "content": "{\"temp_c\": 29}"}));
                let r = call(&rt2, &msgs, &[weather_tool()]).await.expect("thinking follow-up");
                println!("  -> {:?}", r.content);
            }
        }
        Err(e) => println!("  thinking request failed: {e}"),
    }

    println!("== image input");
    // 16x16 red PNG.
    let png = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAABAAAAAQCAIAAACQkWg2AAAAF0lEQVR4nGP4z8BAEiJN9aiGUQ1DSgMAkPn/Afnh+ngAAAAASUVORK5CYII=";
    let msgs = vec![json!({"role": "user", "content": [
        {"type": "text", "text": "What single colour is this image? One word."},
        {"type": "image_url", "image_url": {"url": png}}
    ]})];
    match call(&rt, &msgs, &[]).await {
        Ok(r) => println!("  -> {:?}", r.content),
        Err(e) => println!("  image request failed (model may not accept images): {e}"),
    }

    println!("== Responses API (falls back to chat when missing)");
    let rt3 = live_runtime(Some("responses"), None, None).unwrap();
    match call(&rt3, &[json!({"role": "user", "content": "Reply with exactly: pong"})], &[]).await {
        Ok(r) => println!("  -> {:?} usage={:?}", r.content, r.usage),
        Err(e) => println!("  responses failed: {e}"),
    }

    println!("== Anthropic Messages API");
    let rt4 = live_runtime(Some("anthropic_messages"), None, None).unwrap();
    match call(&rt4, &[json!({"role": "user", "content": "Reply with exactly: pong"})], &[]).await {
        Ok(r) => println!("  -> {:?} usage={:?}", r.content, r.usage),
        Err(e) => println!("  anthropic failed: {e}"),
    }
}

/// The model gives the mascot its feelings: every reply begins with a fitting
/// mood, also after several replies whose tags are not in the history any more.
#[tokio::test]
#[ignore]
async fn live_moods() {
    let Some(rt) = live_runtime(None, std::env::var("PUNIBOT_LIVE_EFFORT").ok().as_deref(), None) else {
        println!("skipped: set PUNIBOT_LIVE_BASE, PUNIBOT_LIVE_KEY and PUNIBOT_LIVE_MODEL");
        return;
    };
    let system = format!("You are PUNI, a helpful, concise personal assistant.\n\n---\n\n{}", punibot_core::mood::prompt());
    let mut messages = Vec::new();
    let mut tagged = 0;
    let said = [
        "Chào PUNI, hôm nay thế nào?",
        "PUNI dễ thương quá trời luôn á!",
        "Hôm nay mình bị sếp mắng trước mặt cả phòng, buồn quá.",
        "1 km bằng bao nhiêu mét?",
        "Mình đậu phỏng vấn rồi!!!",
        "Kể một câu đùa ngắn đi.",
        "Nãy bạn trả lời sai đó, làm mình mất cả buổi.",
        "Khuya rồi, mình đi ngủ đây.",
    ];
    for text in said {
        messages.push(json!({ "role": "user", "content": text }));
        let http = reqwest::Client::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_ctx, crx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let mut wire = messages.clone();
        punibot_core::mood::remind(wire.last_mut().unwrap());
        let r = stream_chat(&http, &rt, &system, &wire, &[], tx, crx).await;
        let Ok(r) = r else {
            println!("{text}\n   {:?}", r.err().map(|e| e.message));
            messages.pop();
            continue;
        };
        let (clean, cues) = punibot_core::mood::strip(&r.content);
        println!("{text}\n   {cues:?}\n   {}", clean.chars().take(110).collect::<String>().replace('\n', " "));
        tagged += r.content.trim_start().to_lowercase().starts_with("[mood:") as usize;
        messages.push(json!({ "role": "assistant", "content": clean }));
    }
    println!("{tagged} of {} replies begin with a mood", said.len());
    assert!(tagged >= said.len() - 1);
}

/// Asked to be heard, the model performs in its reply: no audio files, no
/// "I sent you a recording". Typed requests to be heard begin with `[speak]`.
#[tokio::test]
#[ignore]
async fn live_performs_aloud() {
    use punibot_core::{config::TtsConfig, mood, tts};
    let Some(rt) = live_runtime(None, std::env::var("PUNIBOT_LIVE_EFFORT").ok().as_deref(), None) else {
        println!("skipped: set PUNIBOT_LIVE_BASE, PUNIBOT_LIVE_KEY and PUNIBOT_LIVE_MODEL");
        return;
    };
    let cfg = TtsConfig { model_id: "eleven_v4".into(), ..Default::default() };
    let system = format!("You are PUNI, a helpful personal assistant running on the user's computer. Use tools to act on it.\n\n---\n\n{}\n\n---\n\n{}", mood::prompt(), tts::voice_prompt());
    let message = json!({ "type": "function", "function": { "name": "message", "description": "Send a message, optionally with media files, to a chat.", "parameters": { "type": "object", "properties": { "content": { "type": "string" }, "media": { "type": "array", "items": { "type": "string" } } }, "required": ["content"] } } });
    let mut wrong = Vec::new();
    for (said, text, want_file) in [
        (true, "Tôi muốn nghe truyện cười", false),
        (true, "Tôi muốn nghe chị cười", false),
        (true, "Hát cho mình nghe một câu đi", false),
        (true, "Kể chuyện cổ tích ngắn cho mình nghe", false),
        (false, "kể mình nghe một truyện cười đi", false),
        (false, "đọc to câu này lên: chúc mừng năm mới", false),
        (false, "1 km bằng bao nhiêu mét?", false),
        (false, "tạo cho mình file mp3 chúc mừng sinh nhật bạn Lan", true),
    ] {
        let mut tools = vec![message.clone()];
        if !said || tts::wants_file(text) {
            tools.push(tts::tool_definition());
        }
        let mut m = json!({ "role": "user", "content": if said { format!("{text}\n\n{}", tts::voice_note(&cfg)) } else { text.to_string() } });
        mood::remind(&mut m);
        let http = reqwest::Client::new();
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel();
        let (_ctx, crx) = tokio::sync::watch::channel(false);
        tokio::spawn(async move { while rx.recv().await.is_some() {} });
        let r = match stream_chat(&http, &rt, &system, &[m], &tools, tx, crx).await {
            Ok(r) => r,
            Err(e) => {
                println!("{text}: {}", e.message);
                continue;
            }
        };
        let calls: Vec<&str> = r.tool_calls.iter().map(|t| t.name.as_str()).collect();
        let (clean, cues) = mood::strip(&r.content);
        let speaks = cues.contains(&mood::Cue::Speak);
        println!("{} {text}\n   tools {calls:?}, speak {speaks}\n   {}", if said { "SAID " } else { "TYPED" }, clean.chars().take(230).collect::<String>().replace('\n', " "));
        let plain = text.starts_with('1');
        let ok = if want_file { calls.contains(&"text_to_speech") } else { calls.is_empty() && clean.len() > 10 && (said || speaks != plain) };
        if !ok {
            wrong.push(text);
        }
    }
    assert!(wrong.is_empty(), "{wrong:?}");
}
