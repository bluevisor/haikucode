//! Tests: config.json round trips, legacy keys, atomic writes, picoder adoption.

use super::paths::adopt_picoder_from;
use super::*;

#[test]
fn a_malformed_mcp_entry_is_skipped_but_survives_a_rewrite() {
    let mut cfg = Config::default();
    let v = serde_json::json!({
        "mcp_servers": {
            "good": {"command": "npx", "args": ["x"]},
            "bad": {"cmd": "typo"}
        }
    });
    cfg.absorb_disk(&v);
    assert_eq!(cfg.mcp_servers.len(), 1, "the good server still loads");
    let out = cfg.to_disk_json();
    assert_eq!(out["mcp_servers"], v["mcp_servers"], "the raw entry round-trips verbatim");
}

/// One broken entry used to send the whole raw section to `extra`, which
/// was written last and so overwrote every typed change to that section: a
/// refreshed sign-in token or a price-currency change was silently lost.
/// Only the broken entry is kept raw now; typed entries are written over it.
#[test]
fn typed_updates_win_over_a_section_with_a_malformed_entry() {
    let v = serde_json::json!({
        "provider": "deepseek",
        "oauth": {
            "openai": {"access_token": "old", "refresh_token": "r", "expires_at": 1},
            "broken": {"refresh_token": 5}
        },
        "prices": {
            "deepseek": {"price_in": 1.0, "price_out": 2.0},
            "box": "not a list"
        },
        "models": {"m": {"temperature": 0.5}, "bad": {"temperature": "hot"}}
    });
    let mut c = Config::default();
    c.absorb_disk(&v);
    c.apply_patch(&ConfigPatch::SignedIn {
        provider: "openai".into(),
        token: OAuthToken { access_token: "new".into(), ..Default::default() },
    });
    c.apply_patch(&ConfigPatch::PriceCurrency("CNY".into()));
    let out = c.to_disk_json();
    assert_eq!(out["oauth"]["openai"]["access_token"], "new", "{out}");
    assert_eq!(out["oauth"]["broken"], v["oauth"]["broken"], "the broken entry is kept as it was");
    assert_eq!(out["prices"]["deepseek"]["price_currency"], "CNY");
    assert_eq!(out["prices"]["box"], "not a list");
    assert_eq!(out["models"]["bad"], v["models"]["bad"]);
    assert_eq!(out["models"]["m"]["temperature"], 0.5);
    // Signing out of a provider whose entry was broken forgets the raw copy too.
    c.apply_patch(&ConfigPatch::SignOut("broken".into()));
    assert!(c.to_disk_json()["oauth"].get("broken").is_none());
    // A section that isn't an object is kept until something real replaces it.
    let mut c = Config::default();
    c.absorb_disk(&serde_json::json!({"oauth": "garbage"}));
    assert_eq!(c.to_disk_json()["oauth"], "garbage");
    c.apply_patch(&ConfigPatch::SignedIn { provider: "openai".into(), token: OAuthToken { access_token: "t".into(), ..Default::default() } });
    assert_eq!(c.to_disk_json()["oauth"]["openai"]["access_token"], "t");
}

#[cfg(unix)]
#[test]
fn atomic_write_keeps_the_targets_file_mode() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("haikucode-aw-{}", std::process::id()));
    let _ = std::fs::create_dir_all(&dir);
    let path = dir.join("config.json");
    std::fs::write(&path, "{}").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    atomic_write(&path, b"{\"a\":1}").unwrap();
    let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode, 0o600, "rewrite must not widen permissions");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "{\"a\":1}");
    let _ = std::fs::remove_dir_all(&dir);
}

/// A first-ever write (no target yet) must not pass through a 0644 temp:
/// config.json holds API keys and sign-in tokens.
#[cfg(unix)]
#[test]
fn a_first_atomic_write_is_owner_only_and_the_config_dir_is_private() {
    use std::os::unix::fs::PermissionsExt;
    let dir = std::env::temp_dir().join(format!("haikucode-aw-new-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    super::create_private_dir(&dir.join("sub")).unwrap();
    let mode = |p: &std::path::Path| std::fs::metadata(p).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&dir.join("sub")), 0o700);
    let path = dir.join("sub/config.json");
    atomic_write(&path, b"{}").unwrap();
    assert_eq!(mode(&path), 0o600, "a fresh file starts owner-only");
    // An existing target keeps the mode its owner chose.
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    atomic_write(&path, b"{\"a\":1}").unwrap();
    assert_eq!(mode(&path), 0o640);
    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn custom_providers_round_trip_and_keep_their_model() {
    let mut c = Config::default();
    c.apply_patch(&ConfigPatch::AddProvider(CustomProvider {
        name: "gateway".into(),
        base_url: "https://gw.example/v1".into(),
        model: "m1".into(),
    }));
    c.apply_patch(&ConfigPatch::Provider {
        provider: "gateway".into(),
        base_url: "https://gw.example/v1".into(),
        model: "m1".into(),
    });
    c.apply_patch(&ConfigPatch::ApiKey("k".into()));
    // a model change while it's active is remembered in its entry
    c.model = "m2".into();
    c.sync_active_custom();
    c.apply_patch(&ConfigPatch::BaseUrl("https://gw2.example/v1".into()));
    let json = c.to_disk_json();
    let mut back = Config::default();
    back.absorb_disk(&json);
    assert_eq!(
        back.custom_provider("gateway"),
        Some(&CustomProvider { name: "gateway".into(), base_url: "https://gw2.example/v1".into(), model: "m2".into() })
    );
    assert_eq!(back.api_keys.get("gateway").map(String::as_str), Some("k"));
    let names: Vec<String> = back.provider_choices().into_iter().map(|(n, _, _)| n).collect();
    assert_eq!(names.last().map(String::as_str), Some("gateway"), "presets first, then custom");
    // removing forgets its key too
    back.apply_patch(&ConfigPatch::RemoveProvider("gateway".into()));
    assert!(back.custom_provider("gateway").is_none() && !back.api_keys.contains_key("gateway"));
}

#[test]
fn a_wizard_custom_provider_joins_the_list_on_load() {
    // Written by the setup wizard before custom providers were a list.
    let v = serde_json::json!({
        "provider": "litellm",
        "base_url": "https://llm.example/v1",
        "model": "gemini-x",
        "api_keys": {"litellm": "k", "deepseek": "d"}
    });
    let mut c = Config::default();
    c.absorb_disk(&v);
    assert_eq!(c.custom_provider("litellm").map(|p| p.model.as_str()), Some("gemini-x"));
    // a preset never joins, and malformed entries are skipped
    let v = serde_json::json!({
        "provider": "deepseek",
        "custom_providers": [{"name": "openai", "base_url": "https://x", "model": "m"}, {"name": "ok", "base_url": "https://y", "model": "m"}, 3]
    });
    let mut c = Config::default();
    c.absorb_disk(&v);
    let names: Vec<&str> = c.custom_providers.iter().map(|p| p.name.as_str()).collect();
    assert_eq!(names, ["ok"]);
}

#[test]
fn price_currency_is_normalized_and_persisted_only_when_set() {
    let mut c = Config::default();
    assert_eq!(
        c.price_currency(), "USD",
        "prices are quoted in USD by default"
    );
    assert!(
        c.to_disk_json().get("price_currency").is_none(),
        "the default stays out of the file, like the other price fields"
    );

    c.apply_patch(&ConfigPatch::PriceCurrency("cny".into()));
    assert_eq!(c.price_currency(), "CNY", "case is normalized on the way in");
    assert_eq!(c.to_disk_json()["price_currency"], "CNY");

    // A blank entry falls back to the documented default rather than
    // leaving the status line with no unit at all.
    c.apply_patch(&ConfigPatch::PriceCurrency("   ".into()));
    assert_eq!(c.price_currency(), "USD");
    assert!(c.to_disk_json().get("price_currency").is_none());
}

#[test]
fn a_hand_edited_price_currency_is_read_back() {
    let v: serde_json::Value = serde_json::from_str(r#"{"price_currency": "cny"}"#).unwrap();
    let code = v.get("price_currency").and_then(|x| x.as_str()).unwrap();
    assert_eq!(crate::money::Currency::parse(code).symbol, "¥");
}

/// The old `thinking: true` did something only on DeepSeek/GLM. Elsewhere
/// (here: a local Qwen behind Splash) it must stay a no-op, not become a
/// request that switches reasoning on.
#[test]
fn legacy_thinking_flag_keeps_its_old_reach() {
    let load = |v: serde_json::Value| {
        let mut c = Config::default();
        c.absorb_disk(&v);
        c.reasoning.as_str()
    };
    assert_eq!(load(serde_json::json!({"provider": "deepseek", "thinking": true})), "medium");
    assert_eq!(load(serde_json::json!({"provider": "zai", "thinking": true})), "medium");
    assert_eq!(load(serde_json::json!({"provider": "splash", "thinking": true})), "auto");
    // An explicit setting always wins.
    assert_eq!(load(serde_json::json!({"provider": "splash", "thinking": true, "reasoning": "high"})), "high");
}

#[test]
fn statusline_round_trips_and_stays_out_of_the_file_when_default() {
    let mut c = Config::default();
    assert!(c.to_disk_json().get("statusline").is_none());
    c.statusline = vec!["git".into(), "ctx".into()];
    let json = c.to_disk_json();
    assert_eq!(json["statusline"], serde_json::json!(["git", "ctx"]));
    let mut back = Config::default();
    back.absorb_disk(&json);
    assert_eq!(back.statusline, ["git", "ctx"]);
}

#[test]
fn atomic_write_replaces_and_leaves_no_temp() {
    let dir = std::env::temp_dir().join(format!("haikucode_atomic_test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let path = dir.join("state.json");
    std::fs::write(&path, b"old contents").unwrap();
    atomic_write(&path, b"new contents").unwrap();
    assert_eq!(std::fs::read_to_string(&path).unwrap(), "new contents");
    // The per-process temp file must not survive a successful write.
    let leftover = std::fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok())
        .any(|e| e.file_name().to_string_lossy().contains(".tmp."));
    assert!(!leftover, "atomic_write left a temp file behind");
    // Writing to a brand-new path works too.
    let fresh = dir.join("fresh.json");
    atomic_write(&fresh, b"{}").unwrap();
    assert_eq!(std::fs::read_to_string(&fresh).unwrap(), "{}");
    std::fs::remove_dir_all(&dir).ok();
}

/// picoder's directory is copied over once, without its `run/` sockets,
/// and never over an existing Haiku Code setup.
#[test]
fn picoder_settings_are_adopted_once() {
    let root = std::env::temp_dir().join(format!("hc-adopt-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&root);
    let (old, new) = (root.join("picoder"), root.join("haikucode"));
    std::fs::create_dir_all(old.join("sessions/abc")).unwrap();
    std::fs::create_dir_all(old.join("run")).unwrap();
    std::fs::write(old.join("config.json"), "{}").unwrap();
    std::fs::write(old.join("sessions/abc/1.json"), "[]").unwrap();
    std::fs::write(old.join("run/sock"), "").unwrap();
    assert!(adopt_picoder_from(&old, &new).unwrap().starts_with("imported"));
    assert!(new.join("config.json").is_file());
    assert!(new.join("sessions/abc/1.json").is_file());
    assert!(!new.join("run").exists());
    assert!(adopt_picoder_from(&old, &new).is_none(), "second run copies nothing");
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn with_lock_excludes_a_second_holder_and_releases_on_return() {
    let dir = std::env::temp_dir().join(format!("hc-lock-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let target = dir.join("state.json");
    let short = std::time::Duration::from_millis(50);
    let inner = with_lock(&target, short, || with_lock(&target, short, || ()).is_err()).unwrap();
    assert!(inner, "a second holder waits, then gives up");
    assert!(with_lock(&target, short, || 7).unwrap() == 7, "released after the first returned");
    assert!(!dir.join("state.json.lock").exists());
    let _ = std::fs::remove_dir_all(&dir);
}

/// Unknown top-level keys (a newer version's, or a setting another module
/// reads straight from the file) survive a rewrite without anyone listing
/// them; the keys haikucode models are never duplicated into `extra`, and
/// folded legacy keys are migrated rather than written back.
#[test]
fn unmodeled_keys_are_carried_through_and_modeled_ones_are_not() {
    let v = serde_json::json!({
        "provider": "deepseek",
        "thinking": true,
        "model_context_windows": {"m": 8192},
        "sandbox": {"network": false},
        "some_future_key": [1, 2, 3],
        "web_search": "brave"
    });
    let mut c = Config::default();
    c.absorb_disk(&v);
    assert!(c.extra.keys().all(|k| !super::disk::MODELED_KEYS.contains(&k.as_str())));
    let out = c.to_disk_json();
    for k in ["sandbox", "some_future_key", "web_search"] {
        assert_eq!(out[k], v[k], "{k}");
    }
    assert!(out.get("thinking").is_none() && out.get("model_context_windows").is_none(), "{out}");
    // Every key the writer produces is one the reader models, so it can't
    // also arrive through `extra`.
    let mut full = Config::default();
    full.prices.insert("deepseek".into(), PriceList { price_in: 1.0, ..Default::default() });
    full.apply_patch(&ConfigPatch::ApiKey("k".into()));
    full.apply_patch(&ConfigPatch::ContextWindow(std::num::NonZeroU32::new(1000)));
    full.statusline = vec!["git".into()];
    let out = full.to_disk_json();
    for k in out.as_object().unwrap().keys() {
        assert!(super::disk::MODELED_KEYS.contains(&k.as_str()), "{k} is written but not in MODELED_KEYS");
    }
}

/// Clearing a key removes the entry; the old empty-string "removal" was
/// written to disk as `"box": ""`.
#[test]
fn clearing_a_key_removes_the_entry_from_the_file() {
    let mut c = Config::default();
    c.apply_patch(&ConfigPatch::ProviderKey { provider: "box".into(), key: "k".into() });
    c.apply_patch(&ConfigPatch::ClearKey("box".into()));
    assert!(!c.api_keys.contains_key("box"));
    let out = c.to_disk_json();
    assert!(out.get("api_keys").and_then(|m| m.get("box")).is_none(), "{out}");
}

/// Saved names, old spellings included, read back as the same modes and
/// levels and are written back under their current names.
#[test]
fn permission_and_reasoning_names_round_trip() {
    for (name, want) in [("yolo", PermMode::Yolo), ("bypass", PermMode::Yolo), ("auto", PermMode::Yolo), ("plan", PermMode::Plan), ("ask", PermMode::Ask), ("nonsense", PermMode::Ask)] {
        assert_eq!(PermMode::parse(name), want, "{name}");
        assert_eq!(PermMode::from_flag(want.flag()), want);
    }
    for (name, want) in [("High", Some(Reasoning::High)), ("xhigh", Some(Reasoning::XHigh)), ("true", Some(Reasoning::Medium)), ("disabled", Some(Reasoning::Off)), ("huge", None)] {
        assert_eq!(Reasoning::parse(name), want, "{name}");
    }
    let mut c = Config::default();
    c.absorb_disk(&serde_json::json!({"permission": "bypass", "reasoning": "on"}));
    assert_eq!((c.permission, c.reasoning), (PermMode::Yolo, Reasoning::Medium));
    let out = c.to_disk_json();
    assert_eq!((out["permission"].as_str(), out["reasoning"].as_str()), (Some("yolo"), Some("medium")));
    assert!(Config::default().to_disk_json().get("permission").is_none());
}

/// A token whose lifetime is unknown is `None`, not a magic 0: older files'
/// 0 reads back as unknown, unknown is written as an absent key (which those
/// versions read as 0), and a known expiry round-trips.
#[test]
fn an_unknown_token_expiry_is_none_and_stays_readable() {
    let t: OAuthToken = serde_json::from_value(serde_json::json!({"access_token": "a", "expires_at": 0})).unwrap();
    assert_eq!(t.expires_at, None);
    assert!(!t.needs_refresh(), "no known expiry, no refresh");
    assert!(serde_json::to_value(&t).unwrap().get("expires_at").is_none());
    let t: OAuthToken = serde_json::from_value(serde_json::json!({"access_token": "a", "expires_at": 1})).unwrap();
    assert_eq!(t.expires_at, Some(1));
    assert!(t.needs_refresh(), "long expired");
    assert_eq!(serde_json::to_value(&t).unwrap()["expires_at"], 1);
}

/// A refresh under the lock starts from the disk copy: if another instance
/// already refreshed, this one adopts its token instead of spending the
/// (possibly rotated, so now retired) refresh token a second time.
#[test]
fn a_token_refreshed_by_another_instance_is_adopted_not_refreshed_again() {
    let stale = OAuthToken { access_token: "old".into(), refresh_token: "r1".into(), expires_at: Some(1), ..Default::default() };
    let fresh = OAuthToken { access_token: "new".into(), refresh_token: "r2".into(), expires_at: Some(now_unix() + 3600), ..Default::default() };
    assert_eq!(TokenStep::decide(Some(&fresh), &stale), TokenStep::Adopt(fresh.clone()));
    let disk_stale = OAuthToken { refresh_token: "r-disk".into(), ..stale.clone() };
    assert_eq!(TokenStep::decide(Some(&disk_stale), &stale), TokenStep::RefreshFrom(disk_stale.clone()), "the disk's refresh token is the newest");
    assert_eq!(TokenStep::decide(None, &stale), TokenStep::RefreshFrom(stale.clone()));
}
