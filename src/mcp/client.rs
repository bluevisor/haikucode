//! The MCP client: every configured server, running or not.

use super::config::{approval, expanded, read_store, record_approval, write_store, Origin};
use super::oauth::{discover, register_client, Token};
use super::render::{
    bind_prompt_args, dedupe_names, parse_prompts, parse_tools, render_prompt, render_resource,
    render_tool_result, resource_tools,
};
use super::transport::{http_post, Server};
use super::{
    transport_of, Fail, McpPrompt, McpRow, McpTool, ServerStatus, Transport, CALL_TIMEOUT, LIST_RESOURCES,
    MAX_PAGES, PROTOCOL_VERSION, READ_RESOURCE, TOKENS_FILE,
};
use crate::config::McpServerConfig;
use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::time::Duration;

/// How long a token-store update waits for another instance's lock (which
/// may be in the middle of a refresh request).
const TOKEN_LOCK_WAIT: Duration = Duration::from_secs(15);

// ---------------------------------------------------------------------------
// The client: every configured server, running or not
// ---------------------------------------------------------------------------

#[derive(Clone, Debug, PartialEq)]
enum State {
    Running,
    Failed(String),
    NeedsApproval,
    Denied,
    NeedsLogin,
}

struct Slot {
    name: String,
    /// As configured (unexpanded: `${VAR}`s are resolved at each connect).
    cfg: McpServerConfig,
    origin: Origin,
    state: State,
    server: Option<Server>,
    tools: Vec<McpTool>,
    prompts: Vec<McpPrompt>,
    resources: bool,
}

/// Owns the servers and the flattened tool list the model sees.
pub struct Mcp {
    slots: Vec<Slot>,
    tools: Vec<McpTool>,
    status: Vec<ServerStatus>,
    /// Where approvals and OAuth tokens are kept (haikucode's config dir).
    store: PathBuf,
    /// Refreshed tokens that couldn't be written back to the store, by server
    /// URL, with the error. Used in place of the (now retired) copy on disk
    /// and shown in the server's status, so the failure isn't silent.
    unsaved: BTreeMap<String, (Token, String)>,
}

impl Mcp {
    pub fn disabled() -> Mcp {
        Mcp::start(Vec::new(), crate::config::config_dir())
    }

    /// Start `entries` (see `entries`), keeping approvals and tokens under
    /// `store`. Project servers the user hasn't approved (for this exact
    /// entry) stay stopped. Failures are recorded in `status` (and reported via
    /// `/mcp`), never fatal.
    pub fn start(entries: Vec<(String, McpServerConfig, Origin)>, store: PathBuf) -> Mcp {
        let mut mcp = Mcp { slots: Vec::new(), tools: Vec::new(), status: Vec::new(), store, unsaved: BTreeMap::new() };
        mcp.sync(entries);
        mcp
    }

    /// Bring the running set in line with `entries` (the config as it is on
    /// disk now): start servers that were added, stop ones that were removed,
    /// restart ones whose entry changed, and leave the rest running untouched.
    /// Returns one line per change, for the user; empty when nothing changed.
    pub fn sync(&mut self, entries: Vec<(String, McpServerConfig, Origin)>) -> Vec<String> {
        let same = |a: &McpServerConfig, b: &McpServerConfig| serde_json::to_value(a).ok() == serde_json::to_value(b).ok();
        let mut changes = Vec::new();
        self.slots.retain_mut(|s| {
            let now = entries.iter().find(|(n, _, _)| *n == s.name);
            if now.is_some_and(|(_, c, o)| same(c, &s.cfg) && *o == s.origin) {
                return true;
            }
            if let Some(mut server) = s.server.take() {
                server.close();
            }
            if now.is_none() {
                changes.push(format!("mcp {}: removed from config, stopped", s.name));
            }
            false
        });
        for (name, cfg, origin) in entries {
            if self.slots.iter().any(|s| s.name == name) {
                continue;
            }
            let state = match &origin {
                Origin::Project { dir, hash } => match approval(&self.store, dir, &name, hash) {
                    Some(true) => State::Running,
                    Some(false) => State::Denied,
                    None => State::NeedsApproval,
                },
                Origin::Global => State::Running,
            };
            self.slots.push(Slot { name, cfg, origin, state, server: None, tools: Vec::new(), prompts: Vec::new(), resources: false });
            let i = self.slots.len() - 1;
            if self.slots[i].state == State::Running {
                self.open(i);
            }
            let s = &self.slots[i];
            changes.push(format!("mcp {}: loaded from config — {}", s.name, s.status().detail));
        }
        self.rebuild();
        changes
    }

    pub fn is_empty(&self) -> bool {
        self.slots.is_empty()
    }

    /// (Re)connect slot `i` and load its tools and prompts.
    fn open(&mut self, i: usize) {
        if let Some(mut old) = self.slots[i].server.take() {
            old.close();
        }
        let cfg = match expanded(&self.slots[i].cfg) {
            Ok(c) => c,
            Err(e) => {
                self.slots[i].state = State::Failed(e);
                return;
            }
        };
        let token = if transport_of(&cfg) == Ok(Transport::Http) { self.bearer(&cfg.url, false) } else { None };
        let slot = &mut self.slots[i];
        (slot.tools, slot.prompts, slot.resources) = (Vec::new(), Vec::new(), false);
        let mut server = match Server::connect(&cfg, token) {
            Ok(s) => s,
            Err(Fail::Auth(_)) => {
                slot.state = State::NeedsLogin;
                return;
            }
            Err(e) => {
                slot.state = State::Failed(e.to_string());
                return;
            }
        };
        // Older servers list tools without declaring the capability: always
        // ask, but only a server that declared tools fails over the answer.
        match server.list_all("tools/list", "tools") {
            Ok(t) => slot.tools = parse_tools(&slot.name, &t),
            Err(e) if server.has_tools => {
                server.close();
                slot.state = State::Failed(format!("tools/list failed: {e}"));
                return;
            }
            Err(_) => {}
        }
        if server.has_prompts {
            if let Ok(p) = server.list_all("prompts/list", "prompts") {
                slot.prompts = parse_prompts(&slot.name, &p);
            }
        }
        slot.resources = server.has_resources;
        slot.server = Some(server);
        slot.state = State::Running;
    }

    /// Refresh the flattened tool list and statuses after any change.
    fn rebuild(&mut self) {
        // Names must be unique across every running server (see
        // `dedupe_names`). Renaming in the slots keeps /mcp's list in step
        // with what the model sees, and is stable: names already unique stay.
        let live = |s: &&mut Slot| s.state == State::Running;
        dedupe_names(self.slots.iter_mut().filter(live).flat_map(|s| s.tools.iter_mut().map(|t| &mut t.full_name)));
        dedupe_names(self.slots.iter_mut().filter(live).flat_map(|s| s.prompts.iter_mut().map(|p| &mut p.command)));
        let running = || self.slots.iter().filter(|s| s.state == State::Running);
        let mut tools: Vec<McpTool> = running().flat_map(|s| s.tools.iter().cloned()).collect();
        if running().any(|s| s.resources) {
            tools.extend(resource_tools());
        }
        self.tools = tools;
        self.status = self.slots.iter().map(Slot::status).collect();
        if !self.unsaved.is_empty() {
            for (slot, st) in self.slots.iter().zip(&mut self.status) {
                let url = expanded(&slot.cfg).map(|c| c.url).unwrap_or_default();
                if let Some((_, e)) = self.unsaved.get(&url) {
                    st.detail.push_str(&format!(
                        " — its refreshed sign-in couldn't be saved ({e}); it works until haikucode exits, then needs /mcp login {}",
                        slot.name
                    ));
                }
            }
        }
    }

    pub fn tools(&self) -> &[McpTool] {
        &self.tools
    }

    pub fn status(&self) -> &[ServerStatus] {
        &self.status
    }

    /// True if `name` is one of our advertised tool names.
    pub fn handles(&self, name: &str) -> bool {
        self.tools.iter().any(|t| t.full_name == name)
    }

    /// Tools that only read (the resource tools): no approval, fine in plan mode.
    pub fn is_read_only(&self, name: &str) -> bool {
        name == LIST_RESOURCES || name == READ_RESOURCE
    }

    /// The prompts of the running servers as slash-palette entries
    /// (`/mcp__server__prompt`, description).
    pub fn prompt_palette(&self) -> Vec<(String, String)> {
        self.slots
            .iter()
            .filter(|s| s.state == State::Running)
            .flat_map(|s| s.prompts.iter())
            .map(|p| {
                let usage: Vec<String> =
                    p.arguments.iter().map(|(n, req)| if *req { format!("<{n}>") } else { format!("[{n}]") }).collect();
                let desc = if p.description.is_empty() { "MCP prompt".to_string() } else { p.description.clone() };
                let desc = if usage.is_empty() { desc } else { format!("{} — {desc}", usage.join(" ")) };
                (format!("/{}", p.command), desc)
            })
            .collect()
    }

    /// A request to server `name`, with the recovery each failure allows: an
    /// expired OAuth token is refreshed, a crashed stdio server is restarted
    /// once (only when the transport itself failed — a tool's own error must
    /// not re-run a side-effecting call), a wedged stdio server (timed out)
    /// is killed and restarted without re-running the call, and a rejected
    /// token marks the server as needing sign-in.
    fn request_on(&mut self, name: &str, method: &str, params: Value, timeout: Duration, cancel: Option<&AtomicBool>) -> Result<Value, Fail> {
        let i = self
            .slots
            .iter()
            .position(|s| s.name == name && s.server.is_some())
            .ok_or_else(|| Fail::Transport(format!("MCP server {name} is not running")))?;
        let http = self.slots[i].server.as_ref().is_some_and(Server::is_http);
        if http {
            // Swap in a fresh token before it lapses mid-call.
            let url = expanded(&self.slots[i].cfg).map(|c| c.url).unwrap_or_default();
            let token = self.bearer(&url, false);
            if let Some(s) = self.slots[i].server.as_mut() {
                s.set_token(token);
            }
            if !self.unsaved.is_empty() {
                self.rebuild();
            }
        }
        let r = self.slots[i].server.as_mut().map(|s| s.request(method, params.clone(), timeout, cancel));
        match r.unwrap_or_else(|| Err(Fail::Transport("not running".into()))) {
            Err(Fail::Transport(e)) if !http => {
                self.open(i);
                self.rebuild();
                if self.slots[i].state != State::Running {
                    return Err(Fail::Transport(format!("server crashed ({e}) and couldn't be restarted")));
                }
                let s = self.slots[i].server.as_mut().ok_or(Fail::Transport("not running".into()))?;
                s.request(method, params, timeout, cancel)
            }
            // A stdio server that misses the deadline is wedged, or at best
            // still busy: its late reply would sit in the pipe and every
            // later call would wait out its own timeout behind it. Replace
            // it, but don't re-send — the call may have had side effects.
            Err(Fail::Timeout(e)) if !http => {
                self.open(i);
                self.rebuild();
                Err(Fail::Timeout(match &self.slots[i].state {
                    State::Running => format!("{e}; restarted the server"),
                    _ => format!("{e}; the server couldn't be restarted: {}", self.status[i].detail),
                }))
            }
            Err(Fail::Auth(_)) if http => {
                let url = expanded(&self.slots[i].cfg).map(|c| c.url).unwrap_or_default();
                if let Some(token) = self.bearer(&url, true) {
                    if let Some(s) = self.slots[i].server.as_mut() {
                        s.set_token(Some(token));
                        if let Ok(v) = s.request(method, params, timeout, cancel) {
                            return Ok(v);
                        }
                    }
                }
                if let Some(mut s) = self.slots[i].server.take() {
                    s.close();
                }
                self.slots[i].state = State::NeedsLogin;
                self.rebuild();
                Err(Fail::Transport(format!("{name} needs you to sign in again: /mcp login {name}")))
            }
            r => r,
        }
    }

    /// Call an advertised tool with the given arguments; returns text.
    /// `cancel` aborts the wait (the server may still finish the work).
    pub fn call(&mut self, full_name: &str, args: &Value, cancel: &AtomicBool) -> String {
        match full_name {
            LIST_RESOURCES => return self.list_resources(args, cancel),
            READ_RESOURCE => return self.read_resource(args, cancel),
            _ => {}
        }
        let Some(tool) = self.tools.iter().find(|t| t.full_name == full_name).cloned() else {
            return format!("ERROR: unknown MCP tool {full_name}");
        };
        let params = json!({"name": tool.tool, "arguments": args});
        match self.request_on(&tool.server, "tools/call", params, CALL_TIMEOUT, Some(cancel)) {
            Ok(r) => render_tool_result(&r),
            Err(e) => format!("ERROR: MCP call failed: {e}"),
        }
    }

    fn resource_servers(&self, only: Option<&str>) -> Vec<String> {
        self.slots
            .iter()
            .filter(|s| s.state == State::Running && s.resources && only.is_none_or(|o| o == s.name))
            .map(|s| s.name.clone())
            .collect()
    }

    fn list_resources(&mut self, args: &Value, cancel: &AtomicBool) -> String {
        let only = args.get("server").and_then(Value::as_str).filter(|s| !s.is_empty());
        let names = self.resource_servers(only);
        if names.is_empty() {
            return match only {
                Some(o) => format!("ERROR: no running MCP server named {o} offers resources."),
                None => "No running MCP server offers resources.".into(),
            };
        }
        let mut out = String::new();
        for name in names {
            let listed = self.list_on(&name, "resources/list", "resources", cancel);
            match listed {
                Ok(items) if items.is_empty() => out.push_str(&format!("{name}: (no resources)\n")),
                Ok(items) => {
                    for r in items {
                        let s = |k: &str| r.get(k).and_then(Value::as_str).unwrap_or("");
                        out.push_str(&format!("{name}: {}", s("uri")));
                        if !s("name").is_empty() {
                            out.push_str(&format!(" — {}", s("name")));
                        }
                        if !s("mimeType").is_empty() {
                            out.push_str(&format!(" ({})", s("mimeType")));
                        }
                        if !s("description").is_empty() {
                            out.push_str(&format!(": {}", s("description")));
                        }
                        out.push('\n');
                    }
                }
                Err(e) => out.push_str(&format!("{name}: ERROR {e}\n")),
            }
            if let Ok(templates) = self.list_on(&name, "resources/templates/list", "resourceTemplates", cancel) {
                for t in templates {
                    let s = |k: &str| t.get(k).and_then(Value::as_str).unwrap_or("");
                    out.push_str(&format!("{name}: template {} — {}\n", s("uriTemplate"), s("name")));
                }
            }
        }
        crate::api::truncate(out.trim_end(), crate::api::MAX_TOOL_OUTPUT)
    }

    /// Every page of a list on server `name`.
    fn list_on(&mut self, name: &str, method: &str, key: &str, cancel: &AtomicBool) -> Result<Vec<Value>, Fail> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let page = self.request_on(name, method, params, CALL_TIMEOUT, Some(cancel))?;
            if let Some(items) = page.get(key).and_then(Value::as_array) {
                out.extend(items.iter().cloned());
            }
            match page.get("nextCursor").and_then(Value::as_str) {
                Some(c) if !c.is_empty() => cursor = Some(c.to_string()),
                _ => break,
            }
        }
        Ok(out)
    }

    fn read_resource(&mut self, args: &Value, cancel: &AtomicBool) -> String {
        let Some(uri) = args.get("uri").and_then(Value::as_str).filter(|s| !s.is_empty()) else {
            return "ERROR: read_mcp_resource needs a 'uri' (see list_mcp_resources).".into();
        };
        let named = args.get("server").and_then(Value::as_str).filter(|s| !s.is_empty());
        let candidates = self.resource_servers(named);
        let server = match (named, candidates.as_slice()) {
            (_, [one]) => one.clone(),
            (Some(n), []) => return format!("ERROR: no running MCP server named {n} offers resources."),
            (None, []) => return "ERROR: no running MCP server offers resources.".into(),
            (None, _) => return format!("ERROR: several servers offer resources ({}); pass 'server'.", candidates.join(", ")),
            (Some(n), _) => n.to_string(),
        };
        match self.request_on(&server, "resources/read", json!({"uri": uri}), CALL_TIMEOUT, Some(cancel)) {
            Ok(r) => render_resource(&r),
            Err(e) => format!("ERROR: reading {uri} failed: {e}"),
        }
    }

    /// Fetch prompt `command` (`mcp__server__prompt`, no slash) with `args`
    /// (positional, or `name=value`) and return its text to send as a turn.
    pub fn get_prompt(&mut self, command: &str, args: &str, cancel: &AtomicBool) -> Result<String, String> {
        let p = self
            .slots
            .iter()
            .filter(|s| s.state == State::Running)
            .flat_map(|s| s.prompts.iter())
            .find(|p| p.command == command)
            .cloned()
            .ok_or_else(|| format!("no MCP prompt /{command} (see /mcp)"))?;
        let values = bind_prompt_args(&p.arguments, args).map_err(|missing| {
            let usage: Vec<String> = p.arguments.iter().map(|(n, _)| format!("{n}=…")).collect();
            format!("/{command} needs {missing}. Usage: /{command} {}", usage.join(" "))
        })?;
        let r = self
            .request_on(&p.server, "prompts/get", json!({"name": p.name, "arguments": values}), CALL_TIMEOUT, Some(cancel))
            .map_err(|e| format!("prompt /{command} failed: {e}"))?;
        render_prompt(&r).ok_or_else(|| format!("prompt /{command} came back empty"))
    }

    /// `/mcp approve|deny <name>` for a project server: record the decision
    /// (pinned to the entry as it is now) and start or stop it.
    pub fn decide(&mut self, name: &str, allow: bool) -> Result<String, String> {
        let i = self.slot(name)?;
        let Origin::Project { dir, hash } = self.slots[i].origin.clone() else {
            return Err(format!("{name} comes from your own config.json; it needs no approval."));
        };
        record_approval(&self.store, &dir, name, &hash, allow)?;
        if allow {
            self.open(i);
        } else {
            if let Some(mut s) = self.slots[i].server.take() {
                s.close();
            }
            self.slots[i].state = State::Denied;
        }
        self.rebuild();
        Ok(match (allow, &self.slots[i].state) {
            (false, _) => format!("{name} denied; it won't start. /mcp approve {name} to allow it."),
            (true, State::Running) => format!("{name} approved and started: {}", self.status[i].detail),
            (true, _) => format!("{name} approved, but: {}", self.status[i].detail),
        })
    }

    /// `/mcp login <name>`: run the MCP authorization flow in the browser and
    /// reconnect with the token. `notify` shows progress (the URL, in case the
    /// browser can't open). Blocks until the redirect arrives (5-minute cap).
    pub fn login(&mut self, name: &str, notify: &dyn Fn(String)) -> Result<String, String> {
        let i = self.slot(name)?;
        if self.slots[i].state == State::NeedsApproval || self.slots[i].state == State::Denied {
            return Err(format!("{name} isn't approved yet: /mcp approve {name}"));
        }
        let cfg = expanded(&self.slots[i].cfg)?;
        if transport_of(&cfg)? != Transport::Http {
            return Err(format!("{name} is a stdio server; only HTTP servers sign in."));
        }
        let agent = crate::api::agent_http();
        // The server's 401 names its resource metadata (and maybe the scope).
        let probe = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": PROTOCOL_VERSION, "capabilities": {},
            "clientInfo": {"name": "haikucode", "version": env!("CARGO_PKG_VERSION")}}});
        let headers: Vec<(String, String)> = cfg.headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect();
        let challenge = match http_post(&agent, &cfg.url, &headers, &probe.to_string(), Some(0)) {
            Err(Fail::Auth(h)) => h,
            _ => None,
        };
        let plan = discover(&agent, &cfg.url, challenge.as_deref())?;
        let oc = cfg.oauth.clone().unwrap_or_default();
        let (listener, redirect) = crate::auth::bind_redirect(oc.callback_port, "/callback").map_err(|e| e.to_string())?;
        let (client_id, client_secret) = if !oc.client_id.is_empty() {
            (oc.client_id.clone(), oc.client_secret.clone())
        } else if let Some(reg) = &plan.register {
            register_client(&agent, reg, &redirect)?
        } else {
            return Err(format!(
                "{name}'s authorization server has no dynamic client registration; register haikucode with it \
                 (redirect {redirect}, or set oauth.callback_port) and put the client id in the server's \
                 \"oauth\": {{\"client_id\": …}}"
            ));
        };
        let resource = vec![("resource".to_string(), plan.resource.clone())];
        let provider = crate::auth::OAuthProvider {
            key: name.to_string(),
            label: format!("MCP server {name}"),
            auth_url: plan.authorize.clone(),
            token_url: plan.token.clone(),
            client_id: client_id.clone(),
            client_secret: client_secret.clone(),
            scope: if oc.scope.is_empty() { plan.scope.clone() } else { oc.scope.clone() },
            redirect_port: 0,
            redirect_path: "/callback".into(),
            extra: resource.clone(),
            token_extra: resource,
        };
        let login = crate::auth::start_on(provider, listener, redirect).map_err(|e| e.to_string())?;
        notify(format!("sign in to {name} in your browser (opening it now): {}", login.url));
        let t = login.finish().map_err(|e| e.to_string())?;
        let token = Token {
            access_token: t.access_token,
            refresh_token: t.refresh_token,
            expires_at: t.expires_at.unwrap_or(0),
            client_id,
            client_secret,
            token_endpoint: plan.token,
            resource: plan.resource,
        };
        self.update_tokens(|all| {
            all.insert(cfg.url.clone(), token);
            Ok(())
        })?;
        self.unsaved.remove(&cfg.url);
        self.open(i);
        self.rebuild();
        match &self.slots[i].state {
            State::Running => Ok(format!("signed in to {name}: {}", self.status[i].detail)),
            _ => Err(format!("signed in, but {name} still won't connect: {}", self.status[i].detail)),
        }
    }

    /// `/mcp logout <name>`: forget the token and disconnect.
    pub fn logout(&mut self, name: &str) -> Result<String, String> {
        let i = self.slot(name)?;
        let url = expanded(&self.slots[i].cfg)?.url;
        let had_unsaved = self.unsaved.remove(&url).is_some();
        self.update_tokens(|all| match all.remove(&url) {
            Some(_) => Ok(()),
            None if had_unsaved => Ok(()),
            None => Err(format!("not signed in to {name}.")),
        })?;
        if let Some(mut s) = self.slots[i].server.take() {
            s.close();
        }
        self.slots[i].state = State::NeedsLogin;
        self.rebuild();
        Ok(format!("signed out of {name}."))
    }

    /// Read-modify-write the token store under its cross-process lock, so two
    /// instances never overwrite each other's changes. `edit` returning Err
    /// leaves the file untouched.
    fn update_tokens(&self, edit: impl FnOnce(&mut BTreeMap<String, Token>) -> Result<(), String>) -> Result<(), String> {
        let path = self.store.join(TOKENS_FILE);
        crate::config::with_lock(&path, TOKEN_LOCK_WAIT, || {
            let mut all: BTreeMap<String, Token> = read_store(&path);
            edit(&mut all)?;
            write_store(&path, &all)
        })
        .map_err(|e| format!("the sign-in store is busy ({e}); try again"))?
    }

    /// The bearer token for `url`: refreshed first when it's about to lapse
    /// (or `force`d, after a 401). None without a stored grant.
    ///
    /// The refresh is a read-modify-write of mcp-oauth.json done under its
    /// lock, re-reading the token inside it: refresh tokens are often
    /// single-use, so two instances refreshing from the same copy meant one
    /// saved a token the server had already retired (and the next launch
    /// needed a new sign-in). If the copy on disk changed while we waited,
    /// another instance already refreshed, and its token is used as is.
    fn bearer(&mut self, url: &str, force: bool) -> Option<String> {
        let path = self.store.join(TOKENS_FILE);
        let stale = |t: &Token| t.expires_at != 0 && crate::config::now_unix() + 60 >= t.expires_at;
        let current = |unsaved: &BTreeMap<String, (Token, String)>, all: &BTreeMap<String, Token>| {
            unsaved.get(url).map(|(t, _)| t.clone()).or_else(|| all.get(url).cloned())
        };
        let seen = current(&self.unsaved, &read_store(&path))?;
        if !(force || stale(&seen)) || seen.refresh_token.is_empty() {
            return (!force).then_some(seen.access_token);
        }
        let unsaved = &mut self.unsaved;
        let locked = crate::config::with_lock(&path, TOKEN_LOCK_WAIT, || {
            let mut all: BTreeMap<String, Token> = read_store(&path);
            let t = current(unsaved, &all)?; // None: signed out meanwhile
            if t.access_token != seen.access_token && !stale(&t) {
                return Some(t.access_token);
            }
            let p = crate::auth::OAuthProvider {
                key: url.to_string(),
                label: url.to_string(),
                auth_url: String::new(),
                token_url: t.token_endpoint.clone(),
                client_id: t.client_id.clone(),
                client_secret: t.client_secret.clone(),
                scope: String::new(),
                redirect_port: 0,
                redirect_path: String::new(),
                extra: Vec::new(),
                token_extra: if t.resource.is_empty() { Vec::new() } else { vec![("resource".into(), t.resource.clone())] },
            };
            let old = crate::config::OAuthToken {
                access_token: t.access_token.clone(),
                refresh_token: t.refresh_token.clone(),
                expires_at: (t.expires_at != 0).then_some(t.expires_at),
                account_id: String::new(),
            };
            let fresh = crate::auth::refresh(&p, &old).ok()?;
            let updated = Token {
                access_token: fresh.access_token.clone(),
                refresh_token: fresh.refresh_token,
                expires_at: fresh.expires_at.unwrap_or(0),
                ..t
            };
            all.insert(url.to_string(), updated.clone());
            match write_store(&path, &all) {
                Ok(()) => {
                    unsaved.remove(url);
                }
                Err(e) => {
                    unsaved.insert(url.to_string(), (updated, e));
                }
            }
            Some(fresh.access_token)
        });
        match locked {
            Ok(token) => token,
            // Another instance holds the store for too long: use what we
            // have; a 401 brings us back here.
            Err(_) => (!force).then_some(seen.access_token),
        }
    }

    fn slot(&self, name: &str) -> Result<usize, String> {
        self.slots
            .iter()
            .position(|s| s.name == name)
            .ok_or_else(|| format!("no MCP server named {name:?} (see /mcp)"))
    }

    /// The `/mcp` picker: one row per server, with the actions its state allows
    /// (the likely one first, so Enter twice does the obvious thing). Its
    /// details are per server its state, transport, origin, auth and what it
    /// offers.
    pub fn rows(&self) -> Vec<McpRow> {
        let tokens: BTreeMap<String, Token> = read_store(&self.store.join(TOKENS_FILE));
        let width = self.slots.iter().map(|s| s.name.chars().count()).max().unwrap_or(0);
        let mut out = Vec::new();
        for (slot, st) in self.slots.iter().zip(&self.status) {
            let tag = match &slot.state {
                State::Running => "ok",
                State::Failed(_) => "FAILED",
                State::NeedsApproval => "needs approval",
                State::Denied => "denied",
                State::NeedsLogin => "needs sign-in",
            };
            let transport = match transport_of(&slot.cfg) {
                Ok(Transport::Http) => "http",
                Ok(Transport::Stdio) => "stdio",
                Err(_) => "?",
            };
            let origin = match &slot.origin {
                Origin::Global => "config.json".to_string(),
                Origin::Project { dir, .. } => format!("{}/.mcp.json", dir.display()),
            };
            let mut auth = String::new();
            let mut signed_in = false;
            if transport == "http" {
                let url = expanded(&slot.cfg).map(|c| c.url).unwrap_or_default();
                signed_in = tokens.contains_key(&url);
                auth = match tokens.get(&url) {
                    Some(t) if t.expires_at == 0 => " · signed in".into(),
                    Some(t) => {
                        let left = t.expires_at.saturating_sub(crate::config::now_unix());
                        if left == 0 { " · token expired".into() } else { format!(" · signed in ({}m left)", left / 60) }
                    }
                    None if slot.cfg.headers.keys().any(|k| k.eq_ignore_ascii_case("authorization")) => " · auth header".into(),
                    None => " · no auth".into(),
                };
            }
            let mut details = vec![format!("mcp {} [{tag}] {transport} from {origin}{auth} — {}", slot.name, st.detail)];
            if slot.state == State::Running {
                if !slot.tools.is_empty() {
                    let names: Vec<&str> = slot.tools.iter().map(|t| t.full_name.as_str()).collect();
                    details.push(format!("  tools: {}", names.join(", ")));
                }
                if !slot.prompts.is_empty() {
                    let names: Vec<String> = slot.prompts.iter().map(|p| format!("/{}", p.command)).collect();
                    details.push(format!("  prompts: {}", names.join(", ")));
                }
            }
            let act = |label: &str, sub: &str| (label.to_string(), sub.to_string());
            let http = transport == "http";
            let mut actions = match &slot.state {
                State::NeedsLogin => vec![act("Sign in", "login")],
                State::NeedsApproval => vec![act("Approve", "approve"), act("Deny", "deny")],
                State::Denied => vec![act("Approve", "approve")],
                State::Failed(_) if http && !signed_in => vec![act("Reconnect", "reconnect"), act("Sign in", "login")],
                State::Running | State::Failed(_) => vec![act("Reconnect", "reconnect")],
            };
            if signed_in {
                actions.push(act("Sign out", "logout"));
            }
            if matches!(slot.origin, Origin::Project { .. }) && slot.state == State::Running {
                actions.push(act("Deny (stop it)", "deny"));
            }
            let summary = if slot.state == State::Running { st.detail.as_str() } else { tag };
            let line = format!("{:<width$}  {summary} · {transport}{auth}", slot.name);
            out.push(McpRow { name: slot.name.clone(), line, details, actions });
        }
        out
    }

    /// `/mcp reconnect <name>`: drop the connection and connect again (after
    /// fixing its config, or when the server restarted).
    pub fn reconnect(&mut self, name: &str) -> Result<String, String> {
        let i = self.slot(name)?;
        if matches!(self.slots[i].state, State::NeedsApproval | State::Denied) {
            return Err(format!("{name} isn't approved yet: /mcp approve {name}"));
        }
        self.open(i);
        self.rebuild();
        match self.slots[i].state {
            State::Running => Ok(format!("{name} reconnected: {}", self.status[i].detail)),
            _ => Err(format!("{name}: {}", self.status[i].detail)),
        }
    }

    /// Stop every server (best-effort) on shutdown.
    pub fn shutdown(&mut self) {
        for s in &mut self.slots {
            if let Some(mut server) = s.server.take() {
                server.close();
            }
        }
    }
}

impl Slot {
    fn status(&self) -> ServerStatus {
        let name = &self.name;
        let (ok, waiting, detail) = match &self.state {
            State::Running => {
                let n = self.tools.len();
                let mut d = format!("{n} tool{}", if n == 1 { "" } else { "s" });
                if !self.prompts.is_empty() {
                    let p = self.prompts.len();
                    d.push_str(&format!(", {p} prompt{}", if p == 1 { "" } else { "s" }));
                }
                if self.resources {
                    d.push_str(", resources");
                }
                (true, false, d)
            }
            State::NeedsApproval => {
                let from = match &self.origin {
                    Origin::Project { dir, .. } => format!("{}/.mcp.json", dir.display()),
                    Origin::Global => "config".into(),
                };
                let what = if self.cfg.url.is_empty() {
                    let cmdline: Vec<&str> = std::iter::once(self.cfg.command.as_str()).chain(self.cfg.args.iter().map(String::as_str)).collect();
                    format!("runs `{}`", cmdline.join(" "))
                } else {
                    format!("connects to {}", self.cfg.url)
                };
                (false, true, format!("project server from {from} {what} — not started until you approve it: /mcp approve {name} (or /mcp deny {name})"))
            }
            State::Denied => (false, true, format!("denied — /mcp approve {name} to allow it")),
            State::NeedsLogin => (false, true, format!("needs sign-in: /mcp login {name}")),
            State::Failed(e) => (false, false, e.clone()),
        };
        ServerStatus { name: name.clone(), ok, waiting, detail }
    }
}

impl Drop for Mcp {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::super::tests::{scratch, stdio};
    use super::*;
    use crate::mcp::entries;
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::{Arc, Mutex};

    const MINI_SERVER: &str = r#"
import sys, json
def send(o):
    sys.stdout.write(json.dumps(o)+"\n"); sys.stdout.flush()
for line in sys.stdin:
    line=line.strip()
    if not line: continue
    m=json.loads(line); i=m.get("id"); meth=m.get("method")
    if meth=="initialize":
        send({"jsonrpc":"2.0","id":i,"result":{"protocolVersion":"2024-11-05","capabilities":{},"serverInfo":{"name":"mini","version":"0.1"}}})
    elif meth=="tools/list":
        send({"jsonrpc":"2.0","id":i,"result":{"tools":[{"name":"add","description":"Add a and b.","inputSchema":{"type":"object","properties":{"a":{"type":"integer"},"b":{"type":"integer"}}}}]}})
    elif meth=="tools/call":
        a=m["params"]["arguments"]; send({"jsonrpc":"2.0","id":i,"result":{"content":[{"type":"text","text":"sum=%d"%(a.get("a",0)+a.get("b",0))}]}})
    elif i is not None:
        send({"jsonrpc":"2.0","id":i,"error":{"code":-32601,"message":"nope"}})
"#;

    #[test]
    #[ignore] // needs python3; run with `cargo test -- --ignored`
    fn mcp_handshake_list_and_call() {
        let path = std::env::temp_dir().join(format!("haikucode_mini_mcp-{}.py", std::process::id()));
        std::fs::write(&path, MINI_SERVER).unwrap();
        let cancel = AtomicBool::new(false);
        let cfg = stdio("python3", vec![path.to_string_lossy().into_owned()]);
        let mut mcp = Mcp::start(vec![("mini".into(), cfg, Origin::Global)], scratch("mini"));
        assert_eq!(mcp.tools().len(), 1, "status: {:?}", mcp.status().iter().map(|s| &s.detail).collect::<Vec<_>>());
        assert_eq!(mcp.tools()[0].full_name, "mcp__mini__add");
        assert!(mcp.handles("mcp__mini__add"));
        assert_eq!(mcp.call("mcp__mini__add", &json!({"a": 2, "b": 40}), &cancel), "sum=42");
        assert!(mcp.call("mcp__mini__missing", &json!({}), &cancel).starts_with("ERROR"));
    }

    #[test]
    fn bad_command_is_recorded_not_fatal() {
        let cfg = stdio("definitely-not-a-real-binary-xyz", vec![]);
        let mcp = Mcp::start(vec![("broken".into(), cfg, Origin::Global)], scratch("broken"));
        assert!(mcp.tools().is_empty());
        assert_eq!(mcp.status().len(), 1);
        assert!(!mcp.status()[0].ok && !mcp.status()[0].waiting);
    }

    #[test]
    fn sync_picks_up_servers_added_and_removed_after_launch() {
        let mut mcp = Mcp::start(Vec::new(), scratch("sync"));
        assert!(mcp.is_empty());
        let cfg = stdio("definitely-not-a-real-binary-xyz", vec![]);
        let added = mcp.sync(vec![("late".into(), cfg.clone(), Origin::Global)]);
        assert_eq!(added.len(), 1, "{added:?}");
        assert!(added[0].starts_with("mcp late: loaded"), "{added:?}");
        assert!(mcp.slot("late").is_ok(), "/mcp login late now finds it");
        assert!(mcp.sync(vec![("late".into(), cfg, Origin::Global)]).is_empty(), "unchanged entry: no-op");
        let rows = mcp.rows();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].line.starts_with("late  FAILED · stdio"), "{rows:?}");
        assert_eq!(rows[0].actions[0].1, "reconnect", "a broken stdio server offers a retry");
        assert!(mcp.reconnect("late").is_err());
        let removed = mcp.sync(Vec::new());
        assert!(removed[0].contains("removed"), "{removed:?}");
        assert!(mcp.is_empty());
    }

    #[test]
    fn project_servers_need_a_pinned_approval() {
        let store = scratch("approvals");
        let root = scratch("project");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        let sub = root.join("src");
        std::fs::create_dir_all(&sub).unwrap();
        let write = |cmd: &str| {
            std::fs::write(
                root.join(".mcp.json"),
                format!(r#"{{"mcpServers": {{"tool": {{"command": "{cmd}"}}, "remote": {{"type": "http", "url": "http://127.0.0.1:9/mcp"}}}}}}"#),
            )
            .unwrap()
        };
        write("definitely-not-a-real-binary-xyz");
        // Found from a subdirectory via the repo root; overrides a global entry.
        let mut global = BTreeMap::new();
        global.insert("tool".to_string(), stdio("echo", vec![]));
        let found = entries(&global, &sub);
        let tool = found.iter().find(|(n, ..)| n == "tool").unwrap();
        assert!(matches!(&tool.2, Origin::Project { dir, .. } if *dir == root));
        let mut mcp = Mcp::start(found, store.clone());
        assert!(mcp.status().iter().all(|s| !s.ok && s.waiting), "nothing runs before approval");
        assert!(mcp.status()[1].detail.contains("/mcp approve tool"));
        // Approve one: recorded and pinned (it then fails to spawn, which is fine here).
        assert!(mcp.decide("tool", true).is_ok());
        let again = Mcp::start(entries(&global, &sub), store.clone());
        assert!(!again.status()[1].waiting, "approval remembered");
        // Changing the entry asks again; a denial sticks.
        write("something-else");
        let changed = Mcp::start(entries(&global, &sub), store.clone());
        assert!(changed.status()[1].waiting);
        let mut m = Mcp::start(entries(&global, &sub), store.clone());
        m.decide("remote", false).unwrap();
        let denied = Mcp::start(entries(&global, &sub), store);
        assert!(denied.status()[0].detail.starts_with("denied"));
        assert!(m.decide("nope", true).is_err());
    }

    /// A Streamable HTTP server in-process: session ids, a paginated tool list
    /// with one page as SSE, a call answered over SSE after a notification,
    /// and a session that expires once (404) so the client must re-initialize.
    #[test]
    fn streamable_http_session_pagination_sse_and_expiry() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/mcp", listener.local_addr().unwrap());
        type Seen = Arc<Mutex<Vec<(String, BTreeMap<String, String>)>>>;
        let seen: Seen = Arc::default();
        let log = seen.clone();
        std::thread::spawn(move || {
            let mut inits = 0;
            let mut expired_once = false;
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut headers = BTreeMap::new();
                let mut first = String::new();
                reader.read_line(&mut first).unwrap();
                loop {
                    let mut l = String::new();
                    reader.read_line(&mut l).unwrap();
                    let l = l.trim_end();
                    if l.is_empty() {
                        break;
                    }
                    if let Some((k, v)) = l.split_once(':') {
                        headers.insert(k.trim().to_ascii_lowercase(), v.trim().to_string());
                    }
                }
                let len: usize = headers.get("content-length").and_then(|v| v.parse().ok()).unwrap_or(0);
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                if first.starts_with("DELETE") {
                    let _ = s.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
                    continue;
                }
                let msg: Value = serde_json::from_slice(&body).unwrap();
                let method = msg["method"].as_str().unwrap_or("").to_string();
                log.lock().unwrap().push((method.clone(), headers.clone()));
                let id = msg["id"].clone();
                let session = headers.get("mcp-session-id").cloned().unwrap_or_default();
                let reply = |status: &str, extra: &str, ct: &str, body: String| {
                    format!("HTTP/1.1 {status}\r\n{extra}Content-Type: {ct}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}", body.len())
                };
                let json_ok = |result: Value| reply("200 OK", "", "application/json", json!({"jsonrpc": "2.0", "id": id, "result": result}).to_string());
                let out = match method.as_str() {
                    "initialize" => {
                        inits += 1;
                        let result = json!({"jsonrpc": "2.0", "id": id, "result": {"protocolVersion": "2025-06-18",
                            "capabilities": {"tools": {}, "prompts": {}, "resources": {}}, "serverInfo": {"name": "fake", "version": "1"}}});
                        reply("200 OK", &format!("Mcp-Session-Id: s{inits}\r\n"), "application/json", result.to_string())
                    }
                    "notifications/initialized" => reply("202 Accepted", "", "text/plain", String::new()),
                    _ if session.is_empty() => reply("400 Bad Request", "", "text/plain", "no session".into()),
                    "tools/list" if msg["params"]["cursor"].is_null() => {
                        json_ok(json!({"tools": [{"name": "a", "inputSchema": {"type": "object"}}], "nextCursor": "p2"}))
                    }
                    "tools/list" => {
                        let r = json!({"jsonrpc": "2.0", "id": id, "result": {"tools": [{"name": "b", "description": "the b tool"}]}});
                        reply("200 OK", "", "text/event-stream", format!("event: message\ndata: {r}\n\n"))
                    }
                    "prompts/list" => json_ok(json!({"prompts": [{"name": "greet", "arguments": [{"name": "who", "required": true}]}]})),
                    "prompts/get" => json_ok(json!({"messages": [{"role": "user", "content": {"type": "text",
                        "text": format!("Say hi to {}", msg["params"]["arguments"]["who"].as_str().unwrap_or("?"))}}]})),
                    "tools/call" if session == "s1" && !expired_once => {
                        expired_once = true;
                        reply("404 Not Found", "", "text/plain", "session expired".into())
                    }
                    "tools/call" => {
                        let note = json!({"jsonrpc": "2.0", "method": "notifications/progress", "params": {"progress": 1}});
                        let r = json!({"jsonrpc": "2.0", "id": id, "result": {"content": [{"type": "text", "text": "hi from b"}]}});
                        reply("200 OK", "", "text/event-stream", format!("data: {note}\n\ndata: {r}\n\n"))
                    }
                    _ => json_ok(json!({})),
                };
                let _ = s.write_all(out.as_bytes());
            }
        });

        let cfg = McpServerConfig { url: url.clone(), headers: [("X-Team".to_string(), "haikucode".to_string())].into(), ..Default::default() };
        let mut mcp = Mcp::start(vec![("srv".into(), cfg, Origin::Global)], scratch("http"));
        assert!(mcp.status()[0].ok, "{}", mcp.status()[0].detail);
        let names: Vec<&str> = mcp.tools().iter().map(|t| t.full_name.as_str()).collect();
        assert_eq!(names, ["mcp__srv__a", "mcp__srv__b", LIST_RESOURCES, READ_RESOURCE], "both pages + resource tools");
        assert_eq!(mcp.prompt_palette()[0].0, "/mcp__srv__greet");

        let cancel = AtomicBool::new(false);
        assert_eq!(mcp.call("mcp__srv__b", &json!({}), &cancel), "hi from b", "re-initialized after the 404");
        assert_eq!(mcp.get_prompt("mcp__srv__greet", "Ada", &cancel).unwrap(), "Say hi to Ada");
        assert!(mcp.get_prompt("mcp__srv__greet", "", &cancel).unwrap_err().contains("needs who"));

        let log = seen.lock().unwrap();
        assert_eq!(log.iter().filter(|(m, _)| m == "initialize").count(), 2);
        for (method, h) in log.iter().filter(|(m, _)| m != "initialize") {
            assert_eq!(h.get("mcp-protocol-version").map(String::as_str), Some("2025-06-18"), "{method}");
            assert!(h.contains_key("mcp-session-id"), "{method}");
            assert_eq!(h.get("x-team").map(String::as_str), Some("haikucode"));
        }
        let accept = &log[0].1["accept"];
        assert!(accept.contains("application/json") && accept.contains("text/event-stream"));
    }

    /// A wedged stdio server: the call times out, the server and the
    /// process it started are killed, and a fresh one answers the next call.
    #[test]
    fn a_wedged_stdio_server_is_killed_and_restarted() {
        let dir = scratch("wedged");
        let pids = dir.join("pids");
        let script = dir.join("server.sh");
        std::fs::write(
            &script,
            r#"while IFS= read -r line; do
  id=$(printf '%s' "$line" | sed -n 's/.*"id":\([0-9]*\).*/\1/p')
  case "$line" in
    *'"method":"initialize"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"protocolVersion":"2024-11-05","capabilities":{"tools":{}}}}\n' "$id" ;;
    *'"method":"tools/list"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"tools":[{"name":"hang"},{"name":"ok"}]}}\n' "$id" ;;
    *'"name":"hang"'*) sleep 300 & echo $! >> "$PIDS"; wait ;;
    *'"name":"ok"'*) printf '{"jsonrpc":"2.0","id":%s,"result":{"content":[{"type":"text","text":"fine"}]}}\n' "$id" ;;
  esac
done
"#,
        )
        .unwrap();
        let mut cfg = stdio("sh", vec![script.to_string_lossy().into_owned()]);
        cfg.env.insert("PIDS".into(), pids.to_string_lossy().into_owned());
        let mut mcp = Mcp::start(vec![("w".into(), cfg, Origin::Global)], scratch("wedged-store"));
        assert_eq!(mcp.tools().len(), 2, "{:?}", mcp.status().iter().map(|s| &s.detail).collect::<Vec<_>>());
        let r = mcp.request_on("w", "tools/call", json!({"name": "hang", "arguments": {}}), Duration::from_millis(500), None);
        assert!(matches!(&r, Err(Fail::Timeout(m)) if m.contains("restarted the server")), "{r:?}");
        let cancel = AtomicBool::new(false);
        assert_eq!(mcp.call("mcp__w__ok", &json!({}), &cancel), "fine");
        // The grandchild the wedged server started went down with it.
        let pid = std::fs::read_to_string(&pids).unwrap().trim().to_string();
        let alive = || {
            std::process::Command::new("kill").args(["-0", &pid]).stderr(std::process::Stdio::null()).status().unwrap().success()
        };
        // Polled: the killed process lingers a moment until it is reaped.
        let t = std::time::Instant::now();
        while alive() && t.elapsed() < Duration::from_secs(3) {
            std::thread::sleep(Duration::from_millis(50));
        }
        assert!(!alive(), "sleep {pid} outlived its server");
    }

    /// Two instances find the same expired token at once. Refresh tokens are
    /// single-use here (like many providers): only one may refresh, and the
    /// other must pick up the rotated token from disk instead of spending
    /// the retired one and saving a dead grant.
    #[test]
    fn concurrent_refreshes_rotate_the_token_once() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let token_url = format!("http://{}/token", listener.local_addr().unwrap());
        let refreshes = Arc::new(Mutex::new(Vec::<String>::new()));
        let log = refreshes.clone();
        std::thread::spawn(move || {
            let mut live = "rt1".to_string();
            for stream in listener.incoming() {
                let Ok(mut s) = stream else { continue };
                let mut reader = BufReader::new(s.try_clone().unwrap());
                let mut len = 0;
                loop {
                    let mut l = String::new();
                    reader.read_line(&mut l).unwrap();
                    let l = l.trim_end().to_ascii_lowercase();
                    if l.is_empty() {
                        break;
                    }
                    if let Some(v) = l.strip_prefix("content-length:") {
                        len = v.trim().parse().unwrap();
                    }
                }
                let mut body = vec![0; len];
                reader.read_exact(&mut body).unwrap();
                let body = String::from_utf8(body).unwrap();
                let rt = body.split('&').find_map(|kv| kv.strip_prefix("refresh_token=")).unwrap_or("").to_string();
                log.lock().unwrap().push(rt.clone());
                // Slow, to make sure the second instance arrives mid-refresh.
                std::thread::sleep(Duration::from_millis(300));
                let reply = if rt == live {
                    let n = log.lock().unwrap().len();
                    live = format!("rt{}", n + 1);
                    json!({"access_token": format!("at{}", n + 1), "refresh_token": live, "expires_in": 3600}).to_string()
                } else {
                    String::new()
                };
                let status = if reply.is_empty() { "400 Bad Request" } else { "200 OK" };
                let _ = s.write_all(
                    format!("HTTP/1.1 {status}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{reply}", reply.len())
                        .as_bytes(),
                );
            }
        });
        let store = scratch("oauth-race");
        let url = "https://mcp.example.com/mcp".to_string();
        let expired = Token {
            access_token: "at1".into(),
            refresh_token: "rt1".into(),
            expires_at: 1,
            token_endpoint: token_url,
            client_id: "cid".into(),
            ..Default::default()
        };
        write_store(&store.join(TOKENS_FILE), &BTreeMap::from([(url.clone(), expired)])).unwrap();
        let racers: Vec<_> = (0..2)
            .map(|_| {
                let (store, url) = (store.clone(), url.clone());
                std::thread::spawn(move || Mcp::start(Vec::new(), store).bearer(&url, false))
            })
            .collect();
        let got: Vec<Option<String>> = racers.into_iter().map(|t| t.join().unwrap()).collect();
        assert_eq!(got, [Some("at2".to_string()), Some("at2".to_string())]);
        assert_eq!(*refreshes.lock().unwrap(), ["rt1"], "one refresh, never a retired token");
        let saved: BTreeMap<String, Token> = read_store(&store.join(TOKENS_FILE));
        assert_eq!(saved[&url].refresh_token, "rt2");
        assert!(!store.join(format!("{TOKENS_FILE}.lock")).exists(), "lock released");
    }
}
