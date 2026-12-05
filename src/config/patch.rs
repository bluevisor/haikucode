//! `ConfigPatch`: one settings change, applied live and mirrored to disk,
//! and what each one sets off in the worker (`PatchEffects`).

use super::*;

/// One settings change. The UI applies it to its copy and sends it to the
/// worker, which applies the same patch to its live config and mirrors it to
/// disk — so the two copies and the file can't disagree on what a change does.
#[derive(Clone, Debug)]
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
    /// The model, on the active provider (remembered in its entry).
    Model(String),
    /// The theme name (`/theme`, the picker, the /config row).
    Theme(String),
    /// Full thinking and tool output (true) or brief summaries.
    ShowThinking(bool),
    /// The status row's segments; empty is the default row.
    Statusline(Vec<String>),
}

/// What applying a patch sets off in the worker, beyond the config itself.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PatchEffects {
    /// The system prompt's git instructions follow `auto_commit`.
    pub rebuild_system_prompt: bool,
    /// The balance belongs to the account the credentials name, and is
    /// shown in the price list's currency.
    pub refresh_balance: bool,
    /// The window in effect may have changed (another model or server, a
    /// pin set or cleared).
    pub refresh_context_window: bool,
}

impl ConfigPatch {
    /// What this patch sets off (see `PatchEffects`): a pure mapping, so the
    /// worker's dispatch stays a list of effects and each rule is tested.
    pub fn effects(&self) -> PatchEffects {
        use ConfigPatch as P;
        PatchEffects {
            rebuild_system_prompt: matches!(self, P::AutoCommit(_)),
            refresh_balance: matches!(
                self,
                P::Provider { .. }
                    | P::PriceCurrency(_)
                    | P::BaseUrl(_)
                    | P::ApiKey(_)
                    | P::ProviderKey { .. }
                    | P::ClearKey(_)
                    | P::ProviderAuth { .. }
                    | P::SignOut(_)
            ),
            refresh_context_window: matches!(self, P::Provider { .. } | P::Model(_) | P::BaseUrl(_) | P::ContextWindow(_)),
        }
    }

    /// The transcript line the worker shows once `cfg` has the patch
    /// applied, for the changes the user should see confirmed there.
    pub fn announcement(&self, cfg: &Config) -> Option<String> {
        match self {
            // Cycling the provider row lands on providers with no key; say
            // so now, not as a setup wizard next launch.
            ConfigPatch::Provider { provider, .. } if !cfg.has_credentials() => {
                Some(format!("provider set to {provider} (not set up yet: /provider {provider} to sign in)"))
            }
            ConfigPatch::Provider { provider, .. } => Some(format!("provider set to {provider}")),
            ConfigPatch::Model(m) => Some(format!("model set to {m}")),
            _ => None,
        }
    }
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
            ConfigPatch::Model(m) => {
                self.model = m.clone();
                self.sync_active_custom();
            }
            ConfigPatch::Theme(t) => self.theme = t.clone(),
            ConfigPatch::ShowThinking(b) => self.show_thinking = *b,
            ConfigPatch::Statusline(s) => self.statusline = s.clone(),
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

    /// Mirror one patch to disk, preserving every other field (and every
    /// other instance's change: see `update_disk`).
    pub fn persist_patch(p: &ConfigPatch) -> Result<()> {
        Config::update_disk(|disk| disk.apply_patch(p))
    }
}
