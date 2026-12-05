//! Reading and writing config.json: the lenient loader, env overrides,
//! the minimal on-disk JSON, and single-field persist helpers.

use super::*;

/// How long a save waits for another instance's write (or sign-in refresh,
/// which holds the lock across one HTTP round trip) before giving up.
const CONFIG_LOCK_WAIT: std::time::Duration = std::time::Duration::from_secs(5);

/// Every top-level config.json key `absorb_disk` reads into a typed field —
/// including legacy keys it folds into newer ones and doesn't write back
/// (`model_context_windows`, `thinking`, `api`, the old global `auth_mode`).
/// Any other key is unknown here and carried through verbatim in `extra`.
pub(super) const MODELED_KEYS: &[&str] = &[
    "provider",
    "base_url",
    "model",
    "api_keys",
    "api_key",
    "oauth",
    "theme",
    "context_window",
    "models",
    "model_context_windows",
    "price_in",
    "price_out",
    "price_cached_in",
    "price_currency",
    "mcp_servers",
    "update_check",
    "show_thinking",
    "auto_commit",
    "statusline",
    "thinking",
    "permission",
    "auth_mode",
    "auth_modes",
    "max_tool_calls",
    "temperature",
    "reasoning",
    "apis",
    "api",
    "prices",
    "presets",
    "custom_providers",
];

impl Config {
    /// Read config.json leniently: each known field is merged independently,
    /// so one malformed field (a typo in mcp_servers, say) can't reset the
    /// others. No env override — this is the on-disk truth, safe to rewrite.
    /// Read every key haikucode understands out of one config.json document.
    pub(super) fn absorb_disk(&mut self, v: &serde_json::Value) {
        let cfg = self;
        if let Some(s) = v.get("provider").and_then(|x| x.as_str()) {
            cfg.provider = s.to_string();
        }
        if let Some(s) = v.get("base_url").and_then(|x| x.as_str()) {
            cfg.base_url = s.to_string();
        }
        if let Some(s) = v.get("model").and_then(|x| x.as_str()) {
            cfg.model = s.to_string();
        }
        // New-style per-provider keys (api_keys object).
        if let Some(map) = v.get("api_keys").and_then(|x| x.as_object()) {
            for (k, val) in map {
                if let Some(s) = val.as_str() {
                    cfg.api_keys.insert(k.clone(), s.to_string());
                }
            }
        }
        // Subscription-login tokens (one per provider). One malformed entry
        // must not take its siblings with it: see `absorb_section`.
        cfg.absorb_section(v, "oauth", |val| serde_json::from_value::<OAuthToken>(val.clone()).ok(), |c, k, t| {
            c.oauth.insert(k, t);
        });
        // Legacy single api_key field — use as fallback for the current
        // provider if no per-provider entry exists.
        if let Some(s) = v.get("api_key").and_then(|x| x.as_str()) {
            if !cfg.api_keys.contains_key(&cfg.provider) {
                cfg.api_keys.insert(cfg.provider.clone(), s.to_string());
            }
        }
        if let Some(s) = v.get("theme").and_then(|x| x.as_str()) {
            let s = s.to_string();
            // Validate; unknown theme names silently fall back to default
            // so a hand-edited config can't cause a broken UI.
            cfg.theme = if crate::ui::is_theme_name(&s) { s } else { default_theme() };
        }
        // 0 is auto, like an absent key: pinning it made every turn compact.
        if let Some(n) = v.get("context_window").and_then(|x| x.as_u64()) {
            cfg.context_window = std::num::NonZeroU32::new(n.min(u32::MAX as u64) as u32);
        }
        // Per-model overrides; one malformed entry is skipped on its own.
        cfg.absorb_section(v, "models", |val| serde_json::from_value::<ModelSettings>(val.clone()).ok(), |c, k, mut ms| {
            ms.context_window = ms.context_window.filter(|n| *n > 0);
            if !ms.is_empty() {
                c.models.insert(k, ms);
            }
        });
        // Legacy (pre-`models`): a bare per-model context-window map.
        if let Some(obj) = v.get("model_context_windows").and_then(|m| m.as_object()) {
            for (k, val) in obj {
                if let Some(n) = val.as_u64().filter(|n| *n > 0) {
                    let e = cfg.models.entry(k.clone()).or_default();
                    e.context_window.get_or_insert(n.min(u32::MAX as u64) as u32);
                }
            }
        }
        // Legacy: one top-level price list (`price_in`, `price_out`,
        // `price_currency`, `price_cached_in`). Read into a local and folded
        // into `prices` below — never kept as a second copy of the price.
        let legacy_price = |key: &str| v.get(key).and_then(|x| x.as_f64());
        let legacy_in = legacy_price("price_in");
        let legacy_out = legacy_price("price_out");
        let legacy_cached = legacy_price("price_cached_in");
        // An empty value keeps the documented default rather than producing
        // a unitless readout.
        let legacy_currency = v
            .get("price_currency")
            .and_then(|x| x.as_str())
            .map(|s| s.trim().to_ascii_uppercase())
            .filter(|s| !s.is_empty());
        cfg.absorb_section(v, "mcp_servers", McpServerConfig::parse, |c, k, m| {
            c.mcp_servers.insert(k, m);
        });
        if let Some(b) = v.get("update_check").and_then(|x| x.as_bool()) {
            cfg.update_check = b;
        }
        if let Some(b) = v.get("show_thinking").and_then(|x| x.as_bool()) {
            cfg.show_thinking = b;
        }
        if let Some(b) = v.get("auto_commit").and_then(|x| x.as_bool()) {
            cfg.auto_commit = b;
        }
        if let Some(list) = v.get("statusline").and_then(|x| x.as_array()) {
            cfg.statusline = list.iter().filter_map(|x| x.as_str().map(str::to_string)).collect();
        }
        // The old `thinking` switch only ever reached DeepSeek and GLM
        // (as their `thinking` field); every other provider ignored it.
        // Keep that: "medium" there, nothing sent elsewhere — mapping it
        // to "medium" for a local Qwen would switch reasoning on that
        // the user never actually had.
        if let Some(true) = v.get("thinking").and_then(|x| x.as_bool()) {
            if matches!(cfg.provider.as_str(), "deepseek" | "zai") {
                cfg.reasoning = Reasoning::Medium;
            }
        }
        if let Some(s) = v.get("permission").and_then(|x| x.as_str()) {
            cfg.permission = PermMode::parse(s);
        }
        // The old global `auth_mode` is deliberately not read: it predates
        // per-provider sign-in, and a stale "sub" would follow every provider.
        if let Some(map) = v.get("auth_modes").and_then(|x| x.as_object()) {
            for (k, val) in map {
                if let Some(s) = val.as_str() {
                    cfg.auth_modes.insert(k.clone(), s.to_string());
                }
            }
        }
        if let Some(n) = v.get("max_tool_calls").and_then(|x| x.as_u64()) {
            cfg.max_tool_calls = std::num::NonZeroU32::new(n.min(u32::MAX as u64) as u32);
        }
        if let Some(t) = v.get("temperature").and_then(|x| x.as_f64()) {
            cfg.temperature = Some(t);
        }
        if let Some(r) = v.get("reasoning").and_then(|x| x.as_str()) {
            cfg.reasoning = Reasoning::from(r);
        }
        if let Some(obj) = v.get("apis").and_then(|x| x.as_object()) {
            for (k, a) in obj {
                if let Some(a) = a.as_str().map(str::trim).filter(|a| !a.is_empty()) {
                    cfg.apis.insert(k.clone(), a.to_string());
                }
            }
        }
        // Legacy: one top-level `api`, which belonged to the provider active
        // when it was written.
        if let Some(a) = v.get("api").and_then(|x| x.as_str()).map(str::trim).filter(|a| !a.is_empty()) {
            let provider = cfg.provider.clone();
            cfg.apis.entry(provider).or_insert_with(|| a.to_string());
        }
        // Per-provider price lists (the cost counter follows the provider).
        cfg.absorb_section(v, "prices", |val| serde_json::from_value::<PriceList>(val.clone()).ok(), |c, k, p| {
            c.prices.insert(k, p);
        });
        if let Some(obj) = v.get("presets").and_then(|x| x.as_object()) {
            for (k, val) in obj {
                if !is_builtin_provider(k) {
                    continue;
                }
                if let Ok(p) = serde_json::from_value::<PresetState>(val.clone()) {
                    cfg.presets.insert(k.clone(), p);
                }
            }
        }
        if let Some(list) = v.get("custom_providers").and_then(|x| x.as_array()) {
            for item in list {
                match serde_json::from_value::<CustomProvider>(item.clone()) {
                    Ok(cp) if valid_custom_name(&cp.name).is_ok() && cp.base_url.starts_with("http") => {
                        cfg.custom_providers.retain(|c| c.name != cp.name);
                        cfg.custom_providers.push(cp);
                    }
                    _ => eprintln!("config: a custom_providers entry is malformed and was skipped"),
                }
            }
        }
        cfg.adopt_active_custom();
        // Legacy: the single top-level price list belonged to the provider
        // active when it was written. Fold it into the per-provider map so
        // switching providers and back keeps it — but only when the file
        // actually carries one of those keys: inventing a list from defaults
        // would freeze today's built-in prices as if the user had set them.
        let legacy_present = legacy_in.is_some() || legacy_out.is_some() || legacy_cached.is_some() || legacy_currency.is_some();
        if legacy_present && !cfg.prices.contains_key(&cfg.provider) {
            // A field the file lacks keeps what the provider would have
            // anyway: its built-in value (e.g. DeepSeek's 0.003 cache-hit
            // price, which legacy files predate), else the old global default.
            let base = built_in_prices(&cfg.provider);
            let list = PriceList {
                price_in: legacy_in.or(base.as_ref().map(|b| b.price_in)).unwrap_or_else(default_price_in),
                price_out: legacy_out.or(base.as_ref().map(|b| b.price_out)).unwrap_or_else(default_price_out),
                price_cached_in: legacy_cached.or(base.as_ref().and_then(|b| b.price_cached_in)),
                price_currency: legacy_currency.unwrap_or_else(default_price_currency),
            };
            cfg.prices.insert(cfg.provider.clone(), list);
        }
        // A stored list identical to the built-in one is not a user choice:
        // older versions wrote the built-in prices back as legacy top-level
        // fields, and the fold above then stored them as if user-set, so a
        // later change to the built-in table never reached that provider.
        cfg.drop_built_in_price_copies();
        // Everything else is carried through untouched: settings other parts
        // read straight from the file (`permissions`, `hooks`, `sandbox`,
        // `web_search`, …) and keys a newer version added. A rewrite must
        // never drop a key just because this list wasn't updated.
        if let Some(obj) = v.as_object() {
            for (k, x) in obj {
                if !MODELED_KEYS.contains(&k.as_str()) {
                    cfg.extra.insert(k.clone(), x.clone());
                }
            }
        }
    }

    /// Read one keyed section (`oauth`, `prices`, `mcp_servers`, `models`)
    /// entry by entry: each entry that parses goes through `put`; one that
    /// doesn't is kept raw in `kept[section]` and written back as it was
    /// (see `merged_section`), so a typo can neither take its siblings with it
    /// nor be lost on the next save. A section that isn't an object at all is
    /// kept raw whole. Only `mcp_servers` and `models` say so on stderr, as
    /// they always have: the loader also runs on every save, under the TUI.
    fn absorb_section<T>(
        &mut self,
        v: &serde_json::Value,
        section: &str,
        parse: impl Fn(&serde_json::Value) -> Option<T>,
        put: impl Fn(&mut Config, String, T),
    ) {
        let Some(m) = v.get(section) else { return };
        let warn = matches!(section, "mcp_servers" | "models");
        let Some(obj) = m.as_object() else {
            if warn {
                eprintln!("config: {section} is not an object and was ignored");
            }
            self.kept.insert(section.to_string(), m.clone());
            return;
        };
        let mut bad = serde_json::Map::new();
        for (k, val) in obj {
            match parse(val) {
                Some(t) => put(self, k.clone(), t),
                None => {
                    if warn {
                        eprintln!("config: {section}.{k} is malformed and was skipped");
                    }
                    bad.insert(k.clone(), val.clone());
                }
            }
        }
        if !bad.is_empty() {
            self.kept.insert(section.to_string(), serde_json::Value::Object(bad));
        }
    }

    /// Forget a malformed entry kept from the file (its provider was removed
    /// or signed out, so the raw copy must not come back on the next save).
    pub(super) fn forget_kept(&mut self, section: &str, key: &str) {
        if let Some(serde_json::Value::Object(bad)) = self.kept.get_mut(section) {
            bad.remove(key);
            if bad.is_empty() {
                self.kept.remove(section);
            }
        }
    }

    /// One keyed section as written: the malformed entries kept from the file,
    /// with every typed entry on top (a typed entry replaces a malformed one
    /// of the same name — a fresh sign-in over a broken token). `None` when
    /// there's nothing to write.
    fn merged_section(&self, section: &str, typed: serde_json::Value) -> Option<serde_json::Value> {
        let typed = match typed {
            serde_json::Value::Object(m) => m,
            _ => serde_json::Map::new(),
        };
        match self.kept.get(section) {
            Some(serde_json::Value::Object(bad)) => {
                let mut out = bad.clone();
                out.extend(typed);
                Some(serde_json::Value::Object(out))
            }
            // Not an object in the file: keep it until there's something real to write.
            Some(raw) if typed.is_empty() => Some(raw.clone()),
            _ => (!typed.is_empty()).then_some(serde_json::Value::Object(typed)),
        }
    }

    pub(super) fn load_disk() -> Config {
        let mut cfg = Config::default();
        if let Ok(text) = std::fs::read_to_string(config_path()) {
            if let Ok(v) = serde_json::from_str::<serde_json::Value>(&text) {
                cfg.absorb_disk(&v);
            }
        }
        // Resolve the effective key from the per-provider map.
        cfg.resolve_key();
        cfg
    }

    pub fn load() -> Config {
        let mut cfg = Self::load_disk();
        // First match wins, so HAIKUCODE_API_KEY (listed first) overrides the
        // provider-specific var.
        for var in key_env_vars(&cfg.provider) {
            if let Ok(k) = std::env::var(var) {
                if !k.is_empty() {
                    cfg.api_key = k;
                    cfg.key_from_env = true;
                    break;
                }
            }
        }
        cfg
    }

    /// Read-modify-write config.json under its cross-process lock: re-read
    /// the file, apply `f`, save. Without the lock two instances saving at
    /// once each loaded, changed one field and wrote, so the slower write
    /// silently dropped the other's change. Returns what `f` returned; an
    /// error means nothing was saved (callers say so, never swallow it).
    pub fn update_disk<T>(f: impl FnOnce(&mut Config) -> T) -> Result<T> {
        // Tests never touch the real config dir (no lockfile there either).
        if cfg!(test) {
            return Ok(f(&mut Config::default()));
        }
        // The lockfile lives beside config.json, so the dir must exist first.
        create_private_dir(&config_dir()).context("create config dir")?;
        with_lock(&config_path(), CONFIG_LOCK_WAIT, || {
            let mut disk = Config::load_disk();
            let out = f(&mut disk);
            disk.save().map(|()| out)
        })
        .context("config.json is held by another haikucode")?
    }

    /// Persist to disk with 0600 perms. An env-injected key is never written.
    pub fn save(&self) -> Result<()> {
        // UI tests flip the theme, permission mode and brief view, each of
        // which saves; never let them rewrite the real ~/config file.
        if cfg!(test) {
            return Ok(());
        }
        let dir = config_dir();
        create_private_dir(&dir).context("create config dir")?;
        let json = self.to_disk_json();
        let path = config_path();
        atomic_write(&path, serde_json::to_string_pretty(&json)?.as_bytes())
            .context("write config")?;
        set_private(&path);
        Ok(())
    }

    /// The exact JSON `save` writes: the core fields plus every user
    /// customization that differs from its default, so a model/theme rewrite
    /// can't drop the rest of the file. Split out from `save` so the
    /// preserve-what-the-user-set rules are testable without touching disk.
    pub(super) fn to_disk_json(&self) -> serde_json::Value {
        let mut on_disk = self.clone();
        on_disk.drop_built_in_price_copies();
        // Update the per-provider map with the current effective key (unless env-sourced).
        if !self.key_from_env && !self.api_key.is_empty() {
            on_disk.api_keys.insert(self.provider.clone(), self.api_key.clone());
        }
        let mut json = serde_json::json!({
            "provider": on_disk.provider,
            "base_url": on_disk.base_url,
            "model": on_disk.model,
            "theme": on_disk.theme,
        });
        // Write per-provider keys (the canonical store). Also write the legacy
        // api_key field with the current provider's key for older haikucode readers.
        if !on_disk.api_keys.is_empty() {
            json["api_keys"] = serde_json::to_value(&on_disk.api_keys).unwrap_or_default();
            if let Some(k) = on_disk.api_keys.get(&on_disk.provider) {
                if !self.key_from_env {
                    json["api_key"] = serde_json::json!(k);
                }
            }
        }
        // Subscription-login tokens, when any provider has been logged in.
        if let Some(m) = on_disk.merged_section("oauth", serde_json::to_value(&on_disk.oauth).unwrap_or_default()) {
            json["oauth"] = m;
        }
        // Preserve user customizations across model/theme rewrites; only
        // non-default values are written, keeping the common file minimal.
        if let Some(m) = on_disk.merged_section("mcp_servers", serde_json::to_value(&on_disk.mcp_servers).unwrap_or_default()) {
            json["mcp_servers"] = m;
        }
        if !on_disk.update_check {
            json["update_check"] = serde_json::json!(false);
        }
        if on_disk.show_thinking {
            json["show_thinking"] = serde_json::json!(true);
        }
        if !on_disk.statusline.is_empty() {
            json["statusline"] = serde_json::json!(on_disk.statusline);
        }
        if !on_disk.auto_commit {
            json["auto_commit"] = serde_json::json!(false);
        }
        // Only a window the user pinned is ever in the file; an auto one keeps
        // tracking the model on later launches.
        if let Some(n) = on_disk.context_window {
            json["context_window"] = serde_json::json!(n.get());
        }
        let models: BTreeMap<&String, &ModelSettings> = on_disk.models.iter().filter(|(_, m)| !m.is_empty()).collect();
        if let Some(m) = on_disk.merged_section("models", serde_json::to_value(&models).unwrap_or_default()) {
            json["models"] = m;
        }
        // The legacy top-level price fields, for older haikucode versions that
        // read only these: the active provider's user-set list, never the
        // built-in table (written back, a reload would take the table's
        // prices for a user list and freeze them) and never a model override
        // (which lives in `models`).
        if let Some(p) = on_disk.prices.get(&on_disk.provider) {
            json["price_in"] = serde_json::json!(p.price_in);
            json["price_out"] = serde_json::json!(p.price_out);
            json["price_currency"] = serde_json::json!(p.price_currency);
            if let Some(c) = p.price_cached_in {
                json["price_cached_in"] = serde_json::json!(c);
            }
        }
        if let Some(m) = on_disk.merged_section("prices", serde_json::to_value(&on_disk.prices).unwrap_or_default()) {
            json["prices"] = m;
        }
        if on_disk.permission != PermMode::default() {
            json["permission"] = serde_json::json!(on_disk.permission.as_str());
        }
        if !on_disk.auth_modes.is_empty() {
            json["auth_modes"] = serde_json::to_value(&on_disk.auth_modes).unwrap_or_default();
        }
        if let Some(n) = on_disk.max_tool_calls {
            json["max_tool_calls"] = serde_json::json!(n.get());
        }
        if let Some(t) = on_disk.temperature {
            json["temperature"] = serde_json::json!(t);
        }
        if on_disk.reasoning != Reasoning::default() {
            json["reasoning"] = serde_json::json!(on_disk.reasoning.as_str());
        }
        if !on_disk.apis.is_empty() {
            json["apis"] = serde_json::to_value(&on_disk.apis).unwrap_or_default();
        }
        if !on_disk.custom_providers.is_empty() {
            json["custom_providers"] = serde_json::to_value(&on_disk.custom_providers).unwrap_or_default();
        }
        if !on_disk.presets.is_empty() {
            json["presets"] = serde_json::to_value(&on_disk.presets).unwrap_or_default();
        }
        // Unmodeled keys never collide with a typed one (see MODELED_KEYS),
        // but a typed value must win if they ever did.
        for (k, v) in &on_disk.extra {
            if json.get(k).is_none() {
                json[k.as_str()] = v.clone();
            }
        }
        json
    }

    /// Forget every `prices` entry that equals its provider's built-in list:
    /// the table applies anyway, and a stored copy would pin today's prices.
    pub(super) fn drop_built_in_price_copies(&mut self) {
        self.prices.retain(|p, list| built_in_prices(p).as_ref() != Some(list));
    }
}

#[cfg(unix)]
fn set_private(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600));
}
#[cfg(not(unix))]
fn set_private(_path: &std::path::Path) {}
