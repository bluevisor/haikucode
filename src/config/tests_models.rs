//! Tests: providers, patches, price lists, per-model settings, context windows.

use super::*;
use super::patch::PatchEffects;
use super::providers::known_context_window;

#[test]
fn server_addresses_reject_mistakes_before_saving_credentials() {
    for valid in ["http://localhost:1234/v1", "http://127.0.0.1:11434/v1", "https://gateway.example/api/v1", "http://[::1]:8080/v1"] {
        assert_eq!(super::normalize_provider_url(&format!(" {valid}/ ")).unwrap(), valid);
    }
    for invalid in ["", "localhost:1234", "https://", "https:host/v1", "http:/host/v1", "ftp://host/v1", "https://host:bad/v1",
        "https://host/v1 with space", "https://host/v1?key=secret", "https://host/v1#fragment",
        "https://user:secret@host/v1", "https://host/v1/chat/completions", "https://host/v1/models/"] {
        assert!(super::normalize_provider_url(invalid).is_err(), "{invalid}");
    }
}

#[test]
fn patches_map_to_fields() {
    let mut c = Config::default();
    c.apply_patch(&ConfigPatch::Provider {
        provider: "openai".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-4o-mini".into(),
    });
    assert_eq!((c.provider.as_str(), c.model.as_str()), ("openai", "gpt-4o-mini"));
    c.apply_patch(&ConfigPatch::Reasoning(Reasoning::High));
    c.apply_patch(&ConfigPatch::Permission(PermMode::Plan));
    c.apply_patch(&ConfigPatch::AutoCommit(false));
    c.apply_patch(&ConfigPatch::ContextWindow(std::num::NonZeroU32::new(64000)));
    c.apply_patch(&ConfigPatch::MaxToolCalls(std::num::NonZeroU32::new(42)));
    assert_eq!(c.reasoning, "high");
    assert_eq!(c.permission, PermMode::Plan);
    assert!(!c.auto_commit);
    // A window set from the panel belongs to the model it's set on.
    assert_eq!(c.model_context_window(), Some(64000));
    assert_eq!(c.max_steps(), 42);
    c.apply_patch(&ConfigPatch::MaxToolCalls(None));
    assert_eq!(c.max_steps(), AUTO_STEPS);
    // A key set through the panel always counts as a disk key.
    c.key_from_env = true;
    c.apply_patch(&ConfigPatch::ApiKey("sk-x".into()));
    assert!(!c.key_from_env);
    // The pin is the model's, so it survives a reload (written under `models`).
    assert_eq!(c.to_disk_json()["models"][&c.model]["context_window"], 64000);
    // Back to auto: the entry goes, and the window follows the model again.
    c.apply_patch(&ConfigPatch::ContextWindow(None));
    assert_eq!(c.model_context_window(), None);
    assert_eq!(c.effective_context_window(), known_context_window(&c.model));
}

/// The cost counter follows the provider: switching presets takes their
/// built-in price lists with them; a custom server without a list has no
/// known cost.
#[test]
fn the_price_list_follows_the_active_provider() {
    let mut c = Config::default();
    let ds = c.price_list().unwrap();
    assert!((ds.price_in - 0.15).abs() < 1e-9 && (ds.price_out - 0.6).abs() < 1e-9);
    assert_eq!(ds.price_currency, "USD");

    c.apply_patch(&ConfigPatch::Provider {
        provider: "openai".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-4o-mini".into(),
    });
    let o = c.price_list().unwrap();
    assert!((o.price_in - 0.15).abs() < 1e-9 && (o.price_out - 0.6).abs() < 1e-9);
    assert!((o.price_cached() - 0.075).abs() < 1e-9, "OpenAI's cache-read price");

    c.apply_patch(&ConfigPatch::Provider {
        provider: "anthropic".into(),
        base_url: "https://api.anthropic.com/v1".into(),
        model: "claude-opus-5-5".into(),
    });
    let a = c.price_list().unwrap();
    assert!((a.price_in - 15.0).abs() < 1e-9 && (a.price_out - 75.0).abs() < 1e-9);

    c.apply_patch(&ConfigPatch::Provider {
        provider: "mylocal".into(),
        base_url: "http://localhost:11434/v1".into(),
        model: "qwen3".into(),
    });
    assert!(c.price_list().is_none(), "a custom server has no known price");
    assert_eq!(c.price_currency(), "USD", "an unknown price still has a unit");

    c.apply_patch(&ConfigPatch::Provider {
        provider: "anthropic".into(),
        base_url: "https://api.anthropic.com/v1".into(),
        model: "claude-opus-5-5".into(),
    });
    assert!((c.price_list().unwrap().price_in - 15.0).abs() < 1e-9, "switching back keeps the table's list");
}

/// A user-set price list wins over the built-in table and survives
/// switching providers and back.
#[test]
fn a_user_price_list_overrides_the_table_and_survives_a_round_trip() {
    let mut c = Config::default();
    c.prices.insert(
        "deepseek".into(),
        PriceList {
            price_in: 1.0,
            price_out: 4.0,
            price_cached_in: None,
            price_currency: "CNY".into(),
        },
    );
    assert_eq!(c.price_list().unwrap().price_currency, "CNY");
    assert_eq!(c.price_currency(), "CNY", "the readout's unit is the user's list's");

    c.apply_patch(&ConfigPatch::Provider {
        provider: "openai".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-4o-mini".into(),
    });
    assert_eq!(c.price_list().unwrap().price_currency, "USD", "openai gets its own list");

    c.apply_patch(&ConfigPatch::Provider {
        provider: "deepseek".into(),
        base_url: "https://api.deepseek.com".into(),
        model: "deepseek-flash".into(),
    });
    let back = c.price_list().unwrap();
    assert!((back.price_in - 1.0).abs() < 1e-9 && back.price_currency == "CNY", "the CNY list comes back");
}

/// A pre-per-provider file carries one top-level price list; it belongs
/// to the provider that was active when it was written, and the built-in
/// cache-hit price fills in where the file has none.
#[test]
fn a_legacy_top_level_price_list_folds_into_the_active_provider() {
    let v = serde_json::json!({
        "provider": "deepseek",
        "price_in": 1.0,
        "price_out": 4.0,
        "price_currency": "cny",
    });
    let mut c = Config::default();
    c.absorb_disk(&v);
    let list = c.price_list().unwrap();
    assert!((list.price_in - 1.0).abs() < 1e-9 && list.price_currency == "CNY");
    assert!((list.price_cached() - DEEPSEEK_CACHE_HIT_PRICE).abs() < 1e-9, "the built-in cache-hit price carries over");
    // Switching to another preset and back keeps the folded list.
    c.apply_patch(&ConfigPatch::Provider {
        provider: "openai".into(),
        base_url: "https://api.openai.com/v1".into(),
        model: "gpt-4o-mini".into(),
    });
    c.apply_patch(&ConfigPatch::Provider {
        provider: "deepseek".into(),
        base_url: "https://api.deepseek.com".into(),
        model: "deepseek-flash".into(),
    });
    assert!((c.price_list().unwrap().price_in - 1.0).abs() < 1e-9);
}

/// Older versions wrote the built-in list back as legacy top-level fields
/// (`price_cached_in` always, being set in the table), and the loader then
/// folded them into `prices` as if the user had set them, freezing the
/// table's prices for that provider. Nothing built-in is written now, and a
/// stored copy of the built-in list is dropped on load.
#[test]
fn built_in_prices_are_never_frozen_into_the_file() {
    let c = Config::default();
    let json = c.to_disk_json();
    for k in ["price_in", "price_out", "price_cached_in", "price_currency", "prices"] {
        assert!(json.get(k).is_none(), "{k} written for a built-in list: {json}");
    }
    // A file the old writer produced: the legacy cache price, and the
    // folded copy of the table in `prices`.
    let old = serde_json::json!({
        "provider": "anthropic",
        "price_in": 15.0, "price_out": 75.0, "price_cached_in": 1.5,
        "prices": {"deepseek": {"price_in": 0.15, "price_out": 0.6, "price_cached_in": 0.003, "price_currency": "USD"}}
    });
    let mut back = Config::default();
    back.absorb_disk(&old);
    assert!(back.prices.is_empty(), "copies of the table are not user lists: {:?}", back.prices);
    assert_eq!(back.price_list(), built_in_prices("anthropic"));
    // A real user list still survives, legacy fields and all.
    let mut u = Config::default();
    u.prices.insert("deepseek".into(), PriceList { price_in: 1.0, ..built_in_prices("deepseek").unwrap() });
    let json = u.to_disk_json();
    assert_eq!((json["price_in"].as_f64(), json["price_out"].as_f64()), (Some(1.0), Some(0.6)));
    let mut back = Config::default();
    back.absorb_disk(&json);
    assert_eq!(back.prices, u.prices);
}

/// No legacy key in the file, no folded list: a custom server stays without
/// a price (hidden cost) instead of getting the old global default.
#[test]
fn the_legacy_fold_needs_a_legacy_key() {
    let v = serde_json::json!({"provider": "box", "base_url": "http://localhost:1/v1", "model": "m"});
    let mut c = Config::default();
    c.absorb_disk(&v);
    assert!(c.prices.is_empty() && c.price_list().is_none());
    // One legacy field is enough; the rest come from the old defaults.
    let v = serde_json::json!({"provider": "box", "base_url": "http://localhost:1/v1", "model": "m", "price_currency": "eur"});
    let mut c = Config::default();
    c.absorb_disk(&v);
    let p = c.price_list().unwrap();
    assert_eq!((p.price_in, p.price_out, p.price_currency.as_str()), (0.15, 0.6, "EUR"));
}

/// A custom server without a price list stays hidden across save/reload:
/// no legacy top-level price may be written that reloads as a user list.
#[test]
fn a_custom_provider_without_a_list_keeps_its_cost_hidden() {
    let mut c = Config::default();
    c.custom_providers.push(CustomProvider {
        name: "mylocal".into(),
        base_url: "http://localhost:11434/v1".into(),
        model: "qwen3".into(),
    });
    c.apply_patch(&ConfigPatch::Provider {
        provider: "mylocal".into(),
        base_url: "http://localhost:11434/v1".into(),
        model: "qwen3".into(),
    });
    assert!(c.price_list().is_none());
    let json = c.to_disk_json();
    assert!(json.get("price_in").is_none() && json.get("price_currency").is_none(), "{json}");

    let mut back = Config::default();
    back.absorb_disk(&json);
    assert!(back.price_list().is_none(), "still hidden after a round trip");
    assert!(back.effective_price_list().is_none());
}

#[test]
fn deepseek_flash_takes_images_but_pro_does_not() {
    let mut c = Config::default();
    assert_eq!(c.model, "deepseek-flash");
    assert!(c.caps().images);
    c.model = "deepseek-v4-pro".into();
    assert!(!c.caps().images);
    c.provider = "zai".into();
    c.model = "glm-5.2".into();
    assert!(!c.caps().images);
    // The rule belongs to the provider: a "flash" model elsewhere doesn't
    // need the tag, and a gateway's DeepSeek Pro isn't presumed text-only.
    assert!(model_caps("google", "gemini-2.5-flash").images);
    assert!(model_caps("openrouter", "deepseek/deepseek-v4-pro").images);
}

/// Model families, one table: what each name implies for the effort dials
/// and encrypted reasoning, gateway prefixes and case included.
#[test]
fn model_caps_per_family() {
    let caps = |m: &str| model_caps("openai", m);
    // OpenAI reasoners and their floors.
    for (m, reasoner, off, top) in [
        ("o3", true, "low", "high"),
        ("o4-mini", true, "low", "high"),
        ("gpt-5", true, "minimal", "high"),
        ("gpt-5-mini", true, "minimal", "high"),
        ("gpt-5.1", true, "none", "high"),
        ("gpt-5.2", true, "none", "xhigh"),
        ("gpt-5.10-codex", true, "none", "xhigh"),
        ("gpt-5.1-codex-max", true, "none", "xhigh"),
        ("codex-mini-latest", true, "none", "high"),
        ("gpt-oss-120b", true, "none", "high"),
        ("gpt-4o-mini", false, "none", "high"),
        // A gateway prefix or capitals don't change the family.
        ("openai/o3", true, "low", "high"),
        ("openai/gpt-5.2", true, "none", "xhigh"),
        ("openai/gpt-5", true, "minimal", "high"),
        ("GPT-5", true, "minimal", "high"),
    ] {
        let c = caps(m);
        assert_eq!(c.openai_reasoner, reasoner, "{m}");
        assert_eq!((c.effort.openai("off"), c.effort.openai("max"), c.effort.openai("xhigh")), (off, top, top), "{m}");
        assert_eq!(c.effort.openai("medium"), "medium", "{m}");
    }
    // Claude: xhigh from Opus 4.7 on; Opus 4.5 tops out at high.
    for (m, xhigh, max) in [
        ("claude-opus-5-5", "xhigh", "max"),
        ("anthropic/claude-sonnet-5.5", "xhigh", "max"),
        ("claude-sonnet-4-6", "high", "max"),
        ("claude-opus-4-6", "high", "max"),
        ("claude-opus-4-5", "high", "high"),
    ] {
        let e = model_caps("anthropic", m).effort;
        assert_eq!((e.claude("xhigh"), e.claude("max"), e.claude("low")), (xhigh, max, "low"), "{m}");
    }
    // The context window rides along from the table.
    assert_eq!(model_caps("deepseek", "deepseek-flash").context_window, 1_000_000);
    assert_eq!(model_caps("zai", "glm-4-flash").context_window, 128_000);
    assert_eq!(model_caps("anthropic", "claude-haiku-4-5").context_window, 200_000);
}

#[test]
fn temperature_is_only_sent_when_configured_or_for_deepseek() {
    let mut c = Config::default();
    assert_eq!(c.provider, "deepseek");
    assert_eq!(c.temperature(), Some(0.2), "DeepSeek keeps its old 0.2");
    c.provider = "splash".into();
    assert_eq!(c.temperature(), None, "others get the model's own sampling");
    c.temperature = Some(0.7);
    assert_eq!(c.temperature(), Some(0.7));
}

#[test]
fn per_model_context_windows() {
    let v = serde_json::json!({
        "provider": "deepseek",
        "model": "Gemma4-26B-A4B-QAT",
        "context_window": 64000,
        "models": {
            "Gemma4-26B-A4B-QAT": {"context_window": 131072},
            "bad": {"context_window": "x"},
            "zero": {"context_window": 0}
        },
        // legacy map: folded in, never overriding a `models` value
        "model_context_windows": {"gemma4-coding-Q8_0": 8192, "Gemma4-26B-A4B-QAT": 1}
    });
    let mut c = Config::default();
    c.absorb_disk(&v);
    // the model's entry beats the global window; bad/zero entries are dropped
    assert_eq!(c.model_context_window(), Some(131072));
    assert_eq!(c.effective_context_window(), 131072);
    assert_eq!(c.models.len(), 2, "{:?}", c.models);
    // case-insensitive match
    c.model = "GEMMA4-CODING-q8_0".into();
    assert_eq!(c.effective_context_window(), 8192);
    // no entry: the global window
    c.model = "deepseek-flash".into();
    assert_eq!(c.model_context_window(), None);
    assert_eq!(c.effective_context_window(), 64000);
    // /config pins the window on the active model, never globally, so
    // the next /model doesn't inherit it...
    c.apply_patch(&ConfigPatch::ContextWindow(std::num::NonZeroU32::new(100_000)));
    assert_eq!((c.context_window, c.effective_context_window()), (std::num::NonZeroU32::new(64000), 100_000));
    assert_eq!(c.models["deepseek-flash"].context_window, Some(100_000));
    // ...updating an existing entry under its stored spelling
    c.model = "gemma4-26b-a4b-qat".into();
    c.apply_patch(&ConfigPatch::ContextWindow(std::num::NonZeroU32::new(65536)));
    assert_eq!(c.models["Gemma4-26B-A4B-QAT"].context_window, Some(65536));
    assert_eq!(c.context_window, std::num::NonZeroU32::new(64000));
    // round-trips through the file as `models`; the legacy key isn't rewritten
    let json = c.to_disk_json();
    assert_eq!(json["models"]["Gemma4-26B-A4B-QAT"]["context_window"], 65536);
    assert!(json.get("model_context_windows").is_none());
    let mut back = Config::default();
    back.absorb_disk(&json);
    assert_eq!(back.models, c.models);
    assert!(Config::default().to_disk_json().get("models").is_none());
}

#[test]
fn presets_remember_their_model_and_proxy_url() {
    let mut c = Config::default();
    let (openai_url, openai_model) = PROVIDERS.iter().find(|(n, ..)| *n == "openai").map(|(_, b, m)| (*b, *m)).unwrap();
    c.apply_patch(&ConfigPatch::Provider { provider: "openai".into(), base_url: openai_url.into(), model: openai_model.into() });
    c.apply_patch(&ConfigPatch::BaseUrl("https://proxy.example/v1".into()));
    c.model = "gpt-x".into();
    c.apply_patch(&ConfigPatch::Provider { provider: "deepseek".into(), base_url: "https://api.deepseek.com".into(), model: "deepseek-flash".into() });
    let back = c.provider_choices().into_iter().find(|(n, ..)| n == "openai").unwrap();
    assert_eq!((back.1.as_str(), back.2.as_str()), ("https://proxy.example/v1", "gpt-x"));
    // the preset's own URL isn't stored, so a later preset change applies
    assert_eq!(c.presets["deepseek"].base_url, None);
    // and it survives a reload
    let mut r = Config::default();
    r.absorb_disk(&c.to_disk_json());
    assert_eq!(r.presets, c.presets);
}

#[test]
fn per_model_temperature_and_prices_follow_the_model() {
    let v = serde_json::json!({
        "provider": "anthropic",
        "model": "claude-haiku-4-5",
        "temperature": 0.5,
        "models": {
            "claude-haiku-4-5": {"price_in": 1.0, "price_out": 5.0, "temperature": 0.9},
            "local-gemma": {"price_in": 0.0, "price_out": 0.0}
        }
    });
    let mut c = Config::default();
    c.absorb_disk(&v);
    assert_eq!(c.temperature(), Some(0.9));
    let p = c.effective_price_list().unwrap();
    assert_eq!((p.price_in, p.price_out), (1.0, 5.0));
    assert_eq!(p.price_cached_in, built_in_prices("anthropic").unwrap().price_cached_in, "unset fields come from the provider");
    // the provider's own list is untouched; it's the built-in one, so the
    // file carries no copy of it (legacy top-level fields included)
    assert_eq!(c.price_list().unwrap().price_in, 15.0);
    let json = c.to_disk_json();
    assert!(json.get("price_in").is_none() && json.get("prices").is_none(), "{json}");
    let mut back = Config::default();
    back.absorb_disk(&json);
    assert_eq!(back.price_list().unwrap().price_in, 15.0, "a model's price never leaks into the provider's list");
    // another model on the same provider: provider prices, global temperature
    c.model = "claude-opus".into();
    assert_eq!((c.effective_price_list().map(|p| p.price_in), c.temperature()), (Some(15.0), Some(0.5)));
    // a custom server without a list still gets a cost readout for a priced model
    c.provider = "box".into();
    c.model = "local-gemma".into();
    assert_eq!(c.price_list(), None);
    assert_eq!(c.effective_price_list().map(|p| p.price_in), Some(0.0));
    c.model = "other".into();
    assert_eq!(c.effective_price_list(), None);
}

/// No list to relabel: cycling the currency on a custom server without a
/// price list must not invent a 0/0 list (the cost would read 0.00 instead
/// of staying hidden); one model price alone on such a server isn't a list.
#[test]
fn no_price_list_means_no_cost_not_a_zero_cost() {
    let mut c = Config { provider: "box".into(), model: "local".into(), ..Default::default() };
    c.apply_patch(&ConfigPatch::PriceCurrency("EUR".into()));
    assert!(c.prices.is_empty() && c.effective_price_list().is_none());
    c.models.insert("local".into(), ModelSettings { price_in: Some(1.0), ..Default::default() });
    assert_eq!(c.effective_price_list(), None, "half a list stays hidden");
    c.models.insert("local".into(), ModelSettings { price_in: Some(1.0), price_out: Some(2.0), ..Default::default() });
    assert_eq!(c.effective_price_list().map(|p| (p.price_in, p.price_out)), Some((1.0, 2.0)));
    // With a model-priced list, the currency belongs to the model's entry.
    c.apply_patch(&ConfigPatch::PriceCurrency("eur".into()));
    assert_eq!((c.price_currency().as_str(), c.prices.is_empty()), ("EUR", true));
}

#[test]
fn the_wire_protocol_follows_the_provider() {
    // legacy top-level `api` belongs to the provider active when written
    let v = serde_json::json!({"provider": "vercel", "model": "m", "api": "messages"});
    let mut c = Config::default();
    c.absorb_disk(&v);
    assert!(matches!(c.api_kind(), ApiKind::Messages));
    assert_eq!(c.apis.get("vercel").map(String::as_str), Some("messages"));
    c.provider = "box".into();
    assert!(matches!(c.api_kind(), ApiKind::Chat), "a local server doesn't inherit the gateway's protocol");
    c.provider = "anthropic".into();
    assert!(matches!(c.api_kind(), ApiKind::Messages));
    let json = c.to_disk_json();
    assert!(json.get("api").is_none());
    assert_eq!(json["apis"]["vercel"], "messages");
}

#[test]
fn context_window_table_by_model() {
    assert_eq!(known_context_window("deepseek-v4-pro"), 1_000_000);
    assert_eq!(known_context_window("deepseek-v4-flash"), 1_000_000);
    // `deepseek-flash` is the API's own alias for v4 Flash — also 1M.
    assert_eq!(known_context_window("deepseek-flash"), 1_000_000);
    assert_eq!(known_context_window("deepseek-chat"), 128_000);
    assert_eq!(known_context_window("deepseek-reasoner"), 128_000);
    // A non-DeepSeek "flash" (GLM-4-Flash) must not inherit the 1M window.
    assert_eq!(known_context_window("glm-4-flash"), 128_000);
    // Unknown models fall back to the conservative 128k, not the 1M default.
    assert_eq!(known_context_window("gpt-4o-mini"), 128_000);
    // A fresh config auto-derives: nothing pinned, so it keeps tracking the
    // model and never gets written to disk.
    let c = Config::default();
    assert_eq!(c.pinned_context_window(), None);
    assert!(c.to_disk_json().get("context_window").is_none());
}

#[test]
fn env_keys_are_provider_scoped() {
    // Only the configured provider's var (plus the universal override)
    // can supply the key — never another provider's.
    for (name, _, _) in PROVIDERS {
        let vars = key_env_vars(name);
        assert_eq!(vars[0], "HAIKUCODE_API_KEY", "{name}: override must win");
        for v in &vars[1..] {
            let prov_upper = name.to_uppercase();
            assert!(
                v.starts_with(&prov_upper)
                    || (*name == "google" && v.starts_with("GEMINI"))
                    || (*name == "zai" && (v.starts_with("ZAI") || v.starts_with("ZHIPUAI")))
                    || (*name == "vercel" && *v == "AI_GATEWAY_API_KEY"),
                "{name} must not read {v}"
            );
        }
    }
    // Unknown/custom providers get only the explicit override.
    assert_eq!(key_env_vars("my-llm-box"), &["HAIKUCODE_API_KEY"]);
}

/// The spec table is the one place a preset is declared, so every row must be
/// complete: a key prompt, a price list, a sign-in it can actually run.
#[test]
fn every_preset_row_is_complete() {
    let mut names = std::collections::HashSet::new();
    for s in SPECS {
        assert!(names.insert(s.name), "{} is declared twice", s.name);
        assert!(s.base_url.starts_with("https://") && !s.default_model.is_empty(), "{}", s.name);
        assert!(s.key_env.len() >= 2 && s.key_env[0] == "HAIKUCODE_API_KEY", "{}: its own key var after the override", s.name);
        assert!(s.key_url.is_some(), "{}: the key prompt says where to get one", s.name);
        let p = s.prices.unwrap_or_else(|| panic!("{} has no built-in prices", s.name));
        assert!(p.input > 0.0 && p.output > 0.0 && p.cached >= 0.0, "{}", s.name);
        assert!(s.sub.is_none() || s.no_sub_reason.is_none(), "{}: a sign-in and a reason it has none", s.name);
        if let Some(plan) = s.plan {
            assert!(plan.url.starts_with("https://"), "{}", s.name);
            assert_ne!(key_url(s.name, true), key_url(s.name, false), "{}: the plan's key comes from its own page", s.name);
        }
    }
    // Config::default and the picker view both come from the table.
    let d = Config::default();
    assert_eq!((d.provider.as_str(), d.base_url.as_str(), d.model.as_str()), PROVIDERS[0]);
    assert_eq!(PROVIDERS.len(), SPECS.len());
    // A custom server: nothing known about it but the universal override.
    let c = spec("my-llm-box");
    assert!(c.prices.is_none() && c.sub.is_none() && c.plan.is_none() && !c.legacy_thinking);
    assert_eq!(c.api, ApiKind::Chat);
}

/// Every subscription row can run a sign-in: its OAuth registration builds,
/// and the label the UI shows is the row's own.
#[test]
fn every_subscription_provider_has_oauth_config() {
    let subs: Vec<&str> = SPECS.iter().filter(|s| s.sub.is_some()).map(|s| s.name).collect();
    assert_eq!(subs, ["openai"]);
    for s in SPECS {
        let oauth = crate::auth::provider(s.name);
        assert_eq!(oauth.is_some(), s.sub.is_some(), "{}", s.name);
        assert_eq!(auth_methods(s.name).contains(&AuthMethod::Sub), s.sub.is_some(), "{}", s.name);
        let (Some(o), Some(sub)) = (oauth, s.sub) else { continue };
        assert!(!o.client_id.is_empty() && o.auth_url.starts_with("https://") && o.token_url.starts_with("https://"));
        assert_eq!(o.label, sub.label);
        assert_eq!(crate::auth::sub_label(s.name), sub.label);
    }
    assert!(crate::auth::provider("my-llm-box").is_none());
}

/// `"context_window": 0` used to pin 0, read as 1 token, so every turn
/// compacted. 0 or absent is auto now: the pin, else what the provider
/// advertised, else the table, and a detection never lands in the config.
#[test]
fn a_zero_context_window_is_auto_and_detection_ranks_below_a_pin() {
    let mut c = Config::default();
    c.absorb_disk(&serde_json::json!({"model": "deepseek-chat", "context_window": 0}));
    assert_eq!(c.context_window, None);
    assert_eq!(c.effective_context_window(), 128_000, "the table's window for the model");
    assert_eq!(c.effective_context_window_with(Some(64_000)), 64_000, "a detected window beats the table");
    assert_eq!(c.effective_context_window_with(Some(0)), 128_000, "a detected 0 is no detection");
    c.absorb_disk(&serde_json::json!({"context_window": 200_000}));
    assert_eq!(c.effective_context_window_with(Some(64_000)), 200_000, "the user's pin beats detection");
    c.models.insert("deepseek-chat".into(), ModelSettings { context_window: Some(32_000), ..Default::default() });
    assert_eq!(c.effective_context_window_with(Some(64_000)), 32_000, "the model's own entry beats the global pin");
    assert!(c.to_disk_json()["context_window"] == 200_000);
}

/// What each patch sets off in the worker: one table, tested, instead of a
/// `matches!` per effect scattered through the dispatch.
#[test]
fn patch_effects_follow_what_the_patch_changes() {
    use ConfigPatch as P;
    let fx = |p: P| p.effects();
    let none = PatchEffects::default();
    assert!(fx(P::AutoCommit(false)).rebuild_system_prompt);
    let switch = fx(P::Provider { provider: "openai".into(), base_url: "u".into(), model: "m".into() });
    assert!(switch.refresh_balance && switch.refresh_context_window && !switch.rebuild_system_prompt);
    let model = fx(P::Model("m".into()));
    assert!(model.refresh_context_window && !model.refresh_balance);
    for p in [P::ApiKey("k".into()), P::ClearKey("x".into()), P::PriceCurrency("CNY".into()), P::SignOut("openai".into())] {
        assert!(fx(p.clone()).refresh_balance, "{p:?}");
    }
    let url = fx(P::BaseUrl("u".into()));
    assert!(url.refresh_balance && url.refresh_context_window);
    assert!(fx(P::ContextWindow(None)).refresh_context_window);
    for p in [P::Theme("HaikuOS".into()), P::ShowThinking(true), P::Statusline(vec![]), P::Permission(PermMode::Plan), P::Reasoning(Reasoning::Max)] {
        assert_eq!(fx(p.clone()), none, "{p:?}");
    }
}

#[test]
fn patch_announcements_name_the_switch() {
    let mut c = Config::default();
    let p = ConfigPatch::Provider { provider: "box".into(), base_url: "http://localhost:1/v1".into(), model: "m".into() };
    c.apply_patch(&p);
    assert!(p.announcement(&c).unwrap().contains("not set up yet"), "a keyless switch says how to sign in");
    assert_eq!(ConfigPatch::Model("x".into()).announcement(&c).as_deref(), Some("model set to x"));
    assert_eq!(ConfigPatch::Theme("HaikuOS".into()).announcement(&c), None);
}

/// The model, theme, brief view and status row are patches like every
/// other setting, so the UI copy, the worker's and the file agree.
#[test]
fn model_theme_thinking_and_statusline_are_patches() {
    let mut c = Config::default();
    c.custom_providers.push(CustomProvider { name: "box".into(), base_url: "http://localhost:1/v1".into(), model: "a".into() });
    c.apply_patch(&ConfigPatch::Provider { provider: "box".into(), base_url: "http://localhost:1/v1".into(), model: "a".into() });
    c.apply_patch(&ConfigPatch::Model("b".into()));
    assert_eq!(c.custom_provider("box").unwrap().model, "b", "the provider remembers its model");
    c.apply_patch(&ConfigPatch::Theme("Rainbow".into()));
    c.apply_patch(&ConfigPatch::ShowThinking(true));
    c.apply_patch(&ConfigPatch::Statusline(vec!["git".into()]));
    let mut back = Config::default();
    back.absorb_disk(&c.to_disk_json());
    assert_eq!((back.model.as_str(), back.theme.as_str(), back.show_thinking), ("b", "Rainbow", true));
    assert_eq!(back.statusline, ["git"]);
}
