//! Provider presets — one `ProviderSpec` row each — plus sign-in methods,
//! address checks and the context-window table.

use super::*;

/// ChatGPT sign-ins talk to the Codex backend, not api.openai.com.
pub const CHATGPT_CODEX_URL: &str = "https://chatgpt.com/backend-api/codex";

/// One way to authenticate with a provider.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AuthMethod {
    /// A pay-as-you-go API key.
    #[default]
    Api,
    /// A subscription login in the browser (OAuth).
    Sub,
    /// A coding-plan key, sent to the plan's own endpoint.
    Plan,
    /// No credentials (a local or open server).
    None,
}

impl AuthMethod {
    pub fn id(self) -> &'static str {
        match self {
            AuthMethod::Api => "api",
            AuthMethod::Sub => "sub",
            AuthMethod::Plan => "plan",
            AuthMethod::None => "none",
        }
    }

    pub fn parse(s: &str) -> AuthMethod {
        match s.trim() {
            "sub" | "subscription" | "oauth" => AuthMethod::Sub,
            "plan" | "coding_plan" => AuthMethod::Plan,
            "none" => AuthMethod::None,
            _ => AuthMethod::Api,
        }
    }
}

/// The sign-in methods `provider` offers, the default (API key) first.
pub fn auth_methods(provider: &str) -> Vec<AuthMethod> {
    if !is_builtin_provider(provider) {
        return vec![AuthMethod::Api, AuthMethod::None];
    }
    let s = spec(provider);
    let mut v = vec![AuthMethod::Api];
    if s.sub.is_some() {
        v.push(AuthMethod::Sub);
    }
    if s.plan.is_some() {
        v.push(AuthMethod::Plan);
    }
    v
}

/// A provider's subscription coding plan that is used with a key of its own
/// on a separate endpoint (Z.ai's GLM Coding Plan).
pub fn coding_plan_url(provider: &str) -> Option<&'static str> {
    spec(provider).plan.map(|p| p.url)
}

/// What the coding plan is called, for the UI.
pub fn coding_plan_label(provider: &str) -> &'static str {
    spec(provider).plan.map_or("coding plan", |p| p.label)
}

/// Where to get an API key for a preset, for the key prompt: the plan's own
/// page for a coding-plan key, else the provider's.
pub fn key_url(provider: &str, plan: bool) -> Option<&'static str> {
    let s = spec(provider);
    let plan_url = if plan { s.plan.and_then(|p| p.key_url) } else { None };
    plan_url.or(s.key_url)
}

/// Why a preset has no subscription sign-in, when people often look for one.
pub fn no_sub_reason(provider: &str) -> Option<&'static str> {
    spec(provider).no_sub_reason
}

/// Is `name` one of the built-in presets in `PROVIDERS`?
pub fn is_builtin_provider(name: &str) -> bool {
    SPECS.iter().any(|s| s.name == name)
}

/// Can `name` name a custom provider? Short, lowercase-ish, no spaces, not a
/// preset's name (those keep their own key env vars and API quirks).
pub fn valid_custom_name(name: &str) -> Result<(), String> {
    if name.is_empty() || name.len() > 32 {
        return Err("a provider name is 1 to 32 characters".into());
    }
    if !name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_' || c == '.') {
        return Err(format!("'{name}': use letters, digits, '-', '_' or '.'"));
    }
    if is_builtin_provider(name) {
        return Err(format!("'{name}' is a built-in provider"));
    }
    Ok(())
}

/// Validate API base addresses before saving or attaching credentials.
pub fn normalize_provider_url(value: &str) -> Result<String, String> {
    let value = value.trim().trim_end_matches('/');
    if !(value.starts_with("http://") || value.starts_with("https://")) {
        return Err("The URL must start with http:// or https:// and include a host".into());
    }
    let parsed = url::Url::parse(value).map_err(|_| "Enter a full API base URL, e.g. http://localhost:1234/v1".to_string())?;
    if !matches!(parsed.scheme(), "http" | "https") || parsed.host_str().is_none() {
        return Err("The URL must start with http:// or https:// and include a host".into());
    }
    if !parsed.username().is_empty() || parsed.password().is_some() {
        return Err("Put credentials in the API key field, not in the URL".into());
    }
    if parsed.query().is_some() || parsed.fragment().is_some() || value.chars().any(char::is_whitespace) {
        return Err("Use an API base URL without spaces, query parameters or a fragment".into());
    }
    if ["/chat/completions", "/models", "/responses"].iter().any(|suffix| parsed.path().ends_with(suffix)) {
        return Err("Use the API base URL (e.g. https://server.example/v1), without /chat/completions, /models or /responses".into());
    }
    Ok(parsed.as_str().trim_end_matches('/').to_string())
}

/// A provider's coding plan: a subscription key sent to the plan's own
/// endpoint instead of the pay-as-you-go one.
#[derive(Clone, Copy, Debug)]
pub struct PlanSpec {
    /// What the plan is called, for the UI.
    pub label: &'static str,
    /// The endpoint plan keys go to.
    pub url: &'static str,
    /// Where to get a plan key, when it isn't the provider's usual key page.
    pub key_url: Option<&'static str>,
}

/// A provider's subscription sign-in (OAuth in the browser).
#[derive(Clone, Copy, Debug)]
pub struct SubSpec {
    /// What the sign-in is called ("ChatGPT").
    pub label: &'static str,
    /// The subscription plans that include it, for the sign-in row.
    pub plans: Option<&'static str>,
    /// The vendor's OAuth registration (see `crate::auth::provider`).
    pub oauth: OAuthSpec,
    /// Signed-in requests go to ChatGPT's Codex backend instead of the
    /// preset's API: its own URL, the Responses protocol only, the system
    /// prompt as `instructions`, and no model list.
    pub codex_backend: bool,
}

/// The public client registration a vendor's own first-party CLI ships. They
/// are reverse-engineered and may change, so `crate::auth::provider` lets env
/// vars override every field without a rebuild.
#[derive(Clone, Copy, Debug)]
pub struct OAuthSpec {
    pub auth_url: &'static str,
    pub token_url: &'static str,
    pub client_id: &'static str,
    pub scope: &'static str,
    pub redirect_port: u16,
    pub redirect_path: &'static str,
    /// Extra query params for the authorize URL.
    pub extra: &'static [(&'static str, &'static str)],
}

/// A preset's built-in price list, per 1M tokens, for its default model.
#[derive(Clone, Copy, Debug)]
pub struct BuiltinPrices {
    pub input: f64,
    pub output: f64,
    pub cached: f64,
    pub currency: &'static str,
}

/// How a provider's chat/completions endpoint takes the `reasoning` setting:
/// only fields it accepts (OpenAI 400s on unknown ones). The Messages and
/// Responses adapters carry their own (see `crate::native`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ReasoningDialect {
    /// Self-hosted servers (Splash, vLLM, SGLang, llama.cpp): the chat
    /// template's thinking switch, plus `reasoning_effort` for those that
    /// read it.
    ChatTemplate,
    /// DeepSeek V4: thinking on/off plus an effort dial of low/high/max.
    DeepSeek,
    /// Zhipu switches thinking on or off; there's no effort dial.
    ThinkingSwitch,
    /// `reasoning_effort` up to high, `none` for off (Google, Groq).
    Effort,
    /// OpenAI's `reasoning_effort`: as `Effort`, but xhigh where the model
    /// has it.
    OpenAiEffort,
    /// A `reasoning` object the gateway maps to each model's own setting.
    /// OpenRouter's scale ends at xhigh (`max: false`); Vercel's AI Gateway
    /// goes up to max.
    ReasoningObject { max: bool },
    /// Nothing: Anthropic's own Messages API carries effort; its compat
    /// endpoint isn't mapped.
    Unmapped,
}

/// Which models at a provider take OpenAI-style `image_url` parts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ImageRule {
    /// Most servers accept the variant (a model that doesn't is learned
    /// from its 4xx, see `api::http`).
    All,
    /// Text-only: the provider rejects the variant outright.
    Never,
    /// Only models whose (lowercased) name contains this.
    ModelContains(&'static str),
}

/// Everything haikucode knows about one provider, in one row: where it lives,
/// how it signs in, what it costs and which protocol it speaks. Call sites ask
/// `spec(name)` instead of matching on provider names, so adding a preset is
/// one row and a stale quirk is visible where it's declared.
#[derive(Clone, Copy, Debug)]
pub struct ProviderSpec {
    pub name: &'static str,
    pub base_url: &'static str,
    pub default_model: &'static str,
    /// Env vars that may supply the API key, highest priority first. Only
    /// the configured provider's are ever read, so a machine with several
    /// providers' keys exported can't hand the wrong one to this one;
    /// HAIKUCODE_API_KEY, the explicit universal override, always leads.
    pub key_env: &'static [&'static str],
    /// Where to get an API key, for the key prompt.
    pub key_url: Option<&'static str>,
    pub plan: Option<PlanSpec>,
    pub sub: Option<SubSpec>,
    /// Why there's no subscription sign-in, where people often look for one.
    pub no_sub_reason: Option<&'static str>,
    /// `None` for a custom server: no known price, so its cost readout is
    /// hidden unless the user sets one.
    pub prices: Option<BuiltinPrices>,
    /// The protocol spoken when the `apis` setting doesn't pick one: the
    /// vendor's own where haikucode has an adapter for it.
    pub api: ApiKind,
    /// The old `thinking: true` switch reached this provider (as its
    /// `thinking` field), so loading it means reasoning "medium" here and
    /// nothing anywhere else.
    pub legacy_thinking: bool,
    /// The temperature sent when none is configured. Unset for most:
    /// forcing a low one on reasoning models sends them into repetition
    /// loops (Qwen wants 0.6–1.0), and OpenAI's reasoning models reject any
    /// value but 1.
    pub temperature: Option<f64>,
    /// How chat/completions carries the `reasoning` setting.
    pub reasoning: ReasoningDialect,
    /// Send `prompt_cache_key` on chat/completions (OpenAI routes requests
    /// sharing a key to the same cache; strict servers reject the field).
    pub cache_key: bool,
    pub images: ImageRule,
}

const fn prices(input: f64, output: f64, cached: f64) -> Option<BuiltinPrices> {
    Some(BuiltinPrices { input, output, cached, currency: "USD" })
}

/// What a custom (OpenAI-compatible) server gets: no price, no sign-in but a
/// key or none, only the universal key override, chat/completions.
static CUSTOM: ProviderSpec = ProviderSpec {
    name: "",
    base_url: "",
    default_model: "",
    key_env: &["HAIKUCODE_API_KEY"],
    key_url: None,
    plan: None,
    sub: None,
    no_sub_reason: None,
    prices: None,
    api: ApiKind::Chat,
    legacy_thinking: false,
    temperature: None,
    reasoning: ReasoningDialect::ChatTemplate,
    cache_key: false,
    images: ImageRule::All,
};

/// The presets, in picker order; the first is the default provider.
pub const SPECS: &[ProviderSpec] = &[
    ProviderSpec {
        name: "deepseek",
        base_url: "https://api.deepseek.com",
        default_model: "deepseek-flash",
        key_env: &["HAIKUCODE_API_KEY", "DEEPSEEK_API_KEY"],
        key_url: Some("platform.deepseek.com/api_keys"),
        prices: Some(BuiltinPrices { input: 0.15, output: 0.60, cached: DEEPSEEK_CACHE_HIT_PRICE, currency: "USD" }),
        legacy_thinking: true,
        // DeepSeek's docs want a low temperature for code, and it's what
        // haikucode always sent.
        temperature: Some(0.2),
        reasoning: ReasoningDialect::DeepSeek,
        // Flash (V4.1) takes images; V4 Pro rejects the variant.
        images: ImageRule::ModelContains("flash"),
        ..CUSTOM
    },
    ProviderSpec {
        name: "openai",
        base_url: "https://api.openai.com/v1",
        default_model: "gpt-4o-mini",
        key_env: &["HAIKUCODE_API_KEY", "OPENAI_API_KEY"],
        key_url: Some("platform.openai.com/api-keys"),
        sub: Some(SubSpec {
            label: "ChatGPT",
            plans: Some("Plus / Pro / Business"),
            oauth: OAuthSpec {
                auth_url: "https://auth.openai.com/oauth/authorize",
                token_url: "https://auth.openai.com/oauth/token",
                // Codex CLI's public client id.
                client_id: "app_EMoamEEZ73f0CkXaXp7hrann",
                scope: "openid profile email offline_access",
                redirect_port: 1455,
                redirect_path: "/auth/callback",
                extra: &[("prompt", "login"), ("id_token_add_organizations", "true")],
            },
            codex_backend: true,
        }),
        prices: prices(0.15, 0.60, 0.075),
        api: ApiKind::Responses,
        reasoning: ReasoningDialect::OpenAiEffort,
        cache_key: true,
        ..CUSTOM
    },
    ProviderSpec {
        name: "anthropic",
        base_url: "https://api.anthropic.com/v1",
        default_model: "claude-opus-5-5",
        key_env: &["HAIKUCODE_API_KEY", "ANTHROPIC_API_KEY"],
        key_url: Some("console.anthropic.com/settings/keys"),
        no_sub_reason: Some("Claude Pro/Max sign-in isn't available: Anthropic only allows it in its own apps"),
        prices: prices(15.0, 75.0, 1.50),
        api: ApiKind::Messages,
        reasoning: ReasoningDialect::Unmapped,
        ..CUSTOM
    },
    ProviderSpec {
        name: "groq",
        base_url: "https://api.groq.com/openai/v1",
        default_model: "llama-3.3-70b-versatile",
        key_env: &["HAIKUCODE_API_KEY", "GROQ_API_KEY"],
        key_url: Some("console.groq.com/keys"),
        prices: prices(0.59, 0.79, 0.059),
        reasoning: ReasoningDialect::Effort,
        ..CUSTOM
    },
    ProviderSpec {
        name: "openrouter",
        base_url: "https://openrouter.ai/api/v1",
        default_model: "openai/gpt-4o-mini",
        key_env: &["HAIKUCODE_API_KEY", "OPENROUTER_API_KEY"],
        key_url: Some("openrouter.ai/settings/keys"),
        prices: prices(0.15, 0.60, 0.075),
        reasoning: ReasoningDialect::ReasoningObject { max: false },
        ..CUSTOM
    },
    ProviderSpec {
        name: "google",
        base_url: "https://generativelanguage.googleapis.com/v1beta/openai",
        default_model: "gemini-2.5-flash",
        key_env: &["HAIKUCODE_API_KEY", "GOOGLE_API_KEY", "GEMINI_API_KEY"],
        key_url: Some("aistudio.google.com/apikey"),
        no_sub_reason: Some("Gemini sign-in isn't available yet: it needs Google's Code Assist API"),
        prices: prices(0.30, 2.50, 0.03),
        reasoning: ReasoningDialect::Effort,
        ..CUSTOM
    },
    ProviderSpec {
        name: "zai",
        base_url: "https://api.z.ai/api/paas/v4",
        default_model: "glm-5.2",
        key_env: &["HAIKUCODE_API_KEY", "ZAI_API_KEY", "ZHIPUAI_API_KEY"],
        key_url: Some("z.ai/manage-apikey/apikey-list"),
        plan: Some(PlanSpec {
            label: "GLM Coding Plan",
            url: "https://api.z.ai/api/coding/paas/v4",
            key_url: Some("z.ai/subscribe (then z.ai/manage-apikey/apikey-list)"),
        }),
        prices: prices(0.60, 2.20, 0.06),
        legacy_thinking: true,
        reasoning: ReasoningDialect::ThinkingSwitch,
        // Zhipu's models are text-only and reject the variant.
        images: ImageRule::Never,
        ..CUSTOM
    },
    ProviderSpec {
        name: "vercel",
        base_url: "https://ai-gateway.vercel.sh/v1",
        default_model: "anthropic/claude-sonnet-5.5",
        key_env: &["HAIKUCODE_API_KEY", "AI_GATEWAY_API_KEY"],
        key_url: Some("vercel.com → AI Gateway → API Keys"),
        prices: prices(3.00, 15.0, 0.30),
        reasoning: ReasoningDialect::ReasoningObject { max: true },
        ..CUSTOM
    },
];

/// The row for `name`: its preset, else the one every custom server shares.
pub fn spec(name: &str) -> &'static ProviderSpec {
    SPECS.iter().find(|s| s.name == name).unwrap_or(&CUSTOM)
}

/// The presets as (name, base_url, default model) — a view of `SPECS` for
/// the first-run wizard and the `/config` panel's provider row.
pub const PROVIDERS: &[(&str, &str, &str)] = &PROVIDER_ROWS;

const PROVIDER_ROWS: [(&str, &str, &str); SPECS.len()] = {
    let mut rows = [("", "", ""); SPECS.len()];
    let mut i = 0;
    while i < SPECS.len() {
        rows[i] = (SPECS[i].name, SPECS[i].base_url, SPECS[i].default_model);
        i += 1;
    }
    rows
};

/// The built-in price list for a preset name, if it has one.
pub fn built_in_prices(name: &str) -> Option<PriceList> {
    spec(name).prices.map(|p| PriceList {
        price_in: p.input,
        price_out: p.output,
        price_cached_in: Some(p.cached),
        price_currency: p.currency.to_string(),
    })
}

/// Env vars that may supply the API key for `provider` (see
/// `ProviderSpec::key_env`).
pub(super) fn key_env_vars(provider: &str) -> &'static [&'static str] {
    spec(provider).key_env
}

/// What one model can do, from its provider's row and its name: the one place
/// a model name is matched against families, so a request decides from these
/// fields instead of each adapter re-reading the name. What a model refuses
/// at run time folds in on top (`api::http`'s learned refusals).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ModelCaps {
    /// Best-known context window, when neither the user nor the provider
    /// says (see `known_context_window`).
    pub context_window: u32,
    /// Takes OpenAI-style image parts, as far as the provider's row knows.
    pub images: bool,
    /// An OpenAI reasoning model (o-series, GPT-5, codex, gpt-oss): on
    /// Responses it returns encrypted reasoning, so it is asked for it and a
    /// summary; any other model rejects that `include` with a 400.
    pub openai_reasoner: bool,
    pub effort: EffortDial,
}

/// What haikucode's reasoning levels become on each vendor's effort dial,
/// where the model's dial differs from the protocol's.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct EffortDial {
    /// OpenAI's floor, sent for "off": `none` on gpt-5.1 and later,
    /// `minimal` on the original gpt-5 models, `low` on the o-series.
    pub openai_off: &'static str,
    /// OpenAI's top, sent for xhigh and max (OpenAI has no max): `xhigh` on
    /// GPT-5.2 and later and the codex-max models, else `high`.
    pub openai_top: &'static str,
    /// Claude's xhigh: it arrived with Opus 4.7, so the 4.6 models and Opus
    /// 4.5 get `high`.
    pub claude_xhigh: &'static str,
    /// Claude's max: Opus 4.5 tops out at `high`.
    pub claude_max: &'static str,
}

impl EffortDial {
    /// The OpenAI (Responses or chat) `effort` for a level.
    pub fn openai(&self, level: &str) -> &'static str {
        match level {
            "low" => "low",
            "medium" => "medium",
            "high" => "high",
            "xhigh" | "max" => self.openai_top,
            _ => self.openai_off,
        }
    }

    /// The Messages `output_config.effort` for a level.
    pub fn claude<'a>(&self, level: &'a str) -> &'a str {
        match level {
            "xhigh" => self.claude_xhigh,
            "max" => self.claude_max,
            l => l,
        }
    }
}

/// `ModelCaps` for `model` at `provider`.
pub fn model_caps(provider: &str, model: &str) -> ModelCaps {
    let lower = model.to_ascii_lowercase();
    // Gateways prefix the vendor ("openai/o3"); the family is the last part.
    let bare = lower.rsplit('/').next().unwrap_or(&lower);
    let images = match spec(provider).images {
        ImageRule::All => true,
        ImageRule::Never => false,
        ImageRule::ModelContains(tag) => lower.contains(tag),
    };
    let gpt5_minor = bare.strip_prefix("gpt-5.").and_then(|r| r.split(|c: char| !c.is_ascii_digit()).next()?.parse::<u32>().ok());
    let openai_xhigh = gpt5_minor.is_some_and(|n| n >= 2) || bare.contains("codex-max");
    let opus_4_5 = lower.contains("opus-4-5");
    ModelCaps {
        context_window: known_context_window(model),
        images,
        openai_reasoner: ["o1", "o3", "o4", "gpt-5", "codex"].iter().any(|p| bare.starts_with(p)) || bare.contains("gpt-oss"),
        effort: EffortDial {
            openai_off: if bare.starts_with('o') {
                "low"
            } else if bare.starts_with("gpt-5") && !bare.starts_with("gpt-5.") {
                "minimal"
            } else {
                "none"
            },
            openai_top: if openai_xhigh { "xhigh" } else { "high" },
            claude_xhigh: if lower.contains("4-6") || opus_4_5 { "high" } else { "xhigh" },
            claude_max: if opus_4_5 { "high" } else { "max" },
        },
    }
}

/// Best-known context window (in tokens) for a model id, used when the
/// provider's `/models` endpoint doesn't advertise one (DeepSeek's now does,
/// as `context_window: 1048576`; older deployments and most OpenAI-compatible
/// servers return only `id`/`object`/`owned_by`). Matched by substring so
/// version suffixes need no enumerating. Conservative 128k fallback.
pub fn known_context_window(model: &str) -> u32 {
    let m = model.to_ascii_lowercase();
    if m.contains("deepseek") {
        // The API exposes v4 Flash under the bare alias `deepseek-flash` (no
        // "v4"), so match the family by either tag — otherwise the ctx bar and
        // auto-compaction would treat a 1M model as 128k and saturate 8x early.
        if m.contains("v4") || m.contains("flash") {
            1_000_000 // v4-pro and v4-flash both advertise 1M
        } else {
            128_000 // V3 / chat / reasoner
        }
    } else if m.contains("glm-5") || m.contains("glm-4-plus") {
        1_000_000 // GLM-5 / 5.1 / 5.2 / 4-plus all advertise 1M
    } else if m.contains("glm") {
        128_000 // GLM-4-Flash / GLM-4-Air / etc.
    } else if m.contains("claude") {
        // Haiku 4.5 is 200k; the current Opus/Sonnet/Fable models are 1M.
        if m.contains("haiku") { 200_000 } else { 1_000_000 }
    } else {
        // Unknown model: assume the conservative window rather than the 1M
        // default, or auto-compaction would wait until ~800k tokens and the
        // provider would reject the request long before that.
        128_000
    }
}
