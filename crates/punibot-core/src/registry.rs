//! Provider registry, copied from `nanobot/providers/registry.py`.
//!
//! Order matters: it is the match priority for automatic provider selection
//! (gateways first), like upstream.

/// When a provider serves some models through the OpenAI Responses API.
#[derive(Debug, Clone, Copy)]
pub struct ResponsesCaps {
    /// Exact model ids (or `<prefix>/<id>`) that use Responses.
    pub models: &'static [&'static str],
    /// Wire model names starting with one of these use Responses.
    pub model_prefixes: &'static [&'static str],
    /// Any model with an explicit reasoning effort (other than "none") uses Responses.
    pub route_reasoning: bool,
    /// Only when the base URL is OpenAI's own API.
    pub requires_direct_openai_base: bool,
    /// Chat Completions may be used when Responses fails.
    pub allows_chat_fallback: bool,
    /// Models that use Responses only at the given API base.
    pub endpoint_models: &'static [(&'static str, &'static [&'static str])],
    /// "none" | "encrypted" | "plaintext"
    pub reasoning_replay: &'static str,
}

const RESPONSES: ResponsesCaps = ResponsesCaps {
    models: &[],
    model_prefixes: &[],
    route_reasoning: false,
    requires_direct_openai_base: false,
    allows_chat_fallback: true,
    endpoint_models: &[],
    reasoning_replay: "none",
};

#[derive(Debug, Clone)]
pub struct ProviderSpec {
    /// Config key (snake_case), e.g. "dashscope".
    pub name: &'static str,
    pub label: &'static str,
    /// "openai_compat" | "anthropic" | "azure_openai" | "bedrock" | "openai_codex"
    /// | "xai_grok" | "github_copilot"
    pub backend: &'static str,
    pub default_api_base: &'static str,
    /// The variable of the environment that holds the provider's key. Only ever
    /// its own: what stands in it is sent to this provider. (nanobot names
    /// OPENAI_API_KEY for six gateways, which is no more than where it hands
    /// their key to a library.)
    pub env_key: &'static str,
    /// Extra env vars some tools expect, set to the provider's key.
    pub env_extras: &'static [&'static str],
    /// API key prefix that identifies this provider ("sk-or-").
    pub key_prefix: &'static str,
    /// Substring of the API base that identifies this provider.
    pub base_keyword: &'static str,
    /// Lowercase model-name keywords for automatic matching.
    pub keywords: &'static [&'static str],
    /// "chat_completions" | "responses" | "anthropic_messages" | "bedrock_converse" | "transcription"
    pub request_apis: &'static [&'static str],
    pub is_gateway: bool,
    pub is_local: bool,
    /// The user supplies everything (no key check).
    pub is_direct: bool,
    /// Signs in with OAuth instead of an API key.
    pub is_oauth: bool,
    pub transcription_only: bool,
    /// Listed in Settings under another provider (same credentials).
    pub settings_alias_for: &'static str,
    /// Strip everything up to the last "/" from the model name.
    pub strip_model_prefix: bool,
    /// Strip the first path segment only when it is one of these.
    pub strip_model_prefixes: &'static [&'static str],
    pub max_completion_tokens: bool,
    /// Accepts `cache_control` markers (Anthropic-style prompt caching).
    pub prompt_caching: bool,
    /// "" | "thinking_type" | "enable_thinking" | "reasoning_split"
    pub thinking_style: &'static str,
    /// "" | "reasoning_effort" (OpenRouter's `reasoning: {effort}`)
    pub gateway_reasoning_style: &'static str,
    /// The answer comes back in `reasoning` when `content` is empty (StepFun).
    pub reasoning_as_content: bool,
    /// OpenAI effort vocabulary -> what the provider accepts ("" omits it).
    pub effort_remap: &'static [(&'static str, &'static str)],
    /// Models that always reason and reject `reasoning_effort`.
    pub implicit_reasoning_models: &'static [&'static str],
    /// Replies may be lists of `thinking`/`text` blocks (Mistral Magistral).
    pub extract_thinking_blocks: bool,
    /// Drop `reasoning_content` from history (strict request schema).
    pub strip_history_reasoning: bool,
    pub default_headers: &'static [(&'static str, &'static str)],
    /// Fixed temperature for models whose name contains the pattern.
    pub temperature_overrides: &'static [(&'static str, f64)],
    pub responses: Option<ResponsesCaps>,
}

const BASE: ProviderSpec = ProviderSpec {
    name: "",
    label: "",
    backend: "openai_compat",
    default_api_base: "",
    env_key: "",
    env_extras: &[],
    key_prefix: "",
    base_keyword: "",
    keywords: &[],
    request_apis: &["chat_completions", "responses"],
    is_gateway: false,
    is_local: false,
    is_direct: false,
    is_oauth: false,
    transcription_only: false,
    settings_alias_for: "",
    strip_model_prefix: false,
    strip_model_prefixes: &[],
    max_completion_tokens: false,
    prompt_caching: false,
    thinking_style: "",
    gateway_reasoning_style: "",
    reasoning_as_content: false,
    effort_remap: &[],
    implicit_reasoning_models: &[],
    extract_thinking_blocks: false,
    strip_history_reasoning: false,
    default_headers: &[],
    temperature_overrides: &[],
    responses: None,
};

const OPENAI_STYLE_RESPONSES: &[&str] = &["gpt-5", "gpt-6", "o1", "o3", "o4"];

pub const PROVIDER_SPECS: &[ProviderSpec] = &[
    ProviderSpec {
        name: "custom",
        label: "Custom",
        request_apis: &["chat_completions", "responses", "anthropic_messages"],
        is_direct: true,
        ..BASE
    },
    ProviderSpec {
        name: "azure_openai",
        label: "Azure OpenAI",
        backend: "azure_openai",
        keywords: &["azure", "azure-openai"],
        request_apis: &["responses"],
        is_direct: true,
        ..BASE
    },
    ProviderSpec {
        name: "bedrock",
        label: "AWS Bedrock",
        backend: "bedrock",
        env_key: "AWS_BEARER_TOKEN_BEDROCK",
        keywords: &[
            "bedrock", "anthropic.claude", "amazon.nova", "meta.", "mistral.", "cohere.", "qwen.", "deepseek.",
            "openai.gpt-oss", "ai21.", "moonshot.", "writer.", "zai.",
        ],
        request_apis: &["bedrock_converse"],
        is_direct: true,
        ..BASE
    },
    ProviderSpec {
        name: "openrouter",
        label: "OpenRouter",
        env_key: "OPENROUTER_API_KEY",
        keywords: &["openrouter"],
        is_gateway: true,
        key_prefix: "sk-or-",
        base_keyword: "openrouter",
        default_api_base: "https://openrouter.ai/api/v1",
        prompt_caching: true,
        gateway_reasoning_style: "reasoning_effort",
        default_headers: &[
            ("HTTP-Referer", "https://github.com/HKUDS/nanobot"),
            ("X-OpenRouter-Title", "punibot"),
            ("X-OpenRouter-Categories", "cli-agent,personal-agent"),
        ],
        ..BASE
    },
    ProviderSpec {
        name: "orcarouter",
        label: "OrcaRouter",
        env_key: "ORCAROUTER_API_KEY",
        keywords: &["orcarouter"],
        is_gateway: true,
        key_prefix: "sk-orca-",
        base_keyword: "orcarouter",
        default_api_base: "https://api.orcarouter.ai/v1",
        ..BASE
    },
    ProviderSpec {
        name: "shengsuanyun",
        label: "ShengSuanYun Router",
        env_key: "SHENGSUANYUN_API_KEY",
        keywords: &["shengsuanyun"],
        is_gateway: true,
        default_api_base: "https://router.shengsuanyun.com/api/v1",
        strip_model_prefixes: &["shengsuanyun"],
        ..BASE
    },
    ProviderSpec {
        name: "edenai",
        label: "Eden AI",
        env_key: "EDENAI_API_KEY",
        keywords: &["edenai"],
        is_gateway: true,
        base_keyword: "edenai",
        default_api_base: "https://api.edenai.run/v3",
        ..BASE
    },
    ProviderSpec {
        name: "opencode",
        label: "OpenCode Zen",
        env_key: "OPENCODE_API_KEY",
        keywords: &["opencode/", "opencode", "opencode-zen", "opencode_zen"],
        is_gateway: true,
        base_keyword: "opencode.ai/zen",
        default_api_base: "https://opencode.ai/zen/v1",
        strip_model_prefixes: &["opencode", "opencode_zen", "opencode-zen"],
        ..BASE
    },
    ProviderSpec {
        name: "opencode_zen",
        label: "OpenCode Zen",
        env_key: "OPENCODE_API_KEY",
        keywords: &["opencode/", "opencode_zen", "opencode-zen"],
        settings_alias_for: "opencode",
        is_gateway: true,
        base_keyword: "opencode.ai/zen",
        default_api_base: "https://opencode.ai/zen/v1",
        strip_model_prefixes: &["opencode", "opencode_zen", "opencode-zen"],
        ..BASE
    },
    ProviderSpec {
        name: "opencode_go",
        label: "OpenCode Go",
        env_key: "OPENCODE_API_KEY",
        keywords: &["opencode-go", "opencode_go"],
        is_gateway: true,
        base_keyword: "opencode.ai/zen/go",
        default_api_base: "https://opencode.ai/zen/go/v1",
        strip_model_prefixes: &["opencode-go", "opencode_go"],
        responses: Some(ResponsesCaps {
            models: &["muse-spark-1.2-contributor", "muse-spark-1.3-contributor"],
            allows_chat_fallback: false,
            ..RESPONSES
        }),
        ..BASE
    },
    ProviderSpec {
        name: "huggingface",
        label: "Hugging Face",
        env_key: "HF_TOKEN",
        keywords: &["huggingface", "hugging-face"],
        is_gateway: true,
        key_prefix: "hf_",
        base_keyword: "huggingface",
        default_api_base: "https://router.huggingface.co/v1",
        ..BASE
    },
    ProviderSpec {
        name: "skywork",
        label: "Skywork",
        // A key of apifree.ai, which serves the models. SKYWORK_API_KEY is what
        // Skywork's own skills use for skywork.ai: nothing for this address.
        env_key: "APIFREE_API_KEY",
        keywords: &["skywork", "skyclaw", "apifree"],
        is_gateway: true,
        base_keyword: "apifree.ai",
        default_api_base: "https://api.apifree.ai/agent/v1",
        ..BASE
    },
    ProviderSpec {
        name: "aihubmix",
        label: "AiHubMix",
        env_key: "AIHUBMIX_API_KEY",
        keywords: &["aihubmix"],
        is_gateway: true,
        base_keyword: "aihubmix",
        default_api_base: "https://aihubmix.com/v1",
        strip_model_prefix: true,
        ..BASE
    },
    ProviderSpec {
        name: "siliconflow",
        label: "SiliconFlow",
        env_key: "SILICONFLOW_API_KEY",
        keywords: &["siliconflow"],
        is_gateway: true,
        base_keyword: "siliconflow",
        default_api_base: "https://api.siliconflow.cn/v1",
        ..BASE
    },
    ProviderSpec {
        name: "novita",
        label: "Novita AI",
        env_key: "NOVITA_API_KEY",
        keywords: &["novita"],
        is_gateway: true,
        base_keyword: "novita",
        default_api_base: "https://api.novita.ai/openai",
        ..BASE
    },
    ProviderSpec {
        name: "volcengine",
        label: "VolcEngine",
        // Not ARK_API_KEY: the guides of BytePlus call their key that, too, and
        // a key of the one is nothing for the other.
        env_key: "VOLCENGINE_API_KEY",
        keywords: &["volcengine", "volces", "ark"],
        is_gateway: true,
        base_keyword: "volces",
        default_api_base: "https://ark.cn-beijing.volces.com/api/v3",
        thinking_style: "thinking_type",
        max_completion_tokens: true,
        ..BASE
    },
    ProviderSpec {
        name: "volcengine_coding_plan",
        label: "VolcEngine Coding Plan",
        env_key: "VOLCENGINE_API_KEY",
        keywords: &["volcengine-plan"],
        is_gateway: true,
        default_api_base: "https://ark.cn-beijing.volces.com/api/coding/v3",
        strip_model_prefix: true,
        thinking_style: "thinking_type",
        max_completion_tokens: true,
        ..BASE
    },
    ProviderSpec {
        name: "byteplus",
        label: "BytePlus",
        env_key: "BYTEPLUS_API_KEY",
        keywords: &["byteplus"],
        is_gateway: true,
        base_keyword: "bytepluses",
        default_api_base: "https://ark.ap-southeast.bytepluses.com/api/v3",
        strip_model_prefix: true,
        thinking_style: "thinking_type",
        ..BASE
    },
    ProviderSpec {
        name: "byteplus_coding_plan",
        label: "BytePlus Coding Plan",
        env_key: "BYTEPLUS_API_KEY",
        keywords: &["byteplus-plan"],
        is_gateway: true,
        default_api_base: "https://ark.ap-southeast.bytepluses.com/api/coding/v3",
        strip_model_prefix: true,
        thinking_style: "thinking_type",
        ..BASE
    },
    ProviderSpec {
        name: "anthropic",
        label: "Anthropic",
        backend: "anthropic",
        env_key: "ANTHROPIC_API_KEY",
        key_prefix: "sk-ant-",
        keywords: &["anthropic", "claude"],
        request_apis: &["anthropic_messages"],
        default_api_base: "https://api.anthropic.com",
        prompt_caching: true,
        ..BASE
    },
    ProviderSpec {
        name: "openai",
        label: "OpenAI",
        env_key: "OPENAI_API_KEY",
        keywords: &["openai", "gpt"],
        default_api_base: "https://api.openai.com/v1",
        max_completion_tokens: true,
        responses: Some(ResponsesCaps {
            model_prefixes: OPENAI_STYLE_RESPONSES,
            route_reasoning: true,
            requires_direct_openai_base: true,
            reasoning_replay: "encrypted",
            ..RESPONSES
        }),
        ..BASE
    },
    ProviderSpec {
        name: "openai_codex",
        label: "OpenAI Codex",
        backend: "openai_codex",
        keywords: &["openai-codex"],
        request_apis: &["responses"],
        base_keyword: "codex",
        default_api_base: "https://chatgpt.com/backend-api",
        is_oauth: true,
        ..BASE
    },
    ProviderSpec {
        name: "chatgpt",
        label: "ChatGPT plan (Sign in with ChatGPT)",
        backend: "chatgpt",
        keywords: &["chatgpt-plan"],
        request_apis: &["responses"],
        default_api_base: "https://api.openai.com/v1",
        is_oauth: true,
        strip_model_prefixes: &["chatgpt", "chatgpt-plan"],
        ..BASE
    },
    ProviderSpec {
        name: "aizen",
        label: "Aizen gateway",
        backend: "aizen",
        keywords: &["aizen"],
        request_apis: &["chat_completions"],
        default_api_base: "https://aizen.talmetis.com/v1",
        is_oauth: true,
        strip_model_prefixes: &["aizen"],
        ..BASE
    },
    ProviderSpec {
        name: "xai_grok",
        label: "xAI Grok",
        backend: "xai_grok",
        keywords: &["xai-grok", "xai_grok"],
        request_apis: &["responses"],
        default_api_base: "https://cli-chat-proxy.grok.com/v1",
        is_oauth: true,
        ..BASE
    },
    ProviderSpec {
        name: "github_copilot",
        label: "GitHub Copilot",
        backend: "github_copilot",
        keywords: &["github_copilot", "copilot"],
        default_api_base: "https://api.githubcopilot.com",
        strip_model_prefix: true,
        is_oauth: true,
        max_completion_tokens: true,
        responses: Some(ResponsesCaps {
            model_prefixes: OPENAI_STYLE_RESPONSES,
            route_reasoning: true,
            reasoning_replay: "encrypted",
            allows_chat_fallback: false,
            ..RESPONSES
        }),
        ..BASE
    },
    ProviderSpec {
        name: "deepseek",
        label: "DeepSeek",
        env_key: "DEEPSEEK_API_KEY",
        keywords: &["deepseek"],
        default_api_base: "https://api.deepseek.com",
        thinking_style: "thinking_type",
        responses: Some(ResponsesCaps {
            models: &["deepseek-v4-flash", "deepseek-v4-pro", "deepseek-v4-flash-vision-exp"],
            endpoint_models: &[("https://api.deepseek.com", &["deepseek-flash"])],
            reasoning_replay: "plaintext",
            ..RESPONSES
        }),
        ..BASE
    },
    ProviderSpec {
        name: "gemini_web",
        label: "Gemini Web (cookie)",
        backend: "gemini_web",
        default_api_base: "https://gemini.google.com",
        keywords: &["gemini_web", "gemini-web"],
        strip_model_prefixes: &["gemini_web", "gemini-web"],
        request_apis: &["gemini_web"],
        ..BASE
    },
    ProviderSpec {
        name: "gemini",
        label: "Gemini",
        env_key: "GEMINI_API_KEY",
        key_prefix: "AIza",
        keywords: &["gemini", "gemma"],
        default_api_base: "https://generativelanguage.googleapis.com/v1beta/openai/",
        ..BASE
    },
    ProviderSpec {
        name: "zhipu",
        label: "Zhipu AI",
        env_key: "ZAI_API_KEY",
        env_extras: &["ZHIPUAI_API_KEY"],
        keywords: &["zhipu", "glm", "zai"],
        default_api_base: "https://open.bigmodel.cn/api/paas/v4",
        ..BASE
    },
    ProviderSpec {
        name: "dashscope",
        label: "DashScope",
        env_key: "DASHSCOPE_API_KEY",
        keywords: &["qwen", "dashscope"],
        default_api_base: "https://dashscope.aliyuncs.com/compatible-mode/v1",
        thinking_style: "enable_thinking",
        ..BASE
    },
    ProviderSpec {
        name: "modelscope",
        label: "ModelScope",
        env_key: "MODELSCOPE_API_KEY",
        keywords: &["modelscope"],
        is_gateway: true,
        base_keyword: "modelscope",
        default_api_base: "https://api-inference.modelscope.cn/v1",
        strip_model_prefixes: &["modelscope"],
        thinking_style: "enable_thinking",
        ..BASE
    },
    ProviderSpec {
        name: "moonshot",
        label: "Moonshot",
        env_key: "MOONSHOT_API_KEY",
        keywords: &["moonshot", "kimi"],
        default_api_base: "https://api.moonshot.ai/v1",
        temperature_overrides: &[("kimi-k2.7", 1.0)],
        ..BASE
    },
    ProviderSpec {
        name: "kimi_coding",
        label: "Kimi Coding",
        backend: "anthropic",
        env_key: "KIMI_CODING_API_KEY",
        keywords: &["kimi-coding", "kimi_coding", "kimi-for-coding"],
        request_apis: &["anthropic_messages"],
        default_api_base: "https://api.kimi.com/coding/v1",
        default_headers: &[("User-Agent", "claude-code/0.1.0")],
        ..BASE
    },
    ProviderSpec {
        name: "minimax",
        label: "MiniMax",
        env_key: "MINIMAX_API_KEY",
        keywords: &["minimax"],
        default_api_base: "https://api.minimax.io/v1",
        thinking_style: "reasoning_split",
        effort_remap: &[("none", "low"), ("minimal", "low"), ("low", "low"), ("medium", "medium"), ("high", "high")],
        ..BASE
    },
    ProviderSpec {
        name: "minimax_anthropic",
        label: "MiniMax (Anthropic)",
        backend: "anthropic",
        env_key: "MINIMAX_API_KEY",
        keywords: &["minimax_anthropic"],
        request_apis: &["anthropic_messages"],
        default_api_base: "https://api.minimax.io/anthropic",
        ..BASE
    },
    ProviderSpec {
        name: "mistral",
        label: "Mistral",
        env_key: "MISTRAL_API_KEY",
        keywords: &["mistral", "magistral", "ministral", "codestral", "devstral"],
        default_api_base: "https://api.mistral.ai/v1",
        effort_remap: &[("minimal", "none"), ("low", "none"), ("medium", "high"), ("high", "high"), ("none", "none")],
        implicit_reasoning_models: &["magistral"],
        extract_thinking_blocks: true,
        strip_history_reasoning: true,
        ..BASE
    },
    ProviderSpec {
        name: "stepfun",
        label: "Step Fun",
        env_key: "STEPFUN_API_KEY",
        keywords: &["stepfun", "step"],
        default_api_base: "https://api.stepfun.com/v1",
        reasoning_as_content: true,
        ..BASE
    },
    ProviderSpec {
        name: "xiaomi_mimo",
        label: "Xiaomi MIMO",
        env_key: "XIAOMIMIMO_API_KEY",
        keywords: &["xiaomi_mimo", "mimo"],
        default_api_base: "https://api.xiaomimimo.com/v1",
        thinking_style: "thinking_type",
        ..BASE
    },
    ProviderSpec {
        name: "longcat",
        label: "LongCat",
        env_key: "LONGCAT_API_KEY",
        keywords: &["longcat"],
        default_api_base: "https://api.longcat.chat/openai/v1",
        ..BASE
    },
    ProviderSpec {
        name: "ant_ling",
        label: "Ant Ling",
        env_key: "ANT_LING_API_KEY",
        keywords: &["ant_ling", "ant-ling", "ling-", "ring-"],
        base_keyword: "ant-ling.com",
        default_api_base: "https://api.ant-ling.com/v1",
        ..BASE
    },
    ProviderSpec {
        name: "vllm",
        label: "vLLM",
        env_key: "HOSTED_VLLM_API_KEY",
        keywords: &["vllm"],
        is_local: true,
        ..BASE
    },
    ProviderSpec {
        name: "ollama",
        label: "Ollama",
        env_key: "OLLAMA_API_KEY",
        keywords: &["ollama", "nemotron"],
        is_local: true,
        base_keyword: "11434",
        default_api_base: "http://localhost:11434/v1",
        ..BASE
    },
    ProviderSpec {
        name: "lm_studio",
        label: "LM Studio",
        env_key: "LM_STUDIO_API_KEY",
        keywords: &["lm-studio", "lmstudio", "lm_studio"],
        is_local: true,
        base_keyword: "1234",
        default_api_base: "http://localhost:1234/v1",
        ..BASE
    },
    ProviderSpec {
        name: "atomic_chat",
        label: "Atomic Chat",
        env_key: "ATOMIC_CHAT_API_KEY",
        keywords: &["atomic-chat", "atomic_chat", "atomicchat"],
        is_local: true,
        base_keyword: "1337",
        default_api_base: "http://localhost:1337/v1",
        ..BASE
    },
    ProviderSpec {
        name: "ovms",
        label: "OpenVINO Model Server",
        keywords: &["openvino", "ovms"],
        is_direct: true,
        is_local: true,
        default_api_base: "http://localhost:8000/v3",
        ..BASE
    },
    ProviderSpec {
        name: "nvidia",
        label: "NVIDIA NIM",
        env_key: "NVIDIA_NIM_API_KEY",
        keywords: &["nvidia", "nemotron", "nvapi"],
        key_prefix: "nvapi-",
        base_keyword: "nvidia.com",
        default_api_base: "https://integrate.api.nvidia.com/v1",
        ..BASE
    },
    ProviderSpec {
        name: "groq",
        label: "Groq",
        env_key: "GROQ_API_KEY",
        key_prefix: "gsk_",
        keywords: &["groq"],
        default_api_base: "https://api.groq.com/openai/v1",
        ..BASE
    },
    ProviderSpec {
        name: "assemblyai",
        label: "AssemblyAI",
        env_key: "ASSEMBLYAI_API_KEY",
        keywords: &["assemblyai"],
        request_apis: &["transcription"],
        default_api_base: "https://api.assemblyai.com/v2",
        transcription_only: true,
        ..BASE
    },
    ProviderSpec {
        name: "qianfan",
        label: "Qianfan",
        env_key: "QIANFAN_API_KEY",
        keywords: &["qianfan", "ernie"],
        default_api_base: "https://qianfan.baidubce.com/v2",
        ..BASE
    },
];

/// `name` normalized like a config key ("GitHub-Copilot" -> "github_copilot").
pub fn normalize_name(name: &str) -> String {
    name.trim().replace('-', "_").to_lowercase()
}

pub fn find_provider_spec(name: &str) -> Option<&'static ProviderSpec> {
    let norm = normalize_name(name);
    PROVIDER_SPECS.iter().find(|s| s.name == norm)
}

/// The model's last path segment, lowercase ("openai/gpt-5" -> "gpt-5").
pub fn model_slug(model: &str) -> String {
    model.rsplit('/').next().unwrap_or(model).to_lowercase()
}

impl ProviderSpec {
    /// Removes only the provider prefixes this adapter owns.
    pub fn request_model_name(&self, model: &str) -> String {
        let Some((prefix, rest)) = model.split_once('/') else { return model.to_string() };
        if self.strip_model_prefix {
            return model.rsplit('/').next().unwrap_or(model).to_string();
        }
        let p = normalize_name(prefix);
        if self.strip_model_prefixes.iter().any(|s| normalize_name(s) == p) {
            return rest.to_string();
        }
        model.to_string()
    }
}

pub fn is_direct_openai_base(api_base: &str) -> bool {
    let b = api_base.trim().to_lowercase();
    b.is_empty() || (b.contains("api.openai.com") && !b.contains("openrouter"))
}

/// scheme, host, port and path without a trailing "/v1", for comparing bases.
fn base_identity(base: &str) -> String {
    let b = base.trim().trim_end_matches('/').to_lowercase();
    let (scheme, rest) = b.split_once("://").unwrap_or(("https", b.as_str()));
    let (host, path) = rest.split_once('/').map(|(h, p)| (h, format!("/{p}"))).unwrap_or((rest, String::new()));
    let host = if host.contains(':') { host.to_string() } else { format!("{host}:{}", if scheme == "http" { 80 } else { 443 }) };
    format!("{scheme}://{host}{}", path.trim_end_matches("/v1"))
}

impl ResponsesCaps {
    pub fn matches_model(&self, model: &str, api_base: Option<&str>) -> bool {
        let name = model.to_lowercase();
        let wire = model_slug(model);
        let endpoint = self
            .endpoint_models
            .iter()
            .filter(|(base, _)| api_base.is_none_or(|b| base_identity(b) == base_identity(base)))
            .flat_map(|(_, m)| m.iter());
        self.models.iter().chain(endpoint).any(|m| {
            let m = m.to_lowercase();
            name == m || name.ends_with(&format!("/{m}"))
        }) || self.model_prefixes.iter().any(|p| wire.starts_with(p))
    }

    /// Whether Responses is the preferred API for this model.
    pub fn prefers_responses(&self, model: &str, effort: Option<&str>, api_base: &str, default_base: &str) -> bool {
        if self.requires_direct_openai_base && !is_direct_openai_base(api_base) {
            return false;
        }
        let base = if api_base.is_empty() { default_base } else { api_base };
        self.matches_model(model, (!base.is_empty()).then_some(base))
            || (self.route_reasoning && effort.is_some_and(|e| !e.eq_ignore_ascii_case("none")))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn registry_has_upstream_providers() {
        // nanobot's 48, plus PUNI's ChatGPT plan (Sign in with ChatGPT) and Aizen gateway.
        assert_eq!(PROVIDER_SPECS.len(), 50);
        assert!(find_provider_spec("chatgpt").is_some_and(|s| s.is_oauth) && find_provider_spec("aizen").is_some_and(|s| s.is_oauth));
        let names: std::collections::HashSet<_> = PROVIDER_SPECS.iter().map(|s| s.name).collect();
        assert_eq!(names.len(), PROVIDER_SPECS.len());
        assert_eq!(find_provider_spec("GitHub-Copilot").unwrap().label, "GitHub Copilot");
    }

    #[test]
    fn a_key_variable_belongs_to_one_company() {
        // What it holds is sent to the provider's address, so two providers share
        // one only at the same host (OpenCode, MiniMax, the coding plans). Two
        // hosts of one company would be let through here by name, with the reason.
        let mut seen = std::collections::HashMap::new();
        for s in PROVIDER_SPECS.iter().filter(|s| !s.env_key.is_empty()) {
            let host = s.default_api_base.split("//").nth(1).and_then(|r| r.split('/').next()).unwrap_or("");
            let (first, its_host) = *seen.entry(s.env_key).or_insert((s.name, host));
            assert_eq!(its_host, host, "{} is sent to {first} and to {}", s.env_key, s.name);
        }
        for (name, key) in [
            ("openai", "OPENAI_API_KEY"),
            ("aihubmix", "AIHUBMIX_API_KEY"),
            ("siliconflow", "SILICONFLOW_API_KEY"),
            ("volcengine", "VOLCENGINE_API_KEY"),
            ("volcengine_coding_plan", "VOLCENGINE_API_KEY"),
            ("byteplus", "BYTEPLUS_API_KEY"),
            ("byteplus_coding_plan", "BYTEPLUS_API_KEY"),
            ("skywork", "APIFREE_API_KEY"),
        ] {
            assert_eq!(find_provider_spec(name).unwrap().env_key, key, "{name}");
        }
    }

    #[test]
    fn model_prefix_stripping() {
        let aihub = find_provider_spec("aihubmix").unwrap();
        assert_eq!(aihub.request_model_name("anthropic/claude-x"), "claude-x");
        let oc = find_provider_spec("opencode").unwrap();
        assert_eq!(oc.request_model_name("opencode-zen/gpt-5"), "gpt-5");
        assert_eq!(oc.request_model_name("openai/gpt-5"), "openai/gpt-5");
    }

    #[test]
    fn responses_routing() {
        let openai = find_provider_spec("openai").unwrap().responses.unwrap();
        assert!(openai.prefers_responses("gpt-5.1", None, "", "https://api.openai.com/v1"));
        assert!(!openai.prefers_responses("gpt-4.1", None, "https://api.openai.com/v1", ""));
        assert!(openai.prefers_responses("gpt-4.1", Some("high"), "https://api.openai.com/v1", ""));
        assert!(!openai.prefers_responses("gpt-5", None, "https://example.com/v1", ""));
        let ds = find_provider_spec("deepseek").unwrap().responses.unwrap();
        assert!(ds.prefers_responses("deepseek-flash", None, "", "https://api.deepseek.com"));
        assert!(!ds.prefers_responses("deepseek-flash", None, "https://other.example/v1", "https://api.deepseek.com"));
        assert!(ds.prefers_responses("x/deepseek-v4-pro", None, "https://other.example/v1", ""));
    }
}
