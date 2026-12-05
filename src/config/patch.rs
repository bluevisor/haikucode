//! `ConfigPatch`: one `/config` change, applied live and mirrored to disk.

use super::*;

/// One settings change from the `/config` panel. The worker applies it to its
/// live config and mirrors it to disk (each variant maps onto one field).
#[derive(Clone)]
pub enum ConfigPatch {
    Provider { provider: String, base_url: String, model: String },
    /// Add a custom provider, or replace the one with the same name.
    AddProvider(CustomProvider),
    /// Forget a custom provider (its saved key goes with it).
    RemoveProvider(String),
    /// Save the API key for one provider, active or not (the `/provider`
    /// wizard stores it before switching, so the switch finds it).
    ProviderKey { provider: String, key: String },
    /// Forget one provider's saved API key (a keyless server, or a custom
    /// server whose address changed): the entry goes, not an empty string.
    ClearKey(String),
    BaseUrl(String),
    ApiKey(String),
    /// `/effort` or the /config row.
    Reasoning(Reasoning),
    Permission(PermMode),
    AutoCommit(bool),
    /// None is auto.
    ContextWindow(Option<std::num::NonZeroU32>),
    /// None is auto.
    MaxToolCalls(Option<std::num::NonZeroU32>),
    /// One provider's sign-in method, active or not (the `/provider` wizard
    /// sets it before switching).
    ProviderAuth { provider: String, mode: String },
    /// A subscription login finished: keep its token.
    SignedIn { provider: String, token: OAuthToken },
    /// Forget a provider's subscription login (back to its API key).
    SignOut(String),
    /// ISO code the price list is quoted in (see `Config::price_currency()`).
    PriceCurrency(String),
}

impl Config {
    pub fn apply_patch(&mut self, p: &ConfigPatch) {
        match p {
            ConfigPatch::Provider { provider, base_url, model } => {
                // Remember what the provider being left was on (its model,
                // a preset's proxy URL), so switching back restores it.
                self.sync_active_custom();
                self.provider = provider.clone();
                self.base_url = base_url.clone();
                self.model = model.clone();
                // Swap to the new provider's saved key (or empty); its
                // sign-in method follows from `auth()`.
                self.resolve_key();
            }
            ConfigPatch::AddProvider(cp) => {
                self.custom_providers.retain(|c| c.name != cp.name);
                self.custom_providers.push(cp.clone());
            }
            ConfigPatch::ProviderKey { provider, key } => {
                self.api_keys.insert(provider.clone(), key.clone());
                if &self.provider == provider {
                    self.api_key = key.clone();
                    self.key_from_env = false;
                }
            }
            ConfigPatch::ClearKey(provider) => {
                self.api_keys.remove(provider);
                if &self.provider == provider {
                    // An exported key may still apply.
                    self.resolve_key();
                }
            }
            ConfigPatch::RemoveProvider(name) => {
                self.custom_providers.retain(|c| &c.name != name);
                self.api_keys.remove(name);
                self.oauth.remove(name);
                self.forget_kept("oauth", name);
                self.auth_modes.remove(name);
            }
            ConfigPatch::ProviderAuth { provider, mode } => {
                let m = AuthMethod::parse(mode);
                if m == AuthMethod::Api {
                    self.auth_modes.remove(provider);
                } else if auth_methods(provider).contains(&m) {
                    self.auth_modes.insert(provider.clone(), m.id().to_string());
                }
            }
            ConfigPatch::SignedIn { provider, token } => {
                self.oauth.insert(provider.clone(), token.clone());
            }
            ConfigPatch::SignOut(provider) => {
                self.oauth.remove(provider);
                self.forget_kept("oauth", provider);
                if self.auth_for(provider) == AuthMethod::Sub {
                    self.auth_modes.remove(provider);
                }
            }
            ConfigPatch::BaseUrl(u) => {
                self.base_url = u.clone();
                self.sync_active_custom();
            }
            ConfigPatch::ApiKey(k) => {
                self.api_key = k.clone();
                self.api_keys.insert(self.provider.clone(), k.clone());
                self.key_from_env = false;
            }
            ConfigPatch::Reasoning(r) => self.reasoning = *r,
            ConfigPatch::Permission(m) => self.permission = *m,
            ConfigPatch::AutoCommit(b) => self.auto_commit = *b,
            ConfigPatch::ContextWindow(n) => self.set_context_window(*n),
            ConfigPatch::MaxToolCalls(n) => self.max_tool_calls = *n,
            ConfigPatch::PriceCurrency(c) => {
                let c = c.trim().to_ascii_uppercase();
                let c = if c.is_empty() {
                    default_price_currency()
                } else {
                    c
                };
                // The currency belongs to the list the cost readout uses: a
                // model's own (when it sets a currency, or prices a server
                // that has no list), else the active provider's list, the
                // user-set one or the built-in table's. With no list at all
                // there is nothing to relabel: a fresh 0/0 list would turn a
                // hidden (unknown) cost into a confident 0.00.
                let no_base = self.price_list().is_none();
                let key = self
                    .model_settings_key()
                    .filter(|k| {
                        let m = &self.models[*k];
                        m.price_currency.is_some() || (no_base && m.price_in.is_some() && m.price_out.is_some())
                    })
                    .cloned();
                if let Some(k) = key {
                    self.models.entry(k).or_default().price_currency = Some(c);
                } else if let Some(mut list) = self.price_list() {
                    list.price_currency = c;
                    self.prices.insert(self.provider.clone(), list);
                    self.drop_built_in_price_copies();
                }
            }
        }
    }

    /// Mirror one patch to disk, preserving every other field.
    pub fn persist_patch(p: &ConfigPatch) {
        let mut disk = Config::load_disk();
        disk.apply_patch(p);
        let _ = disk.save();
    }
}
