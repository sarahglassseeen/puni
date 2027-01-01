//! Image generation and speech-to-text clients, ported from nanobot's
//! `providers/image_generation.py` and `providers/transcription.py`.

use base64::engine::general_purpose::STANDARD as B64;
use base64::Engine;
use regex::{Regex, RegexSet};
use reqwest::header::{HeaderMap, HeaderName, HeaderValue};
use reqwest::{Method, RequestBuilder};
use serde_json::{json, Map, Value};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;
use tokio::sync::watch;

use crate::config::{find_provider_spec, mask_secret_hint, Config, ProviderConfig};

// ---------------------------------------------------------------------------
// Provider lookup shared by both features
// ---------------------------------------------------------------------------

/// `xiaomiMimo` / `xiaomi-mimo` -> `xiaomi_mimo` (config files may use camelCase keys).
fn snake(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    for c in s.trim().chars() {
        if c.is_ascii_uppercase() {
            if !out.is_empty() && !out.ends_with('_') {
                out.push('_');
            }
            out.push(c.to_ascii_lowercase());
        } else {
            out.push(if c == '-' { '_' } else { c });
        }
    }
    out
}

fn pcfg<'a>(cfg: &'a Config, name: &str) -> Option<&'a ProviderConfig> {
    cfg.providers.get(name).or_else(|| cfg.providers.iter().find(|(k, _)| snake(k) == name).map(|(_, v)| v))
}

fn known_spec(name: &str) -> Option<(&'static str, &'static str)> {
    find_provider_spec(name).map(|s| (s.default_api_base, s.env_key))
}

fn default_base(name: &str) -> Option<String> {
    known_spec(name).map(|s| s.0.trim_end_matches('/')).filter(|s| !s.is_empty()).map(String::from)
}

fn non_empty(s: Option<&str>) -> Option<&str> {
    s.map(str::trim).filter(|s| !s.is_empty())
}

fn env_nonempty(k: &str) -> Option<String> {
    std::env::var(k).ok().filter(|v| !v.trim().is_empty())
}

fn api_key(cfg: &Config, name: &str) -> String {
    if let Some(k) = non_empty(pcfg(cfg, name).and_then(|p| p.api_key.as_deref())) {
        return crate::config::fill_env(k);
    }
    known_spec(name).filter(|s| !s.1.is_empty()).and_then(|s| env_nonempty(s.1)).unwrap_or_default()
}

fn api_base(cfg: &Config, name: &str) -> Option<String> {
    non_empty(pcfg(cfg, name).and_then(|p| p.api_base.as_deref())).map(|b| crate::config::fill_env(b).trim_end_matches('/').to_string())
}

fn provider_row(cfg: &Config, name: &str, label: &str, configured: bool, models: &[&str]) -> Value {
    json!({
        "name": name,
        "label": label,
        "configured": configured,
        "default_model": models.first(),
        "models": models,
        "api_key_hint": mask_secret_hint(pcfg(cfg, name).and_then(|p| p.api_key.as_deref())),
    })
}

fn truncate(s: &str, max: usize) -> &str {
    match s.char_indices().nth(max) {
        Some((i, _)) => &s[..i],
        None => s,
    }
}

fn truthy(v: &Value) -> bool {
    match v {
        Value::Null => false,
        Value::Bool(b) => *b,
        Value::String(s) => !s.is_empty(),
        Value::Array(a) => !a.is_empty(),
        Value::Object(o) => !o.is_empty(),
        Value::Number(n) => n.as_f64() != Some(0.0),
    }
}

fn arr(v: Option<&Value>) -> &[Value] {
    v.and_then(Value::as_array).map(Vec::as_slice).unwrap_or(&[])
}

fn obj(v: Value) -> Map<String, Value> {
    match v {
        Value::Object(m) => m,
        _ => Map::new(),
    }
}

/// Error text from a failed response: `error.message` when the body is JSON.
fn error_detail(text: &str) -> String {
    if let Ok(v) = serde_json::from_str::<Value>(text) {
        match v.get("error") {
            Some(e @ Value::Object(_)) => {
                return e.get("message").and_then(Value::as_str).map(String::from).unwrap_or_else(|| e.to_string())
            }
            Some(Value::String(s)) if !s.is_empty() => return s.clone(),
            _ => {}
        }
    }
    let t = truncate(text.trim(), 500);
    if t.is_empty() { "<empty response body>".into() } else { t.into() }
}

// ---------------------------------------------------------------------------
// Image generation
// ---------------------------------------------------------------------------

/// (name, label, model options; the first is the default model).
const IMAGE_PROVIDERS: &[(&str, &str, &[&str])] = &[
    ("aihubmix", "AiHubMix", &["gpt-image-2-free"]),
    ("openai_codex", "OpenAI Codex", &["gpt-image-2"]),
    ("custom", "Custom OpenAI-Compatible", &[]),
    ("gemini", "Gemini", &["gemini-2.5-flash-image", "imagen-4.0-generate-001"]),
    ("ollama", "Ollama", &["x/z-image-turbo"]),
    ("minimax", "MiniMax", &["image-01", "MiniMax-H3-Image", "MiniMax-H3-Image-Highspeed"]),
    ("openai", "OpenAI", &["gpt-image-2"]),
    ("openrouter", "OpenRouter", &["openai/gpt-5.4-image-2"]),
    ("stepfun", "Step Fun", &["step-image-edit-2", "step-1x-medium"]),
    ("zhipu", "Zhipu AI", &["glm-image", "cogview-4", "cogview-4-250304", "cogview-3-flash"]),
    ("modelscope", "ModelScope", &["Qwen/Qwen-Image-2512"]),
    // Not in nanobot; kept because earlier punibot builds offered it (OpenAI Images API).
    ("siliconflow", "SiliconFlow", &["Kwai-Kolors/Kolors"]),
];

const CODEX_UNSUPPORTED: &str = "OpenAI Codex image generation needs a ChatGPT sign-in, which punibot does not support yet.";
const GEMINI_NATIVE_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";
const OLLAMA_BASE: &str = "http://localhost:11434/api";
const MAX_IMAGE_BYTES: usize = 32 * 1024 * 1024;

/// A configured connection that is not a known provider but has an API base
/// uses the OpenAI Images API (nanobot's "custom" adapter).
fn is_dynamic_image_provider(name: &str) -> bool {
    !IMAGE_PROVIDERS.iter().any(|p| p.0 == name) && known_spec(name).is_none()
}

pub fn image_gen_providers_payload(cfg: &Config) -> Vec<Value> {
    let mut rows: Vec<Value> = IMAGE_PROVIDERS
        .iter()
        .map(|(name, label, models)| {
            let configured = match *name {
                "ollama" => true,
                "openai_codex" => false,
                "custom" => api_base(cfg, name).is_some(),
                _ => !api_key(cfg, name).is_empty(),
            };
            provider_row(cfg, name, label, configured, models)
        })
        .collect();
    for (key, p) in &cfg.providers {
        let name = snake(key);
        if is_dynamic_image_provider(&name) && non_empty(p.api_base.as_deref()).is_some() {
            let label = non_empty(p.display_name.as_deref()).unwrap_or(key);
            rows.push(provider_row(cfg, key, label, true, &[]));
        }
    }
    rows
}

/// Whether a prompt orders a change to a picture that is there already: it
/// speaks of one somebody gave, or begins with the order to change one. In doubt
/// it does not ("vẽ ảnh một người đang sửa ảnh", "Crop circles from above"), for
/// "this logo" may well be the one that is to be painted.
fn asks_for_an_edit(prompt: &str) -> bool {
    const KIND: &str = r"(?:image|photo|photograph|picture|pic|screenshot|selfie|portrait|drawing|painting|logo|scan)s?\b";
    const DO: &str = r"^(?:please |can you |could you |just )*";
    const THERE: &str = r"(?:this|that|these|my|our|the (?:original|existing|source|reference|same|previous|last))";
    // Whose picture it is: "this photo of me" is never one still to be painted.
    const OURS: &str = r"of (?:me|us|him|her|them|my|our|his|their)";
    const PLACE: &str = r"(?:at|to|on|in|near|along|across) the (?:\w+ ){0,2}(?:top|bottom|left|right|side|corner|edge|middle|cent(?:er|re)|background|foreground) of";
    const ANH: &str = r"(?:ảnh|hình|tranh|logo|chân dung)(?: \w+){0,2}";
    const LAM: &str = r"^(?:hãy |vui lòng |làm ơn |nhờ |giúp |cho |bạn |em |mình |tôi |puni |ơi |thử )*";
    const NAY: &str = r"(?:này|kia|đó|ấy|gốc|của (?:tôi|mình|em|anh|chị|bạn))";
    static PLAIN: LazyLock<RegexSet> = LazyLock::new(|| {
        let pic = format!(r"(?: \w+){{0,2}}(?: black and white)? {KIND}");
        RegexSet::new([
            format!(r"\b(?:the|this|that|these|my|our) (?:attached|uploaded|provided|supplied|user'?s){pic}"),
            r"\b(?:image|photo|photograph|picture|pic|screenshot|selfie|logo)s? (?:that |which )?(?:i|you|the user|user) (?:have |has |had |just )*(?:attached|uploaded|sent|provided|shared)\b".into(),
            format!(r"{DO}(?:edit|retouch|modify|remove|erase|delete|replace|crop|brighten) (?:the|this|that|these|those|my|our|his|her|its|their|all|any|every\w*|people|background|text|watermarks?)\b"),
            format!(r"{DO}(?:restore|colou?ri[sz]e|recolou?r|upscale|enlarge|enhance|darken|lighten|sharpen|blur|rotate|flip|resize|convert|fix|improve|clean up|touch up|extend) (?:the|this|that|my|our){pic}"),
            format!(r"\b{ANH} (?:đính kèm|gửi kèm|(?:mà )?(?:tôi|mình|em|anh|chị|bạn|người dùng|khách) (?:vừa |mới |đã )*(?:gửi|đưa|tải lên|đính kèm))\b"),
            format!(r"{LAM}(?:xoá|xóa|loại bỏ|gỡ|bỏ) (?:người|vật|chữ|nền|phông nền|logo|watermark|hình mờ|cái|các|những|hết|mấy|đám|vết|mụn|bóng|dây|xe|cây|con|chiếc|tất cả)\b"),
            format!(r"{LAM}(?:tách nền|cắt (?:bức |tấm |cái )?ảnh|(?:chỉnh sửa|sửa|chỉnh|phục hồi|khôi phục|phục chế|tô màu|lên màu|làm (?:sáng|tối|nét|rõ|mờ|mịn|đẹp)) (?:cho |lại |màu )*(?:bức |tấm |cái )?(?:ảnh|hình|tranh))\b"),
        ])
        .expect("regex")
    });
    // These speak of "this picture", and mean one that exists only when no
    // description of it follows ("Make this picture look like a film: a fox").
    static LOOSE: LazyLock<RegexSet> = LazyLock::new(|| {
        let pic = format!(r"(?: \w+){{0,2}}(?: black and white)? {KIND}");
        RegexSet::new([
            format!(r"{DO}(?:restore|recolou?r|enhance|darken|lighten|sharpen|blur|rotate|flip|convert|improve|clean up|touch up|turn|transform|change|cut|take|swap|adjust|redraw|repaint) (?:(?:the|this|that|these|those|my|our|his|her|its|their|all|background|colou?rs?|faces?)\b[^.!?:,;\n]* )?{THERE}{pic}"),
            format!(r#"{DO}(?:take|use|using|based on) {THERE}(?: \w+)? {KIND}(?:$|[.,;!?"\n]| (?:as|and|to|for|with|in|into|but|make|create|paint|draw|turn|then|so)\b)"#),
            format!(r"{DO}(?:use|using|based on) (?:{THERE}(?: \w+)? {KIND} {OURS}|(?:this|that|these|my|our)(?: \w+)? {KIND} of)\b"),
            format!(r#"{DO}(?:add|put|place)\b[^.!?:,;\n]* (?:to|on|onto|in|into|over|behind|around|under|{PLACE}) {THERE}(?: \w+)? {KIND}(?:$|[.!?"\n]| (?:as|and|so|but|with|for|please|{OURS})\b)"#),
            format!(r"{DO}(?:add|put|place)\b[^.!?:,;\n]* (?:to|onto|{PLACE}) (?:this|that|my|our)(?: \w+)? (?:photo|photograph|selfie)s? of\b"),
            format!(r"{DO}make (?:the|this|that|my|our){pic} (?:look|more|less|a (?:bit|little|lot)|much|slightly|\w+er|black|into|transparent|like)\b"),
            // "Make the colors in this photo more vivid", or "… warm" and not a word more.
            format!(
                r"{DO}(?:make|give) (?:the|his|her|my|our)(?: \w+){{1,3}} (?:in|of) {THERE}(?: \w+)? {KIND}(?: {OURS} \w+(?: \w+)?)? (?:look|more|less|a (?:bit|little|lot)|much|slightly|(?:bett|bigg|bold|bright|clean|clear|cold|cool|dark|deep|larg|light|nic|old|rich|sharp|small|smooth|soft|strong|warm|whit|young)er)\b"
            ),
            format!(
                r"{DO}(?:make|give) the (?:\w+ ){{0,3}}(?:(?:sun)?light|lighting|tones?|colou?rs?|contrast|mood|style|sky|text|side|top|bottom|middle|corner|cent(?:er|re)|foreground|background) (?:in|of) {THERE}(?: \w+)? {KIND}(?: {OURS} \w+)?(?: \w+){{1,4}}\W*$"
            ),
            format!(r"{LAM}làm (?:cho )?(?:bức |tấm |cái )?{ANH} (?:này|kia|đó) (?:sáng|tối|nét|rõ|mờ|mịn|đẹp|ấm|trong|to|nhỏ)\b"),
            format!(
                r"{LAM}(?:xoá|xóa|bỏ|gỡ|cắt|sửa|chỉnh|đổi|ghép|tách|làm (?:sáng|tối|nét|rõ|mờ|mịn|đẹp)|xoay|lật|vẽ lại|phóng to|thu nhỏ|thay (?:đổi )?(?:nền|phông|màu|phong cách|áo|quần|tóc|mặt|người|bầu trời|chữ|cái|chiếc|con))\b[^.!?:,;\n]* {ANH} {NAY}\b"
            ),
            format!(r#"{LAM}(?:thêm|tăng|giảm)\b[^.!?:,;\n]* {ANH} {NAY}(?:$|[.!?"\n ])"#),
            format!(r"{LAM}(?:biến|chuyển|dùng|lấy|từ|dựa (?:vào|trên|theo))(?: (?:nền|phông|màu))?(?: (?:bức|tấm|cái))? {ANH} {NAY}\b"),
            // Somebody in a photo, not "một con cáo trong bức tranh này, tuyết rơi".
            format!(
                r#"{LAM}(?:lấy|dùng|cho) (?:nét mặt|một (?:người|con|cái|chiếc|cô|chú|em|bé))\b[^.!?:,;\n]* (?:trong|ở|trên|từ) (?:bức |tấm |cái )?(?:ảnh|hình|chân dung)(?: \w+){{0,2}} {NAY}(?:$|[.!?"\n]| \w|, (?:đặt|ghép|đưa|để|cho|làm|biến|rồi)\b)"#
            ),
        ])
        .expect("regex")
    });
    // Something in "this picture" is taken, moved or made into something else,
    // whatever is said behind it.
    static PARTS: LazyLock<RegexSet> = LazyLock::new(|| {
        const WHO: &str = r"(?:(?:the|that|those|his|her|their|my)(?: \w+){1,3}|me|him|her|them)";
        let there = format!(r"{THERE}(?: \w+)? {KIND}");
        RegexSet::new([
            format!(r"{DO}(?:use|using|take)\b[^.!?:,;\n]* {WHO} (?:in|from|of) {there}"),
            format!(r"{DO}(?:give|dress|make) {WHO} (?:in|from) {there}"),
            format!(r"{DO}(?:add|put|place)\b[^.!?:,;\n]* (?:to|on|onto|over|behind|beside|around) {WHO} (?:in|from) {there}"),
            format!(r"{DO}(?:put|place) {WHO} (?:in|from) {there} (?:in|into|on|onto|at|to|next|near|behind|beside|under|against)\b"),
            format!(r"{LAM}(?:biến|chuyển|lấy|dùng|cho|thay(?: thế)?)\b[^.!?:,;\n]* (?:trong|của|ở|trên|từ) (?:bức |tấm |cái )?{ANH} {NAY}\b"),
        ])
        .expect("regex")
    });
    // But how a new one is to look is said with the same words: "dùng gam màu
    // lạnh trong bức tranh này", "add a tree on the left in this painting".
    static LOOK: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(&format!(
            r"{LAM}(?:chuyển (?:động|mùa)|biến đổi|thay vì)\b|{LAM}(?:dùng|lấy|cho) (?:một|vài|nhiều|tông|gam|màu|ánh|nét|góc|bối cảnh|bố cục|phong cách|chất liệu|kỹ thuật)\b[^.!?:,;\n]* (?:trong|ở|trên) (?:bức |tấm |cái )?{ANH} {NAY}\b|\b(?:light|lighting|palette|style|tones?|colou?rs?|ratio|mood|composition|technique|angle|perspective|low|high|left|right|side|top|bottom|cent(?:er|re)|middle|corner|foreground|background) in {THERE} "
        ))
        .expect("regex")
    });
    // Where somebody stands says only who is meant: "the woman on the right in this photo".
    static STANDS: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"\b(the(?: \w+){1,3}) (?:on|at|in|to) the (?:left|right|top|bottom|middle|cent(?:er|re)|back|front|foreground|background)(?: side)?( (?:in|from) )").expect("regex")
    });
    static ORDER: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^\W*(?:add|remove|make|change|keep|replace|erase|delete|crop|brighten|darken|blur|turn|put|give|cut|thêm|xoá|xóa|bỏ|gỡ|đổi|thay|làm|giữ|cắt|tăng|giảm|chỉnh|sửa|chỉ|cho|để)\b").expect("regex")
    });
    let text = crate::workspaces::composed(prompt).to_lowercase();
    let text = text.trim_start_matches(|c: char| !c.is_alphanumeric());
    let described = || text.split_once(':').is_some_and(|(_, what)| what.split_whitespace().nth(1).is_some() && !ORDER.is_match(what));
    let who = STANDS.replace(text, "${1}${2}");
    PLAIN.is_match(text) || (LOOSE.is_match(text) || PARTS.is_match(&who) && !LOOK.is_match(&who)) && !described()
}

/// The answer to such a prompt. No picture goes along with it, so another one
/// would be painted and pass for the changed one.
const NO_EDITS: &str = "Nothing was painted: the prompt asks for a change to a picture that is there already, and this tool gets words only, never a picture. It would paint a different one. Tell the user so. To crop, turn, scale, brighten or convert a picture, run a script with exec (Pillow, or System.Drawing in PowerShell). If a new picture is meant, describe everything there is to see in it and do not speak of one that exists.";

/// Why there are no more pictures when the user did not want to wait for them.
const PRESSED_STOP: &str = "the user pressed Stop before it was there. Do not order it again unless they ask for it";

/// `cancel`: the user's Stop. It ends the painting, and what is there by then is
/// told all the same.
pub async fn generate_image(
    http: &reqwest::Client,
    cfg: &Config,
    prompt: &str,
    size: Option<&str>,
    aspect_ratio: Option<&str>,
    n: u32,
    cancel: Option<&watch::Receiver<bool>>,
) -> Result<Value, String> {
    if asks_for_an_edit(prompt) {
        return Err(NO_EDITS.into());
    }
    generate_image_with_refs(http, cfg, prompt, size, aspect_ratio, n, &[], cancel).await
}

/// The pictures a result of `generate_image` names.
pub(crate) fn pictures_in(result: &str) -> Vec<PathBuf> {
    // (A hook of the owner's may have added words behind it.)
    let answer = serde_json::Deserializer::from_str(result).into_iter::<Value>().next().and_then(Result::ok).unwrap_or_default();
    arr(answer.get("paths")).iter().filter_map(Value::as_str).map(PathBuf::from).collect()
}

/// `generate_image` with reference images (already checked against the
/// workspace boundary by the caller).
#[allow(clippy::too_many_arguments)]
pub async fn generate_image_with_refs(
    http: &reqwest::Client,
    cfg: &Config,
    prompt: &str,
    size: Option<&str>,
    aspect_ratio: Option<&str>,
    n: u32,
    reference_images: &[PathBuf],
    cancel: Option<&watch::Receiver<bool>>,
) -> Result<Value, String> {
    let ig = &cfg.tools.image_generation;
    let ctx = ImageCtx::new(http, cfg)?;
    let max = ig.max_images_per_turn.max(1);
    let count = n.max(1);
    if count > max {
        return Err(format!("count exceeds tools.imageGeneration.maxImagesPerTurn ({max})"));
    }
    let model = non_empty(Some(ig.model.as_str()))
        .or_else(|| IMAGE_PROVIDERS.iter().find(|p| p.0 == ctx.name).and_then(|p| p.2.first().copied()))
        .ok_or("No image generation model configured (tools.imageGeneration.model).")?
        .to_string();
    let ar = non_empty(aspect_ratio).or(non_empty(Some(ig.default_aspect_ratio.as_str())));
    let sz = non_empty(size).or(non_empty(Some(ig.default_image_size.as_str())));
    let refs = reference_images.iter().map(|p| RefImage::load(p)).collect::<Result<Vec<_>, _>>()?;

    let save_dir = PathBuf::from(&ig.save_dir);
    let _ = std::fs::create_dir_all(&save_dir);
    let mut paths: Vec<String> = Vec::new();
    let mut texts: Vec<String> = Vec::new();
    // What was painted is there and may have been paid for: an error behind it
    // (too many requests, a download that broke off) must not hide it.
    let mut failed: Option<String> = None;
    while (paths.len() as u32) < count && failed.is_none() {
        let stop = async {
            match cancel.cloned() {
                Some(mut c) => crate::providers::stopped(&mut c).await,
                None => std::future::pending().await,
            }
        };
        // (After Stop no other one is ordered; one that has just come counts.)
        let painted = if cancel.is_some_and(|c| *c.borrow()) {
            Err(PRESSED_STOP.to_string())
        } else {
            tokio::select! {
                biased;
                r = ctx.generate(&model, prompt, &refs, ar, sz) => r,
                _ = stop => Err(PRESSED_STOP.to_string()),
            }
        };
        let (images, text) = match painted {
            Ok(r) => r,
            Err(e) => {
                failed = Some(e);
                break;
            }
        };
        if !text.is_empty() {
            texts.push(text);
        }
        for image in images {
            if paths.len() as u32 >= count {
                break;
            }
            match image.and_then(|url| save_data_url(&save_dir, &url)) {
                Ok(p) => paths.push(p.to_string_lossy().to_string()),
                Err(e) => failed = failed.or(Some(e)),
            }
        }
    }
    let (made, missing) = (paths.len(), count - paths.len() as u32);
    if made == 0 {
        return Err(failed.unwrap_or_default());
    }
    let mut out = json!({ "ok": true, "provider": ctx.name, "model": model, "paths": paths });
    if let Some(e) = failed.filter(|_| missing > 0) {
        out["missing"] = json!(missing);
        out["note"] = json!(if e == PRESSED_STOP {
            format!("{made} of {count} pictures are there, then the user pressed Stop. In a chat of the app he sees them already; in a chat channel send them with the message tool when he still wants them. Do not order again what is there, and the rest only when he asks for it.")
        } else {
            format!("{made} of {count} pictures are there, {missing} could not be made: \"error\" says why. Show the user what is there and tell him what is missing. Do not order again what is there.")
        });
        out["error"] = json!(e);
    }
    if !texts.is_empty() {
        out["text"] = json!(texts.join("\n"));
    }
    Ok(out)
}

struct RefImage {
    name: String,
    mime: &'static str,
    bytes: Vec<u8>,
}

impl RefImage {
    fn load(path: &Path) -> Result<Self, String> {
        let bytes = std::fs::read(path).map_err(|e| format!("reference image not found: {} ({e})", path.display()))?;
        let mime = image_mime(&bytes).ok_or_else(|| format!("unsupported reference image: {}", path.display()))?;
        let name = path.file_name().map(|n| n.to_string_lossy().to_string()).unwrap_or_else(|| "image.png".into());
        Ok(Self { name, mime, bytes })
    }
    fn b64(&self) -> String {
        B64.encode(&self.bytes)
    }
    fn data_url(&self) -> String {
        format!("data:{};base64,{}", self.mime, self.b64())
    }
}

fn image_mime(b: &[u8]) -> Option<&'static str> {
    if b.starts_with(b"\x89PNG\r\n\x1a\n") {
        Some("image/png")
    } else if b.starts_with(&[0xFF, 0xD8, 0xFF]) {
        Some("image/jpeg")
    } else if b.starts_with(b"GIF87a") || b.starts_with(b"GIF89a") {
        Some("image/gif")
    } else if b.len() >= 12 && &b[0..4] == b"RIFF" && &b[8..12] == b"WEBP" {
        Some("image/webp")
    } else if b.starts_with(b"BM") && b.len() > 14 {
        Some("image/bmp")
    } else {
        None
    }
}

/// Validate a base64 image payload and wrap it as a data URL.
fn b64_image_data_url(value: &str) -> Result<String, String> {
    let encoded: String = value.split_whitespace().collect();
    let raw = B64.decode(&encoded).map_err(|_| "generated image payload was not valid base64".to_string())?;
    let mime = image_mime(&raw).ok_or("generated image payload was not a supported image")?;
    Ok(format!("data:{mime};base64,{encoded}"))
}

pub(crate) fn save_data_url(dir: &Path, url: &str) -> Result<PathBuf, String> {
    let (mime, data) = url
        .strip_prefix("data:")
        .and_then(|r| r.split_once(";base64,"))
        .ok_or("generated image is not a base64 data URL")?;
    let encoded: String = data.split_whitespace().collect();
    let bytes = B64.decode(encoded).map_err(|_| "generated image payload was not valid base64".to_string())?;
    let ext = match image_mime(&bytes).unwrap_or(mime) {
        "image/jpeg" | "image/jpg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/bmp" => "bmp",
        _ => "png",
    };
    let path = dir.join(format!("img_{}.{ext}", uuid::Uuid::new_v4().simple()));
    std::fs::write(&path, bytes).map_err(|e| format!("cannot save generated image: {e}"))?;
    Ok(path)
}

/// Download a provider-hosted image (SSRF-checked on every hop, 32 MiB cap).
async fn download_image(cfg: &Config, url: &str) -> Result<String, String> {
    use futures_util::StreamExt;
    let mut current = url.to_string();
    for _ in 0..=5 {
        let (u, addrs) = crate::tools::web::resolve_url_target(&current, false, &cfg.tools.ssrf_whitelist)
            .await
            .map_err(|e| format!("blocked unsafe generated image URL: {e}"))?;
        let mut b = reqwest::Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(120))
            .no_proxy();
        if let Some(h) = u.host_str().filter(|h| h.parse::<std::net::IpAddr>().is_err()) {
            b = b.resolve_to_addrs(h, &addrs);
        }
        let client = b.build().map_err(|e| e.to_string())?;
        let resp = client.get(u.clone()).send().await.map_err(|e| format!("failed to download generated image: {e}"))?;
        let status = resp.status();
        if status.is_redirection() {
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or("generated image URL redirected without a location")?;
            current = u.join(loc).map_err(|e| e.to_string())?.to_string();
            continue;
        }
        if !status.is_success() {
            return Err(format!("failed to download generated image (HTTP {})", status.as_u16()));
        }
        let limit = "generated image exceeded the 32 MiB download limit";
        if resp.content_length().is_some_and(|l| l as usize > MAX_IMAGE_BYTES) {
            return Err(limit.into());
        }
        let mut raw = Vec::new();
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.map_err(|e| format!("failed to download generated image: {e}"))?;
            if raw.len() + chunk.len() > MAX_IMAGE_BYTES {
                return Err(limit.into());
            }
            raw.extend_from_slice(&chunk);
        }
        let mime = image_mime(&raw).ok_or("generated image URL did not return a supported image")?;
        return Ok(format!("data:{mime};base64,{}", B64.encode(&raw)));
    }
    Err("generated image URL exceeded the redirect limit".into())
}

struct ImageCtx<'a> {
    http: &'a reqwest::Client,
    cfg: &'a Config,
    name: String,
    kind: &'static str,
    label: String,
    key: String,
    base: String,
    headers: Vec<(String, String)>,
    query: Vec<(String, String)>,
    extra: Map<String, Value>,
}

impl<'a> ImageCtx<'a> {
    fn new(http: &'a reqwest::Client, cfg: &'a Config) -> Result<Self, String> {
        let ig = &cfg.tools.image_generation;
        let mut name = snake(&ig.provider);
        if matches!(name.as_str(), "codex" | "openaicodex") {
            name = "openai_codex".into();
        }
        let entry = IMAGE_PROVIDERS.iter().find(|p| p.0 == name);
        let p = pcfg(cfg, &name);
        let pb = api_base(cfg, &name);
        let kind: &'static str = match entry {
            Some(e) if e.0 == "siliconflow" => "custom",
            Some(e) => e.0,
            None if is_dynamic_image_provider(&name) && pb.is_some() => "custom",
            None => return Err(format!("unsupported image generation provider '{}'", ig.provider)),
        };
        if kind == "openai_codex" {
            return Err(CODEX_UNSUPPORTED.into());
        }
        let label = entry
            .map(|e| e.1.to_string())
            .or_else(|| non_empty(p.and_then(|p| p.display_name.as_deref())).map(String::from))
            .unwrap_or_else(|| name.clone());
        let key = api_key(cfg, &name);
        if key.is_empty() && !matches!(kind, "ollama" | "custom") {
            return Err(format!("{label} API key is not configured. Set providers.{name}.apiKey."));
        }
        let base = match kind {
            "gemini" => pb.unwrap_or_else(|| GEMINI_NATIVE_BASE.into()),
            "ollama" => pb.map(|b| ollama_base(&b)).unwrap_or_else(|| OLLAMA_BASE.into()),
            _ => pb.or_else(|| default_base(&name)).unwrap_or_default(),
        };
        if kind == "custom" && base.is_empty() {
            return Err(format!("Custom image generation API base is not configured. Set providers.{name}.apiBase."));
        }
        // (`${NAME}` is filled in as for a chat, `resolve_model_runtime`.)
        let filled = |(k, v): (&String, &String)| (k.clone(), crate::config::fill_env(v));
        let mut headers: Vec<(String, String)> = Vec::new();
        for h in [p.and_then(|p| p.extra_headers.as_ref()), ig.extra_headers.as_ref()].into_iter().flatten() {
            headers.extend(h.iter().map(filled));
        }
        let query: Vec<(String, String)> = p.and_then(|p| p.extra_query.as_ref()).map(|q| q.iter().map(filled).collect()).unwrap_or_default();
        if let Some(why) = crate::config::unset_env(&label, &base, [&key].into_iter().chain(headers.iter().chain(&query).map(|(_, v)| v))) {
            return Err(why);
        }
        let mut extra = Map::new();
        for b in [p.and_then(|p| p.extra_body.as_ref()), ig.extra_body.as_ref()].into_iter().flatten() {
            if let Some(o) = b.as_object() {
                extra.extend(o.clone());
            }
        }
        extra.values_mut().for_each(crate::config::fill_env_in);
        Ok(Self { http, cfg, name, kind, label, key, base, headers, query, extra })
    }

    /// Request with default headers, then the configured extra headers
    /// (which replace defaults of the same name) and extra query.
    fn request(&self, method: Method, url: &str, defaults: &[(&str, &str)], secs: u64) -> RequestBuilder {
        let mut h = HeaderMap::new();
        let extra = self.headers.iter().map(|(k, v)| (k.as_str(), v.as_str()));
        for (k, v) in defaults.iter().copied().chain(extra) {
            if let (Ok(n), Ok(v)) = (HeaderName::from_bytes(k.as_bytes()), HeaderValue::from_str(v)) {
                h.insert(n, v);
            }
        }
        let rb = self.http.request(method, url).headers(h).timeout(Duration::from_secs(secs));
        if self.query.is_empty() { rb } else { rb.query(&self.query) }
    }

    /// Merge `extraBody` into a request body and drop null values (so extra
    /// body can opt out of defaults such as `response_format`).
    fn body(&self, mut base: Map<String, Value>) -> Value {
        base.extend(self.extra.clone());
        base.retain(|_, v| !v.is_null());
        Value::Object(base)
    }

    fn send_err(&self, e: reqwest::Error) -> String {
        if e.is_timeout() {
            format!("{} image generation timed out", self.label)
        } else {
            format!("{} image generation request failed: {e}", self.label)
        }
    }

    async fn read(&self, resp: reqwest::Response) -> Result<Value, String> {
        let status = resp.status();
        let text = resp.text().await.map_err(|e| self.send_err(e))?;
        if !status.is_success() {
            return Err(format!("{} image generation failed (HTTP {}): {}", self.label, status.as_u16(), error_detail(&text)));
        }
        serde_json::from_str(&text).map_err(|e| format!("{} image generation returned invalid JSON: {e}", self.label))
    }

    async fn post_json(&self, url: &str, headers: &[(&str, &str)], body: Value, secs: u64) -> Result<Value, String> {
        let resp = self.request(Method::POST, url, headers, secs).json(&body).send().await.map_err(|e| self.send_err(e))?;
        self.read(resp).await
    }

    /// One provider call. Returns image data URLs (or why one of them could not
    /// be fetched) and any text the model sent.
    async fn generate(
        &self,
        model: &str,
        prompt: &str,
        refs: &[RefImage],
        ar: Option<&str>,
        size: Option<&str>,
    ) -> Result<(Vec<Result<String, String>>, String), String> {
        let base = &self.base;
        let auth = format!("Bearer {}", self.key);
        let ct = ("Content-Type", "application/json");
        let bearer = [("Authorization", auth.as_str()), ct];
        let ct_only = [ct];
        let ref_urls = || refs.iter().map(|r| Value::String(r.data_url())).collect::<Vec<_>>();
        let one_or_list = |mut v: Vec<Value>| if v.len() == 1 { v.remove(0) } else { Value::Array(v) };

        let (payload, images, text): (Value, Vec<String>, String) = match self.kind {
            "openrouter" => {
                let content = if refs.is_empty() {
                    json!(prompt)
                } else {
                    let mut blocks = vec![json!({"type": "text", "text": prompt})];
                    blocks.extend(ref_urls().into_iter().map(|u| json!({"type": "image_url", "image_url": {"url": u}})));
                    Value::Array(blocks)
                };
                let mut b = obj(json!({
                    "model": model,
                    "messages": [{"role": "user", "content": content}],
                    "modalities": ["image", "text"],
                    "stream": false,
                }));
                let mut ic = Map::new();
                if let Some(a) = ar {
                    ic.insert("aspect_ratio".into(), json!(a));
                }
                if let Some(s) = size {
                    ic.insert("image_size".into(), json!(s));
                }
                if !ic.is_empty() {
                    b.insert("image_config".into(), Value::Object(ic));
                }
                let h = [
                    bearer[0],
                    ct,
                    ("HTTP-Referer", "https://github.com/HKUDS/nanobot"),
                    ("X-OpenRouter-Title", "punibot"),
                    ("X-OpenRouter-Categories", "cli-agent,personal-agent"),
                ];
                let p = self.post_json(&format!("{base}/chat/completions"), &h, self.body(b), 120).await?;
                let (imgs, text) = openrouter_images(&p);
                (p, imgs, text)
            }
            "aihubmix" => {
                let mut input = obj(json!({"prompt": prompt, "n": 1, "size": aihubmix_size(ar, size)}));
                if !refs.is_empty() {
                    input.insert("image".into(), one_or_list(ref_urls()));
                }
                let body = json!({ "input": self.body(input) });
                let url = format!("{base}/models/{}/predictions", aihubmix_model_path(model));
                let p = self.post_json(&url, &bearer, body, 300).await?;
                let imgs = aihubmix_images(&p)?;
                (p, imgs, String::new())
            }
            "gemini" => {
                let h = [("x-goog-api-key", self.key.as_str()), ct];
                if model.to_lowercase().contains("imagen") {
                    // Imagen models ignore reference images.
                    let mut params = obj(json!({"sampleCount": 1}));
                    if let Some(a) = ar.filter(|a| GEMINI_IMAGEN_RATIOS.contains(a)) {
                        params.insert("aspectRatio".into(), json!(a));
                    }
                    let b = obj(json!({"instances": [{"prompt": prompt}], "parameters": params}));
                    let p = self.post_json(&format!("{base}/models/{model}:predict"), &h, self.body(b), 120).await?;
                    let imgs = imagen_images(&p);
                    (p, imgs, String::new())
                } else {
                    let mut parts: Vec<Value> = refs.iter().map(|r| json!({"inlineData": {"mimeType": r.mime, "data": r.b64()}})).collect();
                    parts.push(json!({"text": prompt}));
                    let mut gc = obj(json!({"responseModalities": ["TEXT", "IMAGE"]}));
                    let ic = gemini_flash_image_config(model, ar, size);
                    if !ic.is_empty() {
                        gc.insert("imageConfig".into(), Value::Object(ic));
                    }
                    let b = obj(json!({"contents": [{"role": "user", "parts": parts}], "generationConfig": gc}));
                    let p = self.post_json(&format!("{base}/models/{model}:generateContent"), &h, self.body(b), 120).await?;
                    let (imgs, text) = gemini_flash_images(&p);
                    (p, imgs, text)
                }
            }
            "ollama" => {
                if !refs.is_empty() {
                    return Err("Ollama image generation does not support reference images".into());
                }
                let (w, h) = ollama_dimensions(ar, size);
                let mut body = self.body(obj(json!({"model": model, "prompt": prompt, "width": w, "height": h, "steps": 0})));
                body["stream"] = json!(false);
                let hdrs: &[(&str, &str)] = if self.key.is_empty() { &ct_only } else { &bearer };
                let p = self.post_json(&format!("{base}/generate"), hdrs, body, 300).await?;
                let imgs = ollama_images(&p)?;
                let text = p.get("response").and_then(Value::as_str).unwrap_or("").to_string();
                (p, imgs, text)
            }
            "minimax" if model == "MiniMax-H3-Image" || model == "MiniMax-H3-Image-Highspeed" => {
                if refs.len() > 16 {
                    return Err("MiniMax H3 accepts at most 16 reference images".into());
                }
                let mut b = obj(json!({"model": model, "prompt": prompt, "response_format": "b64_json"}));
                match size {
                    Some(s) if !["1K", "2K", "4K"].contains(&s) => {
                        b.insert("size".into(), json!(s));
                    }
                    _ => {
                        if let Some(a) = ar {
                            b.insert("aspect_ratio".into(), json!(a));
                        }
                        if let Some(s) = size {
                            b.insert("area".into(), json!(s));
                        }
                    }
                }
                if !refs.is_empty() {
                    b.insert("images".into(), Value::Array(ref_urls().into_iter().map(|u| json!({"image_url": u})).collect()));
                }
                let body = self.body(b);
                validate_minimax_h3_body(&body)?;
                let endpoint = if refs.is_empty() { "generations" } else { "edits" };
                let p = self.post_json(&format!("{base}/images/{endpoint}"), &bearer, body, 660).await.map_err(|e| {
                    if e.ends_with("timed out") { "MiniMax H3 timed out; generation may still complete and be billed".into() } else { e }
                })?;
                let imgs = openai_images(&p)?;
                if imgs.is_empty() {
                    let errs: Vec<Value> = arr(p.get("data")).iter().filter_map(|i| i.get("error").filter(|e| truthy(e)).cloned()).collect();
                    if !errs.is_empty() {
                        return Err(format!("MiniMax H3 returned no images: {}", Value::Array(errs)));
                    }
                }
                (p, imgs, String::new())
            }
            "minimax" => {
                let mut b = obj(json!({
                    "model": model,
                    "prompt": prompt,
                    "response_format": "base64",
                    "aspect_ratio": minimax_aspect_ratio(ar),
                }));
                if !refs.is_empty() {
                    let subj: Vec<Value> = ref_urls().into_iter().map(|u| json!({"type": "character", "image_file": u})).collect();
                    b.insert("subject_reference".into(), Value::Array(subj));
                }
                let p = self.post_json(&format!("{base}/image_generation"), &bearer, self.body(b), 300).await?;
                let imgs = minimax_images(&p)?;
                (p, imgs, String::new())
            }
            "openai" => {
                let m = model.strip_prefix("openai/").or_else(|| model.strip_prefix("openai_codex/")).unwrap_or(model);
                let gpt = openai_is_gpt_image_model(m);
                let mut b = obj(json!({"model": m, "prompt": prompt}));
                if !gpt {
                    b.insert("response_format".into(), json!("b64_json"));
                    b.insert("n".into(), json!(1));
                }
                b.insert("size".into(), json!(openai_size(m, ar, size)));
                let body = self.body(b);
                let p = if refs.is_empty() {
                    self.post_json(&format!("{base}/images/generations"), &bearer, body, 120).await?
                } else {
                    if !gpt {
                        return Err(format!("OpenAI model '{m}' does not support reference images; use a GPT Image model"));
                    }
                    let mut form = reqwest::multipart::Form::new();
                    for (k, v) in body.as_object().into_iter().flatten() {
                        let s = match v {
                            Value::String(s) => s.clone(),
                            Value::Bool(_) | Value::Number(_) => v.to_string(),
                            _ => continue,
                        };
                        form = form.text(k.clone(), s);
                    }
                    for r in refs {
                        let part = reqwest::multipart::Part::bytes(r.bytes.clone()).file_name(r.name.clone()).mime_str(r.mime).map_err(|e| e.to_string())?;
                        form = form.part("image[]", part);
                    }
                    let resp = self
                        .request(Method::POST, &format!("{base}/images/edits"), &bearer[..1], 120)
                        .multipart(form)
                        .send()
                        .await
                        .map_err(|e| self.send_err(e))?;
                    self.read(resp).await?
                };
                let imgs = openai_images(&p)?;
                (p, imgs, String::new())
            }
            "stepfun" => {
                let mut b = obj(json!({
                    "model": model,
                    "prompt": prompt,
                    "response_format": "b64_json",
                    "n": 1,
                    "size": sized(STEPFUN_SIZES, ar, size, "1024x1024"),
                }));
                if let Some(r) = refs.first().filter(|_| model.contains("1x")) {
                    b.insert("style_reference".into(), json!({"source_url": r.data_url()}));
                }
                let p = self.post_json(&format!("{base}/images/generations"), &bearer, self.body(b), 120).await?;
                let imgs = openai_images(&p)?;
                (p, imgs, String::new())
            }
            "zhipu" => {
                if !refs.is_empty() {
                    return Err("Zhipu image generation does not support reference images".into());
                }
                let b = obj(json!({"model": model, "prompt": prompt, "size": sized(ZHIPU_SIZES, ar, size, "1280x1280")}));
                let p = self.post_json(&format!("{base}/images/generations"), &bearer, self.body(b), 300).await?;
                let imgs = openai_images(&p)?;
                (p, imgs, String::new())
            }
            "modelscope" => {
                let mut b = obj(json!({"model": model, "prompt": prompt, "size": sized(MODELSCOPE_SIZES, ar, size, "1024x1024")}));
                if !refs.is_empty() {
                    b.insert("image_url".into(), one_or_list(ref_urls()));
                }
                let h = [bearer[0], ct, ("X-ModelScope-Async-Mode", "true")];
                let task = self.post_json(&format!("{base}/images/generations"), &h, self.body(b), 300).await?;
                let id = match task.get("task_id") {
                    Some(Value::String(s)) if !s.is_empty() => s.clone(),
                    Some(Value::Number(n)) => n.to_string(),
                    _ => return Err(format!("ModelScope did not return a task_id: {}", truncate(&task.to_string(), 500))),
                };
                let poll_url = format!("{base}/tasks/{id}");
                let ph = [bearer[0], ("X-ModelScope-Task-Type", "image_generation")];
                let mut done = None;
                for _ in 0..60 {
                    if let Ok(resp) = self.request(Method::GET, &poll_url, &ph, 60).send().await {
                        let d = self.read(resp).await.map_err(|e| format!("ModelScope task polling failed: {e}"))?;
                        match d.get("task_status").and_then(Value::as_str) {
                            Some("SUCCEED") => {
                                done = Some(d);
                                break;
                            }
                            Some("FAILED") => return Err(format!("ModelScope image generation task failed: {d}")),
                            _ => {}
                        }
                    }
                    tokio::time::sleep(Duration::from_secs(5)).await;
                }
                let d = done.ok_or("ModelScope image generation timed out after 60 polls")?;
                (task, modelscope_images(&d), String::new())
            }
            _ => {
                // "custom": OpenAI-compatible Images API; reference images are ignored.
                let hdrs: &[(&str, &str)] = if self.key.is_empty() { &ct_only } else { &bearer };
                let b = obj(json!({
                    "model": model,
                    "prompt": prompt,
                    "response_format": "b64_json",
                    "n": 1,
                    "size": custom_size(ar, size),
                }));
                let p = self.post_json(&format!("{base}/images/generations"), hdrs, self.body(b), 120).await?;
                let imgs = openai_images(&p)?;
                (p, imgs, String::new())
            }
        };

        let mut out = Vec::with_capacity(images.len());
        for img in images {
            out.push(if img.starts_with("data:") { Ok(img) } else { download_image(self.cfg, &img).await });
        }
        if out.is_empty() {
            return Err(match payload.get("error").filter(|e| truthy(e)) {
                Some(e) => format!("{} returned no images: {e}", self.name),
                None => format!("{} returned no images for this request", self.name),
            });
        }
        Ok((out, text))
    }
}

fn ollama_base(base: &str) -> String {
    match base.strip_suffix("/v1") {
        Some(b) => format!("{b}/api"),
        None => base.to_string(),
    }
}

// --- size / aspect-ratio mapping ---

type SizeMap = &'static [(&'static str, &'static str)];

const AIHUBMIX_SIZES: SizeMap = &[("1:1", "1024x1024"), ("3:4", "1024x1536"), ("9:16", "1024x1536"), ("4:3", "1536x1024"), ("16:9", "1536x1024")];
const STEPFUN_SIZES: SizeMap = &[("1:1", "1024x1024"), ("16:9", "1280x800"), ("9:16", "800x1280"), ("3:4", "768x1360"), ("4:3", "1360x768")];
const ZHIPU_SIZES: SizeMap = &[("1:1", "1280x1280"), ("16:9", "1728x960"), ("9:16", "960x1728"), ("3:4", "1088x1472"), ("4:3", "1472x1088")];
const MODELSCOPE_SIZES: SizeMap = &[("1:1", "1328x1328"), ("16:9", "1664x928"), ("9:16", "928x1664"), ("3:4", "1140x1472"), ("4:3", "1472x1140")];
const DALLE3_SIZES: SizeMap = &[("1:1", "1024x1024"), ("16:9", "1792x1024"), ("9:16", "1024x1792"), ("3:4", "1024x1792"), ("4:3", "1792x1024")];
const GPT_IMAGE_SIZES: SizeMap = &[("1:1", "1024x1024"), ("16:9", "1536x1024"), ("9:16", "1024x1536"), ("3:4", "1024x1536"), ("4:3", "1536x1024")];
const DALLE2_SUPPORTED: &[&str] = &["256x256", "512x512", "1024x1024"];
const DALLE3_SUPPORTED: &[&str] = &["1024x1024", "1792x1024", "1024x1792"];
const GPT_IMAGE_SUPPORTED: &[&str] = &["1024x1024", "1536x1024", "1024x1536", "auto"];
const MINIMAX_RATIOS: &[&str] = &["1:1", "16:9", "4:3", "3:2", "2:3", "3:4", "9:16", "21:9"];
const GEMINI_IMAGEN_RATIOS: &[&str] = &["1:1", "9:16", "16:9", "3:4", "4:3"];
const GEMINI_FLASH_RATIOS: &[&str] = &["1:1", "2:3", "3:2", "3:4", "4:3", "4:5", "5:4", "9:16", "16:9", "21:9"];
const GEMINI_31_EXTRA_RATIOS: &[&str] = &["1:4", "4:1", "1:8", "8:1"];

fn lookup(map: SizeMap, key: Option<&str>) -> Option<&'static str> {
    let key = key?;
    map.iter().find(|(k, _)| *k == key).map(|(_, v)| *v)
}

/// Explicit `WxH` sizes pass through; otherwise map the aspect ratio.
fn sized(map: SizeMap, ar: Option<&str>, size: Option<&str>, default: &str) -> String {
    match size {
        Some(s) if s.to_lowercase().contains('x') => s.to_string(),
        _ => lookup(map, ar).unwrap_or(default).to_string(),
    }
}

fn aihubmix_size(ar: Option<&str>, size: Option<&str>) -> String {
    sized(AIHUBMIX_SIZES, ar, size, "auto")
}

fn aihubmix_model_path(model: &str) -> String {
    if !model.contains('/') && (model.starts_with("gpt-image-") || model.starts_with("dall-e-")) {
        format!("openai/{model}")
    } else {
        model.to_string()
    }
}

fn openai_is_gpt_image_model(model: &str) -> bool {
    let m = model.to_lowercase();
    m.starts_with("gpt-image") || m.starts_with("chatgpt-image")
}

fn openai_size(model: &str, ar: Option<&str>, size: Option<&str>) -> String {
    let m = model.to_lowercase();
    let (map, supported): (SizeMap, Option<&[&str]>) = if m.starts_with("dall-e-2") {
        (&[], Some(DALLE2_SUPPORTED))
    } else if m.starts_with("dall-e-3") {
        (DALLE3_SIZES, Some(DALLE3_SUPPORTED))
    } else if m.starts_with("gpt-image-2") {
        (GPT_IMAGE_SIZES, None)
    } else {
        (GPT_IMAGE_SIZES, Some(GPT_IMAGE_SUPPORTED))
    };
    if let Some(s) = size.map(|s| s.trim().to_lowercase()).filter(|s| !s.is_empty()) {
        let ok = match supported {
            Some(list) => list.contains(&s.as_str()),
            None => parse_pair(&s, 'x').is_some(),
        };
        if ok {
            return s;
        }
    }
    lookup(map, ar).unwrap_or("1024x1024").to_string()
}

fn custom_size(ar: Option<&str>, size: Option<&str>) -> String {
    match size.map(str::trim).filter(|s| !s.is_empty()) {
        Some(s) if s.eq_ignore_ascii_case("1k") => "1024x1024".into(),
        Some(s) => s.into(),
        None => openai_size("gpt-image-2", ar, None),
    }
}

fn minimax_aspect_ratio(ar: Option<&str>) -> &str {
    ar.filter(|a| MINIMAX_RATIOS.contains(a)).unwrap_or("1:1")
}

/// `" 16 x 9 "` -> (16, 9) for separator `x` (case-insensitive); digits only.
fn parse_pair(s: &str, sep: char) -> Option<(u64, u64)> {
    let lower = s.to_lowercase();
    let (a, b) = lower.split_once(sep)?;
    let num = |t: &str| {
        let t = t.trim();
        (!t.is_empty() && t.bytes().all(|c| c.is_ascii_digit())).then(|| t.parse::<u64>().ok()).flatten()
    };
    Some((num(a)?, num(b)?))
}

fn ollama_dimensions(ar: Option<&str>, size: Option<&str>) -> (u64, u64) {
    let mut long = 1024;
    if let Some(s) = size.map(str::trim) {
        if let Some(wh) = parse_pair(s, 'x') {
            return wh;
        }
        long = match s.to_uppercase().as_str() {
            "2K" => 2048,
            "4K" => 4096,
            _ => 1024,
        };
    }
    let Some((rw, rh)) = ar.and_then(|a| parse_pair(a, ':')).filter(|(w, h)| *w > 0 && *h > 0) else {
        return (long, long);
    };
    let round8 = |v: f64| (((v / 8.0).round_ties_even() * 8.0) as u64).max(8);
    let (w, h) = if rw >= rh {
        (long, round8(long as f64 * rh as f64 / rw as f64))
    } else {
        (round8(long as f64 * rw as f64 / rh as f64), long)
    };
    (w.max(8), h.max(8))
}

fn gemini_flash_image_config(model: &str, ar: Option<&str>, size: Option<&str>) -> Map<String, Value> {
    let m = model.to_lowercase();
    let is31 = m.contains("gemini-3.1-flash-lite-image") || m.contains("gemini-3.1-flash-image");
    let ratio_ok = |a: &str| {
        if is31 {
            GEMINI_FLASH_RATIOS.contains(&a) || GEMINI_31_EXTRA_RATIOS.contains(&a)
        } else {
            m.contains("gemini-") && m.contains("image") && GEMINI_FLASH_RATIOS.contains(&a)
        }
    };
    let sizes: &[&str] = if m.contains("gemini-3.1-flash-lite-image") {
        &["1K"]
    } else if m.contains("gemini-3.1-flash-image") {
        &["512", "1K", "2K", "4K"]
    } else if m.contains("gemini-3-pro-image") {
        &["1K", "2K", "4K"]
    } else {
        &[]
    };
    let mut c = Map::new();
    if let Some(a) = ar.filter(|a| ratio_ok(a)) {
        c.insert("aspectRatio".into(), json!(a));
    }
    if let Some(s) = size.map(|s| s.trim().to_uppercase()).filter(|s| sizes.contains(&s.as_str())) {
        c.insert("imageSize".into(), json!(s));
    }
    c
}

fn validate_minimax_h3_body(body: &Value) -> Result<(), String> {
    let err = |m: &str| Err(format!("MiniMax H3 {m}"));
    if body.get("stream").is_some_and(truthy) {
        return err("streaming is not supported");
    }
    if body.get("n").is_some_and(|n| n.as_i64() != Some(1)) {
        return err("generates one image per request; use the tool's count parameter");
    }
    let size = body.get("size").filter(|v| truthy(v)).map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string()));
    let size = size.filter(|s| s != "auto");
    if let Some(s) = &size {
        let Some((w, h)) = parse_pair(s, 'x').filter(|_| !s.contains('X')) else {
            return err("size must be WIDTHxHEIGHT or auto");
        };
        if h == 0 || !(655_360..=20_000_000).contains(&(w * h)) || !(h <= 3 * w && 3 * w <= 9 * h) {
            return err("size is outside the supported area or aspect ratio");
        }
        if body.get("aspect_ratio").is_some() || body.get("area").is_some() {
            return err("explicit size cannot be combined with aspect_ratio or area");
        }
    }
    let ratio = body.get("aspect_ratio").filter(|v| truthy(v)).map(|v| v.as_str().map(String::from).unwrap_or_else(|| v.to_string()));
    let ratio = ratio.filter(|r| r != "auto");
    if let Some(r) = &ratio {
        let Some((w, h)) = parse_pair(r, ':') else {
            return err("aspect ratio must be X:Y");
        };
        if !((1..=300).contains(&w) && (1..=300).contains(&h) && h <= 3 * w && 3 * w <= 9 * h) {
            return err("aspect ratio is outside the supported range");
        }
    }
    match body.get("area") {
        None | Some(Value::Null) => {}
        Some(Value::String(a)) if ["1K", "2K", "4K"].contains(&a.as_str()) => {}
        _ => return err("area must be 1K, 2K, or 4K"),
    }
    if body.get("disable_prompt_enhanced").is_some_and(truthy) && size.is_none() && ratio.is_none() {
        return err("requires size or aspect ratio when prompt enhancement is disabled");
    }
    Ok(())
}

// --- response parsing (returns data URLs, or http(s) URLs still to download) ---

fn join_text(parts: Vec<&str>) -> String {
    parts.into_iter().filter(|p| !p.is_empty()).collect::<Vec<_>>().join("\n").trim().to_string()
}

fn openai_images(p: &Value) -> Result<Vec<String>, String> {
    let mut out = Vec::new();
    for item in arr(p.get("data")) {
        if let Some(b) = item.get("b64_json").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            out.push(b64_image_data_url(b)?);
        } else if let Some(u) = item.get("url").and_then(Value::as_str).filter(|s| !s.is_empty()) {
            out.push(u.to_string());
        }
    }
    Ok(out)
}

fn openrouter_images(p: &Value) -> (Vec<String>, String) {
    let (mut imgs, mut text) = (Vec::new(), Vec::new());
    for ch in arr(p.get("choices")) {
        let msg = &ch["message"];
        if let Some(s) = msg["content"].as_str() {
            text.push(s);
        }
        for im in arr(msg.get("images")) {
            let iu = im.get("image_url").filter(|v| truthy(v)).or_else(|| im.get("imageUrl"));
            if let Some(u) = iu.and_then(|v| v.get("url")).and_then(Value::as_str).filter(|u| u.starts_with("data:image/")) {
                imgs.push(u.to_string());
            }
        }
    }
    (imgs, join_text(text))
}

fn gemini_flash_images(p: &Value) -> (Vec<String>, String) {
    let (mut imgs, mut text) = (Vec::new(), Vec::new());
    for cand in arr(p.get("candidates")) {
        for part in arr(cand.get("content").and_then(|c| c.get("parts"))) {
            if let Some(t) = part.get("text").and_then(Value::as_str) {
                text.push(t);
            }
            if let Some(inline) = part.get("inlineData").filter(|v| v.is_object()) {
                let mime = inline.get("mimeType").and_then(Value::as_str).unwrap_or("image/png");
                if let Some(d) = inline.get("data").and_then(Value::as_str).filter(|d| !d.is_empty()) {
                    imgs.push(format!("data:{mime};base64,{d}"));
                }
            }
        }
    }
    (imgs, join_text(text))
}

fn imagen_images(p: &Value) -> Vec<String> {
    arr(p.get("predictions"))
        .iter()
        .filter_map(|pr| {
            let b = pr.get("bytesBase64Encoded").and_then(Value::as_str).filter(|s| !s.is_empty())?;
            let mime = pr.get("mimeType").and_then(Value::as_str).unwrap_or("image/png");
            Some(format!("data:{mime};base64,{b}"))
        })
        .collect()
}

fn ollama_images(p: &Value) -> Result<Vec<String>, String> {
    fn collect(v: &Value, out: &mut Vec<String>) -> Result<(), String> {
        match v {
            Value::String(s) if s.starts_with("data:image/") => out.push(s.clone()),
            Value::String(s) if !s.is_empty() => out.push(b64_image_data_url(s)?),
            Value::Array(a) => {
                for x in a {
                    collect(x, out)?;
                }
            }
            _ => {}
        }
        Ok(())
    }
    let mut out = Vec::new();
    for k in ["image", "images"] {
        if let Some(v) = p.get(k) {
            collect(v, &mut out)?;
        }
    }
    Ok(out)
}

fn minimax_images(p: &Value) -> Result<Vec<String>, String> {
    arr(p.get("data").and_then(|d| d.get("image_base64")))
        .iter()
        .filter_map(|v| v.as_str().filter(|s| !s.is_empty()))
        .map(b64_image_data_url)
        .collect()
}

fn aihubmix_images(p: &Value) -> Result<Vec<String>, String> {
    fn collect(v: &Value, out: &mut Vec<String>) -> Result<(), String> {
        match v {
            Value::Array(a) => {
                for x in a {
                    collect(x, out)?;
                }
            }
            Value::String(s) => {
                if s.starts_with("data:image/") || s.starts_with("http://") || s.starts_with("https://") {
                    out.push(s.clone());
                }
            }
            Value::Object(o) => {
                match o.get("b64_json") {
                    Some(Value::String(s)) if !s.is_empty() => out.push(b64_image_data_url(s)?),
                    Some(x) if !x.is_null() => collect(x, out)?,
                    _ => {}
                }
                let raw = ["bytesBase64", "bytes_base64", "base64"].iter().find_map(|k| o.get(*k).filter(|v| truthy(v)));
                if let Some(s) = raw.and_then(Value::as_str) {
                    out.push(b64_image_data_url(s)?);
                }
                if let Some(iu) = o.get("image_url").filter(|v| truthy(v)).or_else(|| o.get("imageUrl")) {
                    match iu.as_object() {
                        Some(m) => {
                            if let Some(u) = m.get("url") {
                                collect(u, out)?;
                            }
                        }
                        None => collect(iu, out)?,
                    }
                }
                for k in ["url", "images", "image", "output"] {
                    if let Some(x) = o.get(k) {
                        collect(x, out)?;
                    }
                }
            }
            _ => {}
        }
        Ok(())
    }
    let mut out = Vec::new();
    for k in ["data", "output"] {
        if let Some(v) = p.get(k) {
            collect(v, &mut out)?;
        }
    }
    Ok(out)
}

fn modelscope_images(p: &Value) -> Vec<String> {
    arr(p.get("output_images")).iter().filter_map(|v| v.as_str().filter(|s| !s.is_empty()).map(String::from)).collect()
}

// ---------------------------------------------------------------------------
// Transcription
// ---------------------------------------------------------------------------

/// (name, label, default model), in nanobot's registry order.
const TRANSCRIPTION_PROVIDERS: &[(&str, &str, &str)] = &[
    ("groq", "Groq", "whisper-large-v3"),
    ("openai", "OpenAI", "whisper-1"),
    ("openrouter", "OpenRouter", "openai/whisper-1"),
    ("xiaomi_mimo", "Xiaomi MIMO", "mimo-v2.5-asr"),
    ("stepfun", "Step Fun", "stepaudio-2.5-asr"),
    ("assemblyai", "AssemblyAI", "universal-3-pro,universal-2"),
    ("siliconflow", "SiliconFlow", "FunAudioLLM/SenseVoiceSmall"),
];

const RETRYABLE_STATUS: [u16; 6] = [408, 429, 500, 502, 503, 504];
const MAX_RETRIES: usize = 3;

pub fn transcription_providers_payload(cfg: &Config) -> Vec<Value> {
    TRANSCRIPTION_PROVIDERS
        .iter()
        .map(|(name, label, model)| provider_row(cfg, name, label, !api_key(cfg, name).is_empty(), &[*model]))
        .collect()
}

/// Provider name with aliases (`mimo`, `xiaomi`, `silicon`); unknown -> groq.
pub fn resolve_transcription_provider(value: &str) -> &'static (&'static str, &'static str, &'static str) {
    let n = snake(value);
    let n = match n.as_str() {
        "mimo" | "xiaomi" => "xiaomi_mimo",
        "silicon" => "siliconflow",
        x => x,
    };
    TRANSCRIPTION_PROVIDERS.iter().find(|p| p.0 == n).unwrap_or(&TRANSCRIPTION_PROVIDERS[0])
}

fn url_with_suffix(base: Option<&str>, default: &str, suffix: &str) -> String {
    match base.map(|b| b.trim_end_matches('/')).filter(|b| !b.is_empty()) {
        None => default.to_string(),
        Some(b) if b.ends_with(suffix) => b.to_string(),
        Some(b) => format!("{b}/{suffix}"),
    }
}

/// Accepts a chat-style base (`.../v1`) or a full `.../audio/transcriptions` URL.
pub fn resolve_transcription_url(base: Option<&str>, default: &str) -> String {
    url_with_suffix(base, default, "audio/transcriptions")
}

pub fn resolve_chat_completions_url(base: Option<&str>, default: &str) -> String {
    url_with_suffix(base, default, "chat/completions")
}

pub fn resolve_stepfun_asr_url(base: Option<&str>) -> String {
    let b = non_empty(base).unwrap_or("https://api.stepfun.com/v1");
    url_with_suffix(Some(b), "", "audio/asr/sse")
}

fn api_path(base: &str, path: &str) -> String {
    format!("{}/{}", base.trim_end_matches('/'), path.trim_start_matches('/'))
}

fn file_ext(name: &str) -> String {
    Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase()
}

/// MIME type for an upload: file extension first, then the caller's type.
pub fn audio_mime(filename: &str, given: &str) -> String {
    let by_ext = match file_ext(filename).as_str() {
        "m4a" | "mp4" => "audio/mp4",
        "mpga" | "mp3" => "audio/mpeg",
        "ogg" | "oga" | "opus" => "audio/ogg",
        "wav" => "audio/wav",
        "weba" | "webm" => "audio/webm",
        "flac" => "audio/flac",
        "aac" => "audio/aac",
        _ => "",
    };
    let given = given.split(';').next().unwrap_or("").trim();
    if !by_ext.is_empty() {
        by_ext.into()
    } else if !given.is_empty() && given.contains('/') {
        given.to_ascii_lowercase()
    } else {
        "application/octet-stream".into()
    }
}

/// Short format name (`mp3`, `wav`, `ogg`, `m4a`, ...) for JSON audio APIs.
pub fn audio_format(filename: &str, mime: &str) -> String {
    let mut f = file_ext(filename);
    if f.is_empty() {
        let sub = mime.split(';').next().unwrap_or("").trim().rsplit_once('/').map(|(_, s)| s).unwrap_or("").to_ascii_lowercase();
        f = match sub.as_str() {
            "x-wav" | "wave" | "vnd.wave" => "wav".into(),
            "x-m4a" => "m4a".into(),
            _ => sub,
        };
    }
    match f.as_str() {
        "oga" | "opus" => "ogg".into(),
        "mpga" | "mpeg" => "mp3".into(),
        "mp4" => "m4a".into(),
        _ => f,
    }
}

pub fn text_from_transcription_payload(p: &Value) -> String {
    p.get("text").and_then(Value::as_str).unwrap_or("").to_string()
}

pub fn text_from_chat_payload(p: &Value) -> String {
    p.pointer("/choices/0/message/content").and_then(Value::as_str).unwrap_or("").to_string()
}

fn assemblyai_speech_models(model: &str) -> Vec<String> {
    model.split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect()
}

/// Final text from a StepFun ASR SSE body: `Some(Ok)` on `transcript.text.done`,
/// `Some(Err)` on an `error` event, `None` when the stream has neither.
fn parse_stepfun_sse(body: &str) -> Option<Result<String, String>> {
    for line in body.lines() {
        let Some(data) = line.strip_prefix("data:").map(str::trim).filter(|d| !d.is_empty()) else {
            continue;
        };
        let Ok(v) = serde_json::from_str::<Value>(data) else {
            continue;
        };
        match v.get("type").and_then(Value::as_str) {
            Some("error") => return Some(Err(v.get("message").and_then(Value::as_str).unwrap_or("unknown error").to_string())),
            Some("transcript.text.done") => return Some(Ok(text_from_transcription_payload(&v))),
            _ => {}
        }
    }
    None
}

/// Send with up to 3 retries (1 s, 2 s, 4 s) on connect/timeout errors and
/// 408/429/5xx; other HTTP errors fail at once.
async fn send_retry(label: &str, make: impl Fn() -> RequestBuilder) -> Result<reqwest::Response, String> {
    for attempt in 0..=MAX_RETRIES {
        let backoff = Duration::from_secs(1 << attempt);
        match make().send().await {
            Err(e) if attempt < MAX_RETRIES && (e.is_timeout() || e.is_connect() || e.is_request()) => {
                tokio::time::sleep(backoff).await
            }
            Err(e) => return Err(format!("{label} transcription error: {e}")),
            Ok(r) if attempt < MAX_RETRIES && RETRYABLE_STATUS.contains(&r.status().as_u16()) => tokio::time::sleep(backoff).await,
            Ok(r) if !r.status().is_success() => {
                let status = r.status();
                let body = r.text().await.unwrap_or_default().replace('\n', " ");
                return Err(format!("{label} transcription HTTP {status}: {}", truncate(body.trim(), 500)));
            }
            Ok(r) => return Ok(r),
        }
    }
    Err(format!("{label} transcription failed after {} attempts", MAX_RETRIES + 1))
}

async fn json_retry(label: &str, make: impl Fn() -> RequestBuilder) -> Result<Value, String> {
    let resp = send_retry(label, make).await?;
    let v: Value = resp.json().await.map_err(|e| format!("{label} transcription error: malformed response body: {e}"))?;
    if v.is_object() { Ok(v) } else { Err(format!("{label} transcription error: unexpected response shape")) }
}

/// Whether the configured transcription provider (`tools.transcription.provider`) has a key.
pub fn transcription_key_set(cfg: &Config) -> bool {
    let &(provider, _, _) = resolve_transcription_provider(&cfg.tools.transcription.provider);
    !api_key(cfg, provider).is_empty()
}

pub async fn transcribe_audio_bytes(
    http: &reqwest::Client,
    cfg: &Config,
    filename: &str,
    mime: &str,
    audio_bytes: Vec<u8>,
) -> Result<String, String> {
    let tr = &cfg.tools.transcription;
    let &(provider, label, default_model) = resolve_transcription_provider(&tr.provider);
    let model = non_empty(Some(tr.model.as_str())).unwrap_or(default_model).to_string();
    let language = non_empty(tr.language.as_deref()).map(String::from);
    let key = api_key(cfg, provider);
    if key.is_empty() {
        return Err(format!("Transcription provider '{provider}' has no API key configured."));
    }
    let base = api_base(cfg, provider).or_else(|| default_base(provider));
    let base = base.as_deref();
    if let Some(why) = crate::config::unset_env(label, base.unwrap_or_default(), [&key]) {
        return Err(why);
    }
    let mime = audio_mime(filename, mime);
    let t60 = Duration::from_secs(60);
    let t30 = Duration::from_secs(30);

    match provider {
        "xiaomi_mimo" => {
            let url = resolve_chat_completions_url(base, "https://api.xiaomimimo.com/v1/chat/completions");
            let data = format!("data:{mime};base64,{}", B64.encode(&audio_bytes));
            let mut body = json!({
                "model": model,
                "messages": [{"role": "user", "content": [{"type": "input_audio", "input_audio": {"data": data}}]}],
            });
            if let Some(l) = &language {
                body["asr_options"] = json!({ "language": l });
            }
            let p = json_retry(label, || http.post(&url).bearer_auth(&key).json(&body).timeout(t60)).await?;
            Ok(text_from_chat_payload(&p))
        }
        "stepfun" => {
            let url = resolve_stepfun_asr_url(base);
            let fmt = audio_format(filename, &mime);
            let audio_type = if ["ogg", "mp3", "wav", "pcm"].contains(&fmt.as_str()) { fmt.as_str() } else { "wav" };
            let mut tcfg = json!({ "model": model, "enable_itn": true });
            if let Some(l) = &language {
                tcfg["language"] = json!(l);
            }
            let body = json!({
                "audio": {
                    "data": B64.encode(&audio_bytes),
                    "input": { "transcription": tcfg, "format": { "type": audio_type } },
                }
            });
            for attempt in 0..=MAX_RETRIES {
                let resp = send_retry(label, || {
                    http.post(&url).bearer_auth(&key).header("Accept", "text/event-stream").json(&body).timeout(t60)
                })
                .await?;
                if let Some(r) = parse_stepfun_sse(&resp.text().await.unwrap_or_default()) {
                    return r.map_err(|m| format!("{label} ASR error: {m}"));
                }
                if attempt < MAX_RETRIES {
                    tokio::time::sleep(Duration::from_secs(1 << attempt)).await;
                }
            }
            Err(format!("{label} transcription: stream ended without final text"))
        }
        "assemblyai" => {
            let base = base.unwrap_or("https://api.assemblyai.com/v2");
            let (upload_url, transcript_url) = (api_path(base, "upload"), api_path(base, "transcript"));
            let up = json_retry(label, || {
                http.post(&upload_url)
                    .header("Authorization", &key)
                    .header("Content-Type", "application/octet-stream")
                    .body(audio_bytes.clone())
                    .timeout(t60)
            })
            .await?;
            let audio_url = up.get("upload_url").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or("AssemblyAI transcription error: upload_url missing")?;
            let mut body = json!({ "audio_url": audio_url });
            let models = assemblyai_speech_models(&model);
            if !models.is_empty() {
                body["speech_models"] = json!(models);
            }
            if let Some(l) = &language {
                body["language_code"] = json!(l);
            }
            let t = json_retry(label, || http.post(&transcript_url).header("Authorization", &key).json(&body).timeout(t30)).await?;
            let id = t.get("id").and_then(Value::as_str).filter(|s| !s.is_empty()).ok_or("AssemblyAI transcription error: transcript id missing")?;
            let poll = format!("{}/{id}", transcript_url.trim_end_matches('/'));
            for attempt in 0..60 {
                let p = json_retry(label, || http.get(&poll).header("Authorization", &key).timeout(t30)).await?;
                match p.get("status").and_then(Value::as_str).unwrap_or("").to_lowercase().as_str() {
                    "completed" => return Ok(text_from_transcription_payload(&p)),
                    "error" | "failed" => {
                        return Err(format!("AssemblyAI transcription failed: {}", p.get("error").filter(|e| truthy(e)).unwrap_or(&p)))
                    }
                    _ => {}
                }
                if attempt < 59 {
                    tokio::time::sleep(Duration::from_secs(2)).await;
                }
            }
            Err("AssemblyAI transcription timed out while polling transcript".into())
        }
        "openrouter" => {
            let url = resolve_transcription_url(base, "https://openrouter.ai/api/v1/audio/transcriptions");
            let mut body = json!({
                "model": model,
                "input_audio": { "data": B64.encode(&audio_bytes), "format": audio_format(filename, &mime) },
            });
            if let Some(l) = &language {
                body["language"] = json!(l);
            }
            let p = json_retry(label, || http.post(&url).bearer_auth(&key).json(&body).timeout(t60)).await?;
            Ok(text_from_transcription_payload(&p))
        }
        _ => {
            // groq, openai, siliconflow: OpenAI-style multipart upload.
            let default = if provider == "groq" {
                "https://api.groq.com/openai/v1/audio/transcriptions"
            } else {
                "https://api.openai.com/v1/audio/transcriptions"
            };
            let url = resolve_transcription_url(base, default);
            let p = json_retry(label, || {
                let part = || reqwest::multipart::Part::bytes(audio_bytes.clone()).file_name(filename.to_string());
                let part = part().mime_str(&mime).unwrap_or_else(|_| part());
                let mut form = reqwest::multipart::Form::new().part("file", part).text("model", model.clone());
                if let Some(l) = &language {
                    form = form.text("language", l.clone());
                }
                http.post(&url).bearer_auth(&key).multipart(form).timeout(t60)
            })
            .await?;
            Ok(text_from_transcription_payload(&p))
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PNG: &[u8] = b"\x89PNG\r\n\x1a\n\0\0\0\rIHDR";

    fn png_b64() -> String {
        B64.encode(PNG)
    }

    /// No picture goes along with a prompt: "remove the man behind her" would
    /// give a picture of somebody else, and that would pass for the changed one.
    #[tokio::test]
    async fn a_picture_that_exists_is_not_painted_anew() {
        for prompt in [
            "Remove the person behind her in this photo", "Make this picture brighter", "Edit the attached image: add a red hat", "Edit the photo so that the sky is pink", "Please crop this image to a square",
            "Change the background of my photo to a beach", "Turn this selfie into an anime drawing", "Using the uploaded photo, paint her as a knight", "Replace the sky with a sunset", "Add a Santa hat to the man in the photo I sent",
            "Restore this old photograph", "A brighter version of the attached picture", "Remove background", "Blur the background of this picture",
            "xoá người phía sau trong ảnh này", "Xóa người phía sau", "làm sáng ảnh này lên", "làm cho ảnh này sáng hơn", "chỉnh sửa bức ảnh đính kèm: thêm mũ", "đổi nền ảnh này thành màu trắng", "Hãy sửa ảnh này cho đẹp hơn",
            "ghép mặt mình vào ảnh này", "phục hồi ảnh cũ của bà", "vẽ lại bức ảnh này theo phong cách anime", "thêm một cái mũ cho con mèo trong ảnh mình vừa gửi", "\"Sửa ảnh: xoá cột điện\"", "từ bức ảnh này vẽ thành tranh màu nước",
            "Add a red hat to this photo", "Use this picture as a reference and paint it in oil", "Take this photo and make it look old", "Change this photo: make the sky pink", "Take the man out of this photo", "Convert this photo to black and white",
            "Thêm mũ cho con mèo trong ảnh này", "Dùng ảnh này làm nền", "Dựa vào bức ảnh này, vẽ tranh sơn dầu", "Biến ảnh này thành tranh", "chuyển nền ảnh này sang màu trắng", "cắt ảnh cho vuông", "Đổi màu tóc trong ảnh này: cho thành màu nâu",
            // Something in the picture, not the whole of it.
            "Biến con mèo trong ảnh này thành con hổ", "Biến người trong ảnh này thành nhân vật anime", "Chuyển người trong ảnh này sang mặc áo dài", "Chuyển màu áo trong ảnh này sang đỏ", "Lấy người trong ảnh này đặt lên bãi biển",
            "Thay thế con chó trong ảnh này bằng con mèo", "Thay logo trong ảnh này bằng chữ PUNI", "Thay khuôn mặt trong bức ảnh này bằng mặt mèo", "Cho người trong ảnh này đội nón lá", "Dùng màu của logo này làm bìa",
            "Use the woman in this photo and dress her in an ao dai", "Put the man in this photo on a beach", "Add sunglasses to the man in this photo, keep everything else the same", "Give the woman in this photo red hair", "Make the man in this photo smile",
            // Whose photo it is, where in it, and the words that tell of light and colours too.
            "Use this photo of me and make me a superhero", "Use this photo of my dog and turn it into a cartoon", "Using the original photo of my dog, paint him in oil", "Add a hat to this photo of me", "Add snow to this photo of the Eiffel tower",
            "Add the text \"SALE 50%\" at the top of this photo", "Place my logo in the top left corner of this photo", "Make the colors in this photo more vivid", "Make the lighting in this photo warmer", "Make the colors in this photo of my dog more vivid",
            "Make the background of this photo white", "Give the background in this photo a warmer tone", "Put the woman on the right in this photo on a beach", "Put sunglasses on the tall man on the left in this photo", "Make the man in the middle in this photo smile",
            "Lấy một người trong ảnh này đặt lên bãi biển", "Lấy một cô gái trong ảnh này, ghép vào phố cổ", "Lấy nét mặt trong ảnh này vẽ siêu nhân", "Cho một cái mũ lên đầu con mèo trong ảnh này", "Cho một người trong ảnh này đội nón lá",
        ] {
            assert!(asks_for_an_edit(prompt), "{prompt}");
        }
        for prompt in [
            "vẽ ảnh con mèo", "vẽ ảnh một người đang sửa ảnh trên máy tính", "chân dung cô gái, xoá phông, ánh sáng ấm", "Xoá phông, chân dung cô gái", "tạo ảnh quảng cáo quán cà phê, thêm chữ \"Mở cửa\"", "Vẽ lại cảnh chợ nổi Cái Răng buổi sáng",
            "làm ảnh bìa cho kênh YouTube", "Làm cho mình một bức ảnh con mèo", "vẽ cho mình ảnh này: con cáo trong tuyết", "Sửa xe máy ven đường, ảnh đời thường", "thay đổi khí hậu, áp phích", "Cô gái cầm bức ảnh của mẹ", "Thêm sắc vàng mùa thu, tranh phong cảnh Tây Bắc",
            "A cat on a roof at night", "A photographer edits a photo on her laptop", "Crop circles in a wheat field from above", "An old photograph of Hanoi, sepia", "Make a picture of a cat", "Make this image: a red fox in snow",
            "A vintage photo attached to a letter with a paper clip", "This image shows a lighthouse in a storm. Add fog around it.", "Poster with the words \"Remove the mask\"", "A fox in snow. Make this image look like film.", "Turn of the century portrait of a banker", "",
            // "This picture" is the one that is to be painted.
            "Use a flat vector style for this logo: a fox with an orange scarf", "Using warm evening light, a couple in Hoi An; the mood of this picture is nostalgic", "Use this palette for the logo: orange and cream, a fox", "Make this picture look like a film still: a fox in snow",
            "Turn of the century mood in this picture, a banker", "Cut paper style for this logo, a fox", "Take a low angle for this picture of a lighthouse", "Add a slogan to this logo: a fox and the word Hello", "Put a small house in this painting of a snowy valley", "Using the same painting style, a cat on a roof",
            "Dùng tông màu ấm cho bức tranh này, vẽ chợ nổi buổi sáng", "Lấy cảm hứng từ Van Gogh, bức tranh này vẽ cánh đồng lúa", "Từ trên cao nhìn xuống, bức tranh này là ruộng bậc thang", "Chuyển động nhanh của xe máy trong ảnh này, phố Hà Nội", "Thêm sắc vàng cho bức tranh này, phong cảnh Tây Bắc",
            "Cắt hình trái tim từ giấy đỏ, nghệ thuật kirigami", "Dùng nét vẽ mềm cho logo này: con cáo quàng khăn cam", "Làm cho bức tranh này ấm áp: gia đình bên bếp lửa",
            "Dùng gam màu lạnh trong bức tranh này, vẽ Hồ Gươm sáng sớm", "Cho một con cáo trong bức tranh này, tuyết rơi", "Biến đổi khí hậu trong bức tranh này, băng tan", "Thay lời chúc: hoa mai vàng trong ảnh này nở rộ",
            "Use the golden light in this photo of a couple in Hoi An", "Put the horizon low in this photo of a lighthouse", "Add a tree on the left in this painting of a valley", "Place a lantern beside the river, night in Hoi An",
            "Based on the last painting of Van Gogh, a wheat field with crows", "Add the word Hello at the top of this logo: a fox in a circle", "Add a tree in the background of this painting, a valley in snow", "Put a small boat in this painting of the Mekong",
            "Make the light in this photo golden, a couple in Hoi An", "Make the background of this logo amber, a fox with an orange scarf", "Make the colors in this picture warm: a fox in snow", "Put the lighthouse on the left in this photo of a storm",
            "Make the cover of my photo album", "Give the woman a red coat, portrait in the snow", "Make the woman on the right taller than the man, a wedding portrait", "Cho một con cáo trong ảnh này, nền tuyết trắng", "Cho một chút nắng trong ảnh này, phố cổ buổi sáng",
            "Lấy một con thuyền làm điểm nhấn trong ảnh này, sông Hương sương sớm", "Dùng nét mặt vui tươi, chân dung em bé", "Cho một người đi xe đạp qua cầu, sương sớm",
        ] {
            assert!(!asks_for_an_edit(prompt), "{prompt}");
        }
        let e = generate_image(&reqwest::Client::new(), &Config::default(), "Xoá người phía sau trong ảnh này", None, None, 1, None).await.unwrap_err();
        assert!(e.starts_with("Nothing was painted") && e.contains("Tell the user"), "{e}");
    }

    #[test]
    fn size_mapping() {
        assert_eq!(aihubmix_size(Some("16:9"), Some("1K")), "1536x1024");
        assert_eq!(aihubmix_size(Some("5:4"), None), "auto");
        assert_eq!(aihubmix_size(None, Some("800X600")), "800X600");
        assert_eq!(aihubmix_model_path("gpt-image-1"), "openai/gpt-image-1");
        assert_eq!(aihubmix_model_path("flux/kontext"), "flux/kontext");

        assert_eq!(openai_size("dall-e-3", Some("16:9"), None), "1792x1024");
        assert_eq!(openai_size("dall-e-2", Some("16:9"), None), "1024x1024");
        assert_eq!(openai_size("gpt-image-1", Some("9:16"), Some(" 1536X1024 ")), "1536x1024");
        assert_eq!(openai_size("gpt-image-1", Some("4:3"), Some("2048x2048")), "1536x1024");
        assert_eq!(openai_size("gpt-image-2", None, Some("2048x2048")), "2048x2048");
        assert_eq!(openai_size("gpt-image-2", None, Some("1K")), "1024x1024");
        assert_eq!(custom_size(None, Some("1k")), "1024x1024");
        assert_eq!(custom_size(Some("16:9"), None), "1536x1024");

        assert_eq!(sized(STEPFUN_SIZES, Some("16:9"), Some("1K"), "1024x1024"), "1280x800");
        assert_eq!(sized(ZHIPU_SIZES, None, None, "1280x1280"), "1280x1280");
        assert_eq!(sized(ZHIPU_SIZES, Some("3:4"), None, "1280x1280"), "1088x1472");
        assert_eq!(sized(MODELSCOPE_SIZES, Some("9:16"), None, "1024x1024"), "928x1664");
        assert_eq!(sized(MODELSCOPE_SIZES, Some("9:16"), Some("640x480"), "1024x1024"), "640x480");
        assert_eq!(minimax_aspect_ratio(Some("21:9")), "21:9");
        assert_eq!(minimax_aspect_ratio(Some("5:4")), "1:1");
    }

    #[test]
    fn ollama_dims() {
        assert_eq!(ollama_dimensions(None, None), (1024, 1024));
        assert_eq!(ollama_dimensions(Some("16:9"), Some("1K")), (1024, 576));
        assert_eq!(ollama_dimensions(Some("9:16"), Some("2k")), (1152, 2048));
        assert_eq!(ollama_dimensions(Some("16:9"), Some(" 512 x 768 ")), (512, 768));
        assert_eq!(ollama_dimensions(Some("bad"), Some("4K")), (4096, 4096));
        assert_eq!(ollama_dimensions(Some("0:1"), None), (1024, 1024));
        assert_eq!(ollama_base("http://box:11434/v1"), "http://box:11434/api");
    }

    #[test]
    fn gemini_image_config() {
        let c = gemini_flash_image_config("gemini-2.5-flash-image", Some("16:9"), Some("2K"));
        assert_eq!(Value::Object(c), json!({"aspectRatio": "16:9"}));
        let c = gemini_flash_image_config("gemini-3.1-flash-image-preview", Some("1:8"), Some("512"));
        assert_eq!(Value::Object(c), json!({"aspectRatio": "1:8", "imageSize": "512"}));
        let c = gemini_flash_image_config("gemini-3.1-flash-lite-image", Some("1:1"), Some("2k"));
        assert_eq!(Value::Object(c), json!({"aspectRatio": "1:1"}));
        let c = gemini_flash_image_config("gemini-3-pro-image-preview", Some("1:8"), Some("4k"));
        assert_eq!(Value::Object(c), json!({"imageSize": "4K"}));
    }

    #[test]
    fn minimax_h3_validation() {
        assert!(validate_minimax_h3_body(&json!({"size": "1024x1024"})).is_ok());
        assert!(validate_minimax_h3_body(&json!({"aspect_ratio": "16:9", "area": "2K"})).is_ok());
        assert!(validate_minimax_h3_body(&json!({"size": "100x100"})).is_err());
        assert!(validate_minimax_h3_body(&json!({"size": "1024x1024", "aspect_ratio": "1:1"})).is_err());
        assert!(validate_minimax_h3_body(&json!({"aspect_ratio": "1:5"})).is_err());
        assert!(validate_minimax_h3_body(&json!({"area": "8K"})).is_err());
        assert!(validate_minimax_h3_body(&json!({"n": 2})).is_err());
        assert!(validate_minimax_h3_body(&json!({"disable_prompt_enhanced": true})).is_err());
    }

    #[test]
    fn image_payload_parsing() {
        let b = png_b64();
        let data_url = format!("data:image/png;base64,{b}");

        let p = json!({"data": [{"b64_json": b}, {"url": "https://x/y.png"}, {}]});
        assert_eq!(openai_images(&p).unwrap(), vec![data_url.clone(), "https://x/y.png".into()]);
        assert!(openai_images(&json!({"data": [{"b64_json": "aGVsbG8="}]})).is_err());

        let p = json!({"choices": [{"message": {"content": "here", "images": [
            {"image_url": {"url": data_url}}, {"imageUrl": {"url": "data:image/jpeg;base64,AA"}}, {"image_url": {"url": "https://no"}}
        ]}}]});
        let (imgs, text) = openrouter_images(&p);
        assert_eq!(imgs.len(), 2);
        assert_eq!(text, "here");

        let p = json!({"candidates": [{"content": {"parts": [{"text": "ok"}, {"inlineData": {"mimeType": "image/webp", "data": "QQ=="}}]}}]});
        assert_eq!(gemini_flash_images(&p), (vec!["data:image/webp;base64,QQ==".to_string()], "ok".to_string()));
        let p = json!({"predictions": [{"bytesBase64Encoded": "QQ=="}]});
        assert_eq!(imagen_images(&p), vec!["data:image/png;base64,QQ==".to_string()]);

        let p = json!({"image": b, "images": [[data_url]]});
        assert_eq!(ollama_images(&p).unwrap().len(), 2);
        let p = json!({"data": {"image_base64": [b]}});
        assert_eq!(minimax_images(&p).unwrap(), vec![data_url.clone()]);

        let p = json!({"output": [{"b64_json": b}, {"image_url": {"url": "https://a/b.png"}}, {"images": ["https://c/d.png", "nope"]}], "data": {"base64": b}});
        let imgs = aihubmix_images(&p).unwrap();
        assert_eq!(imgs, vec![data_url.clone(), data_url.clone(), "https://a/b.png".into(), "https://c/d.png".into()]);

        let p = json!({"task_status": "SUCCEED", "output_images": ["https://m/1.png", ""]});
        assert_eq!(modelscope_images(&p), vec!["https://m/1.png".to_string()]);
    }

    #[test]
    fn save_image_from_data_url() {
        let dir = std::env::temp_dir().join(format!("punibot-media-test-{}", uuid::Uuid::new_v4().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        let path = save_data_url(&dir, &format!("data:image/png;base64,{}", png_b64())).unwrap();
        assert_eq!(path.extension().unwrap(), "png");
        assert_eq!(std::fs::read(&path).unwrap(), PNG);
        assert!(save_data_url(&dir, "https://x").is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A server on this PC that gives these answers, one per connection (status 0:
    /// none, it keeps the other side waiting).
    fn serve(answers: Vec<(u16, Value)>) -> String {
        use std::io::{Read, Write};
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let base = format!("http://{}/v1", l.local_addr().unwrap());
        std::thread::spawn(move || {
            for (status, body) in answers {
                let Ok((mut s, _)) = l.accept() else { return };
                let (mut got, mut buf, body) = (Vec::new(), [0u8; 4096], body.to_string());
                loop {
                    let n = s.read(&mut buf).unwrap_or(0);
                    got.extend_from_slice(&buf[..n]);
                    let text = String::from_utf8_lossy(&got).to_lowercase();
                    let whole = text.find("\r\n\r\n").is_some_and(|end| {
                        let len = text.lines().find_map(|h| h.strip_prefix("content-length:").and_then(|v| v.trim().parse::<usize>().ok())).unwrap_or(0);
                        got.len() >= end + 4 + len
                    });
                    if n == 0 || whole {
                        break;
                    }
                }
                if status == 0 {
                    let _ = s.read(&mut buf);
                    continue;
                }
                let _ = write!(s, "HTTP/1.1 {status} X\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len());
                let _ = s.flush();
            }
        });
        base
    }

    /// Pictures come from such a server, into a folder of their own.
    fn painter(answers: Vec<(u16, Value)>) -> (reqwest::Client, Config, PathBuf) {
        let dir = std::env::temp_dir().join(format!("punibot-partly-{}", uuid::Uuid::new_v4().simple()));
        let mut cfg = Config::default();
        cfg.tools.image_generation.provider = "myImages".into();
        cfg.tools.image_generation.model = "m".into();
        cfg.tools.image_generation.save_dir = dir.to_string_lossy().to_string();
        cfg.providers.insert("myImages".into(), ProviderConfig { api_base: Some(serve(answers)), ..Default::default() });
        (reqwest::Client::builder().no_proxy().build().unwrap(), cfg, dir)
    }

    /// Stop while the second picture is painted: the first one is there, is told of
    /// and is not ordered again.
    #[tokio::test]
    async fn stop_keeps_the_pictures_that_are_there() {
        let good = || (200, json!({ "data": [{ "b64_json": png_b64() }] }));
        let (http, cfg, dir) = painter(vec![good(), (0, Value::Null)]);
        let there = || std::fs::read_dir(&dir).into_iter().flatten().flatten().map(|e| e.path()).collect::<Vec<_>>();
        let (stop, cancel) = watch::channel(false);
        let press = async {
            while there().is_empty() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
            let _ = stop.send(true);
        };
        let (r, _) = tokio::time::timeout(Duration::from_secs(20), async { tokio::join!(generate_image(&http, &cfg, "a logo", None, None, 2, Some(&cancel)), press) }).await.expect("Stop ends it");
        let r = r.unwrap();
        assert_eq!((pictures_in(&r.to_string()), &r["missing"]), (there(), &json!(1)), "{r}");
        assert!(there().len() == 1 && r["note"].as_str().unwrap().starts_with("1 of 2 pictures are there, then the user pressed Stop"), "{r}");
        // Pressed already: nothing is ordered.
        assert_eq!(generate_image(&http, &cfg, "a logo", None, None, 1, Some(&cancel)).await.unwrap_err(), PRESSED_STOP);
        let _ = std::fs::remove_dir_all(&dir);
        assert!(pictures_in(&format!("Error: {PRESSED_STOP}")).is_empty());
        assert_eq!(pictures_in("{\"paths\": [\"C:\\\\a\\\\b.png\"]}\n\nwords of a hook"), [PathBuf::from(r"C:\a\b.png")]);
    }

    /// What was painted before an error is there, and nobody orders it twice.
    #[tokio::test]
    async fn pictures_before_an_error_are_told_of() {
        let paint = async |answers: Vec<(u16, Value)>, count: u32| {
            let (http, cfg, dir) = painter(answers);
            let r = generate_image(&http, &cfg, "a logo", None, None, count, None).await;
            let mut saved: Vec<String> = std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.path().to_string_lossy().to_string()).collect();
            saved.sort();
            let _ = std::fs::remove_dir_all(&dir);
            // Every picture that is there is named, and no other one.
            let mut named: Vec<String> = r.iter().flat_map(|v| v["paths"].as_array().unwrap()).map(|p| p.as_str().unwrap().to_string()).collect();
            named.sort();
            assert_eq!(named, saved, "{r:?}");
            r
        };
        let good = || (200, json!({ "data": [{ "b64_json": png_b64() }] }));
        let busy = || (429, json!({ "error": { "message": "slow down" } }));
        let r = paint(vec![good(), busy()], 2).await.unwrap();
        assert_eq!((r["paths"].as_array().unwrap().len(), &r["missing"], &r["ok"]), (1, &json!(1), &json!(true)), "{r}");
        assert!(r["error"].as_str().unwrap().contains("429") && r["note"].as_str().unwrap().starts_with("1 of 2 pictures are there, 1 could not be made"), "{r}");
        // All of them: nothing is said of errors. None at all: an error, as ever.
        let r = paint(vec![good(), good()], 2).await.unwrap();
        assert!(r["paths"].as_array().unwrap().len() == 2 && r.get("missing").is_none() && r.get("error").is_none(), "{r}");
        assert!(paint(vec![busy()], 2).await.unwrap_err().contains("429"));
        // Two in one answer, and one of them cannot be fetched.
        let mixed = || (200, json!({ "data": [{ "url": "http://127.0.0.1:9/a.png" }, { "b64_json": png_b64() }] }));
        let r = paint(vec![mixed()], 2).await.unwrap();
        assert!(r["missing"] == 1 && r["error"].as_str().unwrap().contains("blocked"), "{r}");
        assert!(paint(vec![mixed()], 1).await.unwrap().get("missing").is_none(), "one was asked for and is there");
        assert!(paint(vec![(200, json!({ "data": [{ "url": "http://127.0.0.1:9/a.png" }] }))], 1).await.unwrap_err().contains("blocked"));
    }

    #[test]
    fn error_detail_extraction() {
        assert_eq!(error_detail(r#"{"error":{"message":"bad key"}}"#), "bad key");
        assert_eq!(error_detail(r#"{"error":"nope"}"#), "nope");
        assert_eq!(error_detail(""), "<empty response body>");
    }

    #[test]
    fn provider_resolution() {
        let mut cfg = Config::default();
        cfg.tools.image_generation.provider = "codex".into();
        let http = reqwest::Client::new();
        assert_eq!(ImageCtx::new(&http, &cfg).err().unwrap(), CODEX_UNSUPPORTED);

        cfg.tools.image_generation.provider = "stepfun".into();
        let mut p = ProviderConfig::default();
        p.api_key = Some("k".into());
        cfg.providers.insert("stepfun".into(), p);
        let ctx = ImageCtx::new(&http, &cfg).unwrap();
        assert_eq!((ctx.kind, ctx.base.as_str()), ("stepfun", "https://api.stepfun.com/v1"));

        cfg.tools.image_generation.provider = "gemini".into();
        cfg.providers.insert("gemini".into(), ProviderConfig { api_key: Some("g".into()), ..Default::default() });
        assert_eq!(ImageCtx::new(&http, &cfg).unwrap().base, GEMINI_NATIVE_BASE);

        cfg.tools.image_generation.provider = "myImages".into();
        cfg.providers.insert("myImages".into(), ProviderConfig { api_base: Some("http://h/v1/".into()), ..Default::default() });
        let ctx = ImageCtx::new(&http, &cfg).unwrap();
        assert_eq!((ctx.kind, ctx.base.as_str()), ("custom", "http://h/v1"));
        assert!(image_gen_providers_payload(&cfg).iter().any(|r| r["name"] == "myImages"));
        assert_eq!(image_gen_providers_payload(&cfg).len(), IMAGE_PROVIDERS.len() + 1);

        cfg.tools.image_generation.provider = "deepseek".into();
        assert!(ImageCtx::new(&http, &cfg).is_err());

        assert_eq!(snake("xiaomiMimo"), "xiaomi_mimo");
        assert_eq!(snake("openai-codex"), "openai_codex");
        assert_eq!(resolve_transcription_provider("Mimo").0, "xiaomi_mimo");
        assert_eq!(resolve_transcription_provider("silicon").0, "siliconflow");
        assert_eq!(resolve_transcription_provider("whatever").0, "groq");
        assert_eq!(transcription_providers_payload(&cfg).len(), 7);
    }

    /// `${NAME}` works for pictures and speech as it does for a chat, and nothing
    /// goes out while such a variable is not set.
    #[tokio::test]
    async fn values_from_the_environment_are_filled_in() {
        std::env::set_var("PUNI_TEST_PICTURE_KEY", "k-1");
        let http = reqwest::Client::new();
        let map = |value: &str| Some(std::collections::HashMap::from([("X-Key".to_string(), value.to_string())]));
        let cfg = |key: &str, base: &str, sent: &str, body: Value| {
            let mut cfg = Config::default();
            cfg.tools.image_generation.provider = "myImages".into();
            let gw = ProviderConfig { api_key: Some(key.into()), api_base: Some(base.into()), extra_headers: map(sent), extra_query: map(sent), extra_body: Some(body), ..Default::default() };
            cfg.providers.insert("myImages".into(), gw);
            cfg
        };
        let mut good = cfg("p${ab}9x", "http://h/v1", "k=${PUNI_TEST_PICTURE_KEY}", json!({ "user": ["${PUNI_TEST_PICTURE_KEY}", 1], "say": "Hi ${PUNI_NOT_SET}" }));
        good.tools.image_generation.extra_headers = Some(std::collections::HashMap::from([("X-Own".to_string(), "Bearer ${PUNI_TEST_PICTURE_KEY}".to_string())]));
        let ctx = ImageCtx::new(&http, &good).unwrap();
        let sent = ctx.request(Method::GET, "http://h/v1/x", &[], 1).build().unwrap();
        assert_eq!((sent.headers()["x-key"].to_str().unwrap(), sent.headers()["x-own"].to_str().unwrap()), ("k=k-1", "Bearer k-1"));
        assert!(sent.url().query_pairs().any(|(k, v)| k == "X-Key" && v == "k=k-1"));
        assert_eq!((ctx.key.as_str(), &ctx.extra["user"], &ctx.extra["say"]), ("p${ab}9x", &json!(["k-1", 1]), &json!("Hi ${PUNI_NOT_SET}")));
        for (key, base, sent) in [("${PUNI_NOT_SET}", "http://h/v1", "x"), ("k", "http://${PUNI_NOT_SET}/v1", "x"), ("k", "http://h/v1", "${PUNI_NOT_SET}")] {
            let bad = cfg(key, base, sent, Value::Null);
            assert!(ImageCtx::new(&http, &bad).err().is_some_and(|why| why.contains("PUNI_NOT_SET") && why.contains("my_images")), "{key} {base} {sent}");
        }

        let mut spoken = Config::default();
        spoken.providers.insert("groq".into(), ProviderConfig { api_key: Some("${PUNI_NOT_SET}".into()), api_base: Some("http://127.0.0.1:9/v1".into()), ..Default::default() });
        let why = transcribe_audio_bytes(&http, &spoken, "a.wav", "audio/wav", Vec::new()).await.unwrap_err();
        assert!(why.contains("PUNI_NOT_SET") && why.contains("Groq"), "{why}");
    }

    #[test]
    fn transcription_urls() {
        let d = "https://api.groq.com/openai/v1/audio/transcriptions";
        assert_eq!(resolve_transcription_url(None, d), d);
        assert_eq!(resolve_transcription_url(Some("https://api.groq.com/openai/v1/"), "x"), d);
        assert_eq!(resolve_transcription_url(Some(d), "x"), d);
        assert_eq!(resolve_chat_completions_url(Some("https://api.xiaomimimo.com/v1"), "x"), "https://api.xiaomimimo.com/v1/chat/completions");
        assert_eq!(resolve_chat_completions_url(Some(""), "dflt"), "dflt");
        assert_eq!(resolve_stepfun_asr_url(None), "https://api.stepfun.com/v1/audio/asr/sse");
        assert_eq!(resolve_stepfun_asr_url(Some("https://x/v1/audio/asr/sse/")), "https://x/v1/audio/asr/sse");
        assert_eq!(api_path("https://api.assemblyai.com/v2/", "/upload"), "https://api.assemblyai.com/v2/upload");
    }

    #[test]
    fn audio_types() {
        assert_eq!(audio_mime("a.m4a", "audio/x-m4a"), "audio/mp4");
        assert_eq!(audio_mime("voice", "audio/webm;codecs=opus"), "audio/webm");
        assert_eq!(audio_mime("voice", ""), "application/octet-stream");
        assert_eq!(audio_format("a.opus", ""), "ogg");
        assert_eq!(audio_format("a.MPGA", ""), "mp3");
        assert_eq!(audio_format("a.mp4", ""), "m4a");
        assert_eq!(audio_format("voice", "audio/mpeg"), "mp3");
        assert_eq!(audio_format("voice", "audio/x-wav"), "wav");
        assert_eq!(audio_format("voice", "audio/webm;codecs=opus"), "webm");
        assert_eq!(assemblyai_speech_models(" universal-3-pro, ,universal-2"), vec!["universal-3-pro", "universal-2"]);
    }

    #[test]
    fn transcription_text_extraction() {
        assert_eq!(text_from_transcription_payload(&json!({"text": "hi"})), "hi");
        assert_eq!(text_from_transcription_payload(&json!({"text": 3})), "");
        assert_eq!(text_from_chat_payload(&json!({"choices": [{"message": {"content": "yo"}}]})), "yo");
        assert_eq!(text_from_chat_payload(&json!({"choices": []})), "");
        let sse = "event: x\ndata: {\"type\":\"transcript.text.delta\",\"delta\":\"h\"}\n\ndata: not json\ndata: {\"type\":\"transcript.text.done\",\"text\":\"hello\"}\n";
        assert_eq!(parse_stepfun_sse(sse), Some(Ok("hello".into())));
        assert_eq!(parse_stepfun_sse("data: {\"type\":\"error\",\"message\":\"bad\"}"), Some(Err("bad".into())));
        assert_eq!(parse_stepfun_sse("data: {\"type\":\"transcript.text.delta\"}"), None);
    }
}
