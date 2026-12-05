//! Permission rules — Claude Code `permissions.allow` / `permissions.deny`
//! style, plus Codex-like "don't ask again for this prefix" persistence.
//!
//! A rule is `tool` or `tool(pattern)`:
//!
//! ```text
//! bash(git *)          any git command
//! bash(cargo test:*)   `cargo test` and `cargo test …` (Claude Code prefix form)
//! edit_file(src/**)    edits under src/ (glob on the path)
//! write_file           any write
//! mcp__fs__*           every tool of the `fs` MCP server
//! web_fetch(*.github.com)
//! ```
//!
//! Claude Code's capitalised tool names (`Bash`, `Edit`, `Write`, `Read`,
//! `WebFetch(domain:…)`) are accepted as aliases so a `.claude/settings.json`
//! rule can be pasted verbatim.
//!
//! Rules are merged from, lowest to highest priority: `config.json`
//! (`permissions`), `.haikucode/settings.json`, `.haikucode/settings.local.json`.
//! A repo file's `allow` rules count only once the user has trusted it
//! (`/trust`, see trust.rs); its `deny` rules always do.
//! `deny` always wins over `allow` and is enforced even in YOLO mode; a
//! matching `allow` skips the approval prompt in ask mode. Compound bash
//! commands (`a && b | c`) are allowed only when every segment is allowed and
//! denied when any segment is denied.

use serde_json::Value;
use std::path::{Path, PathBuf};

#[derive(Clone, Debug, PartialEq)]
pub struct Rule {
    pub tool: String,
    pub pattern: Option<String>,
}

impl Rule {
    /// Parse `tool` / `tool(pattern)`; returns None for an empty string.
    pub fn parse(s: &str) -> Option<Rule> {
        let s = s.trim();
        if s.is_empty() {
            return None;
        }
        let (tool, pattern) = match s.find('(') {
            Some(i) if s.ends_with(')') => (&s[..i], Some(s[i + 1..s.len() - 1].to_string())),
            _ => (s, None),
        };
        let tool = canonical_tool(tool.trim());
        // Claude Code: `WebFetch(domain:example.com)`.
        let pattern = pattern.map(|p| {
            let p = p.trim();
            p.strip_prefix("domain:")
                .map(|d| format!("*{d}*"))
                .unwrap_or_else(|| p.to_string())
        });
        Some(Rule {
            tool,
            pattern: pattern.filter(|p| !p.is_empty()),
        })
    }

    pub fn render(&self) -> String {
        match &self.pattern {
            Some(p) => format!("{}({p})", self.tool),
            None => self.tool.clone(),
        }
    }

    fn matches(&self, tool: &str, target: &str, env: &PathEnv) -> bool {
        if !wild_match(&self.tool, tool) {
            return false;
        }
        let Some(p) = &self.pattern else { return true };
        if is_command_tool(tool) {
            bash_pattern_matches(p, target)
        } else if is_path_tool(tool) {
            path_matches(p, target, env)
        } else {
            wild_match(p, target)
        }
    }
}

/// Map Claude Code / friendly names onto haikucode's tool names (the aliases
/// live in the tool table, `tools::spec::TOOLS`).
pub fn canonical_tool(t: &str) -> String {
    crate::tools::spec::canonical(t).map_or_else(|| t.to_string(), str::to_string)
}

fn is_path_tool(tool: &str) -> bool {
    crate::tools::spec::find(tool).is_some_and(|t| t.path_tool())
}

/// Tools whose target is a shell command: split into segments, matched by
/// prefix, never auto-allowed past a subshell.
fn is_command_tool(tool: &str) -> bool {
    use crate::tools::spec::{find, Target};
    find(tool).is_some_and(|t| matches!(t.target, Target::Command(_)))
}

/// Shell-style wildcard match: `*` any run, `?` one char. Case-sensitive.
pub fn wild_match(pattern: &str, text: &str) -> bool {
    let p: Vec<char> = pattern.chars().collect();
    let t: Vec<char> = text.chars().collect();
    let (mut pi, mut ti) = (0usize, 0usize);
    let (mut star, mut mark) = (None::<usize>, 0usize);
    while ti < t.len() {
        if pi < p.len() && (p[pi] == '?' || p[pi] == t[ti]) {
            pi += 1;
            ti += 1;
        } else if pi < p.len() && p[pi] == '*' {
            star = Some(pi);
            mark = ti;
            pi += 1;
        } else if let Some(s) = star {
            pi = s + 1;
            mark += 1;
            ti = mark;
        } else {
            return false;
        }
    }
    while pi < p.len() && p[pi] == '*' {
        pi += 1;
    }
    pi == p.len()
}

/// `cargo test:*` → `cargo test` alone or followed by whitespace; otherwise a
/// plain wildcard match on the whole command. A pattern with no wildcard is
/// treated as a prefix so `bash(git status)` also covers `git status -s`.
fn bash_pattern_matches(pattern: &str, cmd: &str) -> bool {
    let cmd = cmd.trim();
    if let Some(prefix) = pattern.strip_suffix(":*") {
        let prefix = prefix.trim_end();
        return cmd == prefix
            || cmd
                .strip_prefix(prefix)
                .map(|rest| rest.starts_with(char::is_whitespace))
                .unwrap_or(false);
    }
    if !pattern.contains(['*', '?']) {
        return cmd == pattern
            || cmd
                .strip_prefix(pattern)
                .map(|rest| rest.starts_with(char::is_whitespace))
                .unwrap_or(false);
    }
    wild_match(pattern, cmd)
}

/// The process state a path rule depends on, read once at the boundary
/// (`PathEnv::current`) so matching itself is pure and testable against any
/// working directory and home.
#[derive(Clone, Debug)]
pub struct PathEnv {
    pub cwd: PathBuf,
    pub home: Option<PathBuf>,
}

impl PathEnv {
    pub fn current() -> PathEnv {
        PathEnv {
            cwd: std::env::current_dir().unwrap_or_else(|_| ".".into()),
            home: std::env::var_os("HOME").map(PathBuf::from),
        }
    }

    /// `path` as the tools will resolve it: `~` from `home`, `.`/`..`
    /// collapsed lexically.
    fn expand(&self, path: &str) -> PathBuf {
        let tilde = path == "~" || path.starts_with("~/");
        match (&self.home, tilde) {
            (Some(home), true) => crate::tools::expand(&home.join(path[1..].trim_start_matches('/')).to_string_lossy()),
            // Without a home, keep `~` literal; `./` keeps tools::expand from
            // reading HOME itself.
            (None, true) => crate::tools::expand(&format!("./{path}")),
            (_, false) => crate::tools::expand(path),
        }
    }
}

/// Glob a path pattern against the raw path, its `./`-stripped form, and its
/// cwd-relative form, so `src/**` matches whichever spelling the model used.
fn path_matches(pattern: &str, path: &str, env: &PathEnv) -> bool {
    let pat = match glob::Pattern::new(pattern) {
        Ok(p) => p,
        Err(_) => return wild_match(pattern, path),
    };
    let opts = glob::MatchOptions {
        require_literal_separator: false,
        ..Default::default()
    };
    // Match the path the tool will actually touch, not just the spelling the
    // model used: `src/../src/secrets/k`, `./src/./secrets/k` and `~/…` all
    // collapse to the same file, and a deny rule must catch every spelling.
    let normalized = env.expand(path);
    let mut candidates = vec![path.to_string(), normalized.to_string_lossy().into_owned()];
    if let Some(s) = path.strip_prefix("./") {
        candidates.push(s.to_string());
    }
    for p in [Path::new(path), normalized.as_path()] {
        if let Ok(rel) = p.strip_prefix(&env.cwd) {
            candidates.push(rel.to_string_lossy().into_owned());
        }
    }
    candidates.iter().any(|c| pat.matches_with(c, opts))
}

/// True when the command contains a construct that runs *another* command
/// hidden inside an argument — `$(…)`, backticks, `<(…)`/`>(…)`, or an
/// `eval`/`sh -c`-style word — outside quotes. Such commands can never be
/// auto-allowed by a prefix rule: `ls $(rm -rf ~)` is not an `ls`.
pub fn has_subshell(cmd: &str) -> bool {
    let chars: Vec<char> = cmd.chars().collect();
    let mut quote: Option<char> = None;
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match quote {
            // Inside double quotes $(…) and backticks still expand.
            Some('"') if c == '"' => quote = None,
            Some('"') if c == '$' && chars.get(i + 1) == Some(&'(') => return true,
            Some('"') if c == '`' => return true,
            Some('\'') if c == '\'' => quote = None,
            Some(_) => {}
            None => match c {
                '\'' | '"' => quote = Some(c),
                '\\' => i += 1,
                '`' => return true,
                '$' | '<' | '>' if chars.get(i + 1) == Some(&'(') => return true,
                _ => {}
            },
        }
        i += 1;
    }
    bash_segments(cmd).iter().any(|seg| {
        let first = seg.split_whitespace().next().unwrap_or("");
        let first = first.rsplit('/').next().unwrap_or(first);
        matches!(first, "eval" | "exec" | "sh" | "bash" | "zsh" | "dash" | "fish" | "ksh" | "xargs" | "env" | "nohup" | "time" | "command" | "sudo" | "doas")
    })
}

/// Split a shell command on `&&`, `||`, `;`, `|`, `&` and newlines so every
/// segment can be checked. Quotes are respected so `echo "a && b"` stays one
/// segment. Segments are trimmed; empty ones are dropped.
pub fn bash_segments(cmd: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let chars: Vec<char> = cmd.chars().collect();
    let mut i = 0;
    while i < chars.len() {
        let c = chars[i];
        match quote {
            Some(q) => {
                cur.push(c);
                if c == q {
                    quote = None;
                } else if c == '\\' && i + 1 < chars.len() {
                    i += 1;
                    cur.push(chars[i]);
                }
            }
            None => match c {
                '\'' | '"' => {
                    quote = Some(c);
                    cur.push(c);
                }
                '\\' if i + 1 < chars.len() => {
                    cur.push(c);
                    i += 1;
                    cur.push(chars[i]);
                }
                '&' | '|' if i + 1 < chars.len() && chars[i + 1] == c => {
                    out.push(std::mem::take(&mut cur));
                    i += 1;
                }
                // `2>&1` / `>&2` are redirections, not a background `&`.
                '&' if i > 0 && chars[i - 1] == '>' => cur.push(c),
                ';' | '|' | '&' | '\n' => out.push(std::mem::take(&mut cur)),
                _ => cur.push(c),
            },
        }
        i += 1;
    }
    out.push(cur);
    out.into_iter()
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .collect()
}

#[derive(Clone, Debug, PartialEq)]
pub enum Decision {
    /// A deny rule matched (the rule is named so the model/user can see why).
    Deny(String),
    /// An allow rule matched — skip the prompt.
    Allow(String),
    /// No rule: fall through to the permission mode.
    Ask,
}

#[derive(Clone, Debug, Default)]
pub struct Policy {
    pub allow: Vec<Rule>,
    pub deny: Vec<Rule>,
}

impl Policy {
    /// Merge rules from every settings layer (see module docs), as screened
    /// by `settings_layers`: an untrusted repo's allow rules aren't there.
    pub fn load() -> Policy {
        let mut p = Policy::default();
        for (_, v) in crate::config::settings_layers() {
            p.absorb(&v);
        }
        p
    }

    /// Read `permissions.allow` / `permissions.deny` (Claude Code shape) or
    /// top-level `allow` / `deny` arrays out of one settings document.
    pub fn absorb(&mut self, v: &Value) {
        let perms = v.get("permissions").unwrap_or(v);
        for (key, dst) in [("allow", &mut self.allow), ("deny", &mut self.deny)] {
            if let Some(arr) = perms.get(key).and_then(|a| a.as_array()) {
                for r in arr
                    .iter()
                    .filter_map(|x| x.as_str())
                    .filter_map(Rule::parse)
                {
                    if !dst.contains(&r) {
                        dst.push(r);
                    }
                }
            }
        }
    }

    pub fn is_empty(&self) -> bool {
        self.allow.is_empty() && self.deny.is_empty()
    }

    /// Decide for one tool call. `targets` are the things the rule pattern is
    /// matched against — one command / path / URL per entry (multi_edit passes
    /// every path). With no target only tool-level rules apply. Path rules
    /// resolve `~` and relative spellings against `env`.
    pub fn check(&self, tool: &str, targets: &[&str], env: &PathEnv) -> Decision {
        let targets: Vec<String> = if targets.is_empty() {
            vec![String::new()]
        } else if is_command_tool(tool) {
            targets.iter().flat_map(|t| bash_segments(t)).collect()
        } else {
            targets.iter().map(|s| s.to_string()).collect()
        };
        let targets: Vec<String> = if targets.is_empty() {
            vec![String::new()]
        } else {
            targets
        };
        for t in &targets {
            if let Some(r) = self.deny.iter().find(|r| r.matches(tool, t, env)) {
                return Decision::Deny(r.render());
            }
        }
        // A hidden inner command defeats prefix matching — never auto-allow.
        if is_command_tool(tool) && targets.iter().any(|t| has_subshell(t)) {
            return Decision::Ask;
        }
        let mut hit: Option<&Rule> = None;
        for t in &targets {
            match self.allow.iter().find(|r| r.matches(tool, t, env)) {
                Some(r) => hit = Some(r),
                None => return Decision::Ask,
            }
        }
        match hit {
            Some(r) => Decision::Allow(r.render()),
            None => Decision::Ask,
        }
    }

    /// Human-readable listing for `/permissions`.
    pub fn describe(&self) -> Vec<String> {
        let mut out = Vec::new();
        if self.is_empty() {
            out.push(
                "no permission rules (add with /permissions allow <rule> or deny <rule>).".into(),
            );
            return out;
        }
        if !self.allow.is_empty() {
            out.push("allow:".into());
            out.extend(self.allow.iter().map(|r| format!("  {}", r.render())));
        }
        if !self.deny.is_empty() {
            out.push("deny:".into());
            out.extend(self.deny.iter().map(|r| format!("  {}", r.render())));
        }
        out
    }
}

/// Suggest the rule to offer as "don't ask again" for a call about to be
/// approved. Bash gets a sub-command prefix (`cargo test:*`, `git status:*`,
/// or a bare `ls:*`); file tools get their top-level directory (`src/**`) or
/// the file itself; anything else gets the bare tool name.
pub fn suggest_rule(tool: &str, target: &str) -> String {
    match tool {
        _ if is_command_tool(tool) => {
            let segs = bash_segments(target);
            let first = segs.first().map(String::as_str).unwrap_or(target);
            let words: Vec<&str> = first.split_whitespace().collect();
            let prefix = match words.as_slice() {
                [] => return "bash".into(),
                [a, b, ..] if has_subcommands(a) && !b.starts_with('-') => format!("{a} {b}"),
                [a, ..] => a.to_string(),
            };
            format!("{tool}({prefix}:*)")
        }
        _ if is_path_tool(tool) => {
            let p = target.trim_start_matches("./");
            match p.split_once('/') {
                Some((top, _)) if !top.is_empty() && !p.starts_with('/') => {
                    format!("{tool}({top}/**)")
                }
                _ => format!("{tool}({p})"),
            }
        }
        _ => tool.to_string(),
    }
}

fn has_subcommands(cmd: &str) -> bool {
    matches!(
        cmd,
        "git"
            | "cargo"
            | "npm"
            | "pnpm"
            | "yarn"
            | "bun"
            | "make"
            | "docker"
            | "kubectl"
            | "gh"
            | "go"
            | "pip"
            | "pip3"
            | "python"
            | "python3"
            | "uv"
            | "poetry"
            | "systemctl"
            | "apt"
            | "apt-get"
            | "brew"
            | "rustup"
            | "flutter"
            | "dart"
            | "mix"
            | "gradle"
    )
}

/// Where a "don't ask again" rule is persisted: the project's
/// `.haikucode/settings.local.json` when the working directory already has a
/// `.haikucode/` folder or is in a git repo, else the user's config.json.
pub fn persist_target_for(cwd: &Path, has_dot_dir: bool, in_repo: bool, user_cfg: PathBuf) -> PathBuf {
    if has_dot_dir || in_repo {
        cwd.join(".haikucode").join("settings.local.json")
    } else {
        user_cfg
    }
}

/// `persist_target_for` with the facts probed from the filesystem (git only
/// when the folder isn't there).
pub fn persist_target() -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
    let has_dot_dir = cwd.join(".haikucode").is_dir();
    let in_repo = !has_dot_dir && crate::tools::in_git_repo(&cwd);
    persist_target_for(&cwd, has_dot_dir, in_repo, crate::config::config_path())
}

/// `doc` with `rule` appended to `permissions.<kind>` (once), every other key
/// untouched. Err when `doc` isn't a JSON object.
pub fn with_rule(mut doc: Value, kind: &str, rule: &str) -> Result<Value, String> {
    let obj = doc.as_object_mut().ok_or("not a JSON object")?;
    let perms = obj.entry("permissions").or_insert_with(|| Value::Object(Default::default()));
    if !perms.is_object() {
        *perms = Value::Object(Default::default());
    }
    let arr = perms
        .as_object_mut()
        .expect("made an object above")
        .entry(kind)
        .or_insert_with(|| Value::Array(Vec::new()));
    if !arr.is_array() {
        *arr = Value::Array(Vec::new());
    }
    let list = arr.as_array_mut().expect("made an array above");
    if !list.iter().any(|v| v.as_str() == Some(rule)) {
        list.push(Value::String(rule.to_string()));
    }
    Ok(doc)
}

/// Append `rule` to `permissions.<kind>` in the settings file at `path`,
/// creating the file if needed and leaving every other key untouched. A repo
/// file that was trusted stays trusted: the rule is the user's own.
pub fn persist_rule(path: &Path, kind: &str, rule: &str) -> std::io::Result<()> {
    let bad = |why: String| std::io::Error::new(std::io::ErrorKind::InvalidData, format!("{} {why}", path.display()));
    // A file that exists but doesn't parse is the user's problem to fix — not
    // ours to overwrite with a one-rule document (their hooks would be gone).
    let doc: Value = match std::fs::read_to_string(path) {
        Ok(text) => serde_json::from_str(&text).map_err(|e| bad(format!("is not valid JSON: {e}")))?,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Value::Object(Default::default()),
        Err(e) => return Err(e),
    };
    let after = with_rule(doc.clone(), kind, rule).map_err(|e| bad(format!("is {e}")))?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    crate::config::atomic_write(path, serde_json::to_string_pretty(&after)?.as_bytes())?;
    // Pinned from the documents in hand, not a re-read: a change that slips
    // in after this write must not be approved with it.
    crate::trust::carry_approval(path, &doc, &after)
        .map_err(|e| std::io::Error::other(format!("saved, but couldn't keep this repo trusted: {e}")))
}

impl Policy {
    /// The user's "don't ask again for <rule>": save it where
    /// `persist_target` says and allow it from now on in this session.
    /// Returns the file it went to.
    pub fn remember_allow(&mut self, rule: &str) -> Result<PathBuf, String> {
        let path = persist_target();
        persist_rule(&path, "allow", rule).map_err(|e| e.to_string())?;
        if let Some(r) = Rule::parse(rule) {
            if !self.allow.contains(&r) {
                self.allow.push(r);
            }
        }
        Ok(path)
    }
}

/// Remove `rule` from every layer that has it. Returns how many files changed.
/// Works on the files as they are on disk: rewriting the screened view would
/// silently delete a repo's not-yet-trusted hooks.
pub fn remove_rule(rule: &str) -> usize {
    let mut n = 0;
    for (path, mut doc) in crate::config::settings_files() {
        let before = doc.clone();
        let mut changed = false;
        if let Some(perms) = doc.get_mut("permissions").and_then(|p| p.as_object_mut()) {
            for kind in ["allow", "deny"] {
                if let Some(arr) = perms.get_mut(kind).and_then(|a| a.as_array_mut()) {
                    let before = arr.len();
                    arr.retain(|v| v.as_str() != Some(rule));
                    changed |= arr.len() != before;
                }
            }
        }
        if changed {
            if let Ok(s) = serde_json::to_string_pretty(&doc) {
                if crate::config::atomic_write(&path, s.as_bytes()).is_ok() {
                    n += 1;
                    // Fewer rules in a trusted file: still trusted (if this
                    // fails, the next launch just asks again).
                    let _ = crate::trust::carry_approval(&path, &before, &doc);
                }
            }
        }
    }
    n
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A working directory and home that are nobody's real ones, so no test
    /// depends on where it runs.
    fn env() -> PathEnv {
        PathEnv { cwd: PathBuf::from("/work/proj"), home: Some(PathBuf::from("/home/u")) }
    }

    fn policy(allow: &[&str], deny: &[&str]) -> Policy {
        Policy {
            allow: allow.iter().filter_map(|s| Rule::parse(s)).collect(),
            deny: deny.iter().filter_map(|s| Rule::parse(s)).collect(),
        }
    }

    #[test]
    fn parses_tool_and_pattern_forms() {
        assert_eq!(
            Rule::parse("bash"),
            Some(Rule {
                tool: "bash".into(),
                pattern: None
            })
        );
        assert_eq!(
            Rule::parse("Bash(git *)"),
            Some(Rule {
                tool: "bash".into(),
                pattern: Some("git *".into())
            })
        );
        assert_eq!(Rule::parse("Edit(src/**)").unwrap().tool, "edit_file");
        assert_eq!(
            Rule::parse("WebFetch(domain:github.com)")
                .unwrap()
                .pattern
                .as_deref(),
            Some("*github.com*")
        );
        assert_eq!(Rule::parse("   "), None);
    }

    #[test]
    fn bash_prefix_rules_cover_subcommands_but_not_lookalikes() {
        let p = policy(&["bash(cargo test:*)", "bash(git status)"], &[]);
        assert!(matches!(
            p.check("bash", &["cargo test"], &env()),
            Decision::Allow(_)
        ));
        assert!(matches!(
            p.check("bash", &["cargo test --release"], &env()),
            Decision::Allow(_)
        ));
        assert_eq!(p.check("bash", &["cargo testx"], &env()), Decision::Ask);
        assert!(matches!(
            p.check("bash", &["git status -s"], &env()),
            Decision::Allow(_)
        ));
        assert_eq!(p.check("bash", &["git stash"], &env()), Decision::Ask);
    }

    #[test]
    fn compound_commands_need_every_segment_allowed_and_any_denied_segment_denies() {
        let p = policy(&["bash(git *)", "bash(ls:*)"], &["bash(rm *)"]);
        assert!(matches!(
            p.check("bash", &["git status && ls -la"], &env()),
            Decision::Allow(_)
        ));
        assert_eq!(
            p.check("bash", &["git status && cargo build"], &env()),
            Decision::Ask
        );
        assert!(matches!(
            p.check("bash", &["ls; rm -rf /"], &env()),
            Decision::Deny(_)
        ));
        // Quoted operators don't split.
        assert!(matches!(
            p.check("bash", &["git commit -m \"a && b\""], &env()),
            Decision::Allow(_)
        ));
    }

    #[test]
    fn background_ampersand_and_subshells_cannot_ride_an_allow_rule() {
        let p = policy(&["bash(ls:*)", "bash(echo:*)"], &["bash(rm *)"]);
        // `&` is a separator like `&&`: the second segment is checked on its own.
        assert!(matches!(p.check("bash", &["ls & rm -rf ~"], &env()), Decision::Deny(_)));
        assert_eq!(p.check("bash", &["ls & cargo build"], &env()), Decision::Ask);
        // Redirections are not separators.
        assert!(matches!(p.check("bash", &["ls 2>&1"], &env()), Decision::Allow(_)));
        // Hidden inner commands never auto-allow, even when the prefix matches.
        for cmd in ["ls $(rm -rf ~)", "echo `whoami`", "echo \"$(cat /etc/passwd)\"", "ls <(id)", "sh -c 'ls'", "sudo ls", "xargs ls"] {
            assert_eq!(p.check("bash", &[cmd], &env()), Decision::Ask, "{cmd}");
        }
        // ...but a literal in single quotes is just text.
        assert!(matches!(p.check("bash", &["echo '$(not run)'"], &env()), Decision::Allow(_)));
        // Deny still wins inside a subshell command.
        assert!(matches!(p.check("bash", &["rm -rf $(pwd)"], &env()), Decision::Deny(_)));
    }

    #[test]
    fn persist_rule_refuses_to_clobber_a_broken_settings_file() {
        let dir = std::env::temp_dir().join(format!("haikucode-policy-broken-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("settings.local.json");
        std::fs::write(&path, "{ not json").unwrap();
        assert!(persist_rule(&path, "allow", "bash(ls:*)").is_err());
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ not json");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn deny_beats_allow_and_path_globs_match_relative_spellings() {
        let p = policy(&["edit_file(src/**)"], &["edit_file(src/secrets/**)"]);
        assert!(matches!(
            p.check("edit_file", &["src/main.rs"], &env()),
            Decision::Allow(_)
        ));
        assert!(matches!(
            p.check("edit_file", &["./src/ui/types.rs"], &env()),
            Decision::Allow(_)
        ));
        assert!(matches!(
            p.check("edit_file", &["src/secrets/key.pem"], &env()),
            Decision::Deny(_)
        ));
        // Every spelling of the same file is caught.
        for spelling in ["src/../src/secrets/key.pem", "./src/./secrets/key.pem", "src//secrets/key.pem"] {
            assert!(matches!(p.check("edit_file", &[spelling], &env()), Decision::Deny(_)), "{spelling}");
        }
        assert!(matches!(p.check("edit_file", &["/work/proj/src/secrets/key.pem"], &env()), Decision::Deny(_)));
        assert_eq!(p.check("edit_file", &["README.md"], &env()), Decision::Ask);
        // multi_edit: every path must be allowed.
        let p = policy(&["multi_edit(src/**)"], &[]);
        assert!(matches!(
            p.check("multi_edit", &["src/a.rs", "src/b.rs"], &env()),
            Decision::Allow(_)
        ));
        assert_eq!(
            p.check("multi_edit", &["src/a.rs", "Cargo.toml"], &env()),
            Decision::Ask
        );
    }

    /// Deny rules hold for every spelling against any working directory and
    /// home: nothing here reads the process's own.
    #[test]
    fn deny_rule_spellings_resolve_against_the_given_cwd_and_home() {
        let p = policy(&[], &["read_file(src/secrets/**)", "write_file(/home/u/.ssh/**)", "edit_file(~/.aws/*)"]);
        let deny = |tool: &str, path: &str, env: &PathEnv| matches!(p.check(tool, &[path], env), Decision::Deny(_));
        let other = PathEnv { cwd: PathBuf::from("/srv/elsewhere"), home: Some(PathBuf::from("/Users/x")) };
        // Relative pattern: absolute spellings under the cwd are caught, and
        // only under *that* cwd.
        assert!(deny("read_file", "/work/proj/src/secrets/k", &env()));
        assert!(deny("read_file", "/work/proj/./src/../src/secrets/k", &env()));
        assert!(!deny("read_file", "/work/proj/src/secrets/k", &other));
        assert!(deny("read_file", "/srv/elsewhere/src/secrets/k", &other));
        // `~` resolves to the given home, not $HOME.
        assert!(deny("write_file", "~/.ssh/id_ed25519", &env()));
        assert!(deny("write_file", "~/../u/.ssh/config", &env()));
        assert!(!deny("write_file", "~/.ssh/id_ed25519", &other));
        // A `~` pattern matches the literal spelling (and its expansion).
        assert!(deny("edit_file", "~/.aws/credentials", &other));
        // No home: `~` stays literal instead of reading the environment.
        let homeless = PathEnv { cwd: PathBuf::from("/w"), home: None };
        assert!(!deny("write_file", "~/.ssh/id_ed25519", &homeless));
        assert!(deny("edit_file", "~/.aws/credentials", &homeless));
    }

    #[test]
    fn with_rule_edits_only_the_permissions_list() {
        let doc = serde_json::json!({"hooks": {"Stop": []}, "permissions": {"deny": ["bash(rm *)"]}});
        let doc = with_rule(doc, "allow", "bash(git:*)").unwrap();
        let doc = with_rule(doc, "allow", "bash(git:*)").unwrap();
        assert_eq!(doc["permissions"]["allow"], serde_json::json!(["bash(git:*)"]), "added once");
        assert_eq!(doc["permissions"]["deny"], serde_json::json!(["bash(rm *)"]));
        assert!(doc["hooks"].is_object());
        // A malformed permissions value is replaced, a non-object document refused.
        let doc = with_rule(serde_json::json!({"permissions": 3}), "deny", "x").unwrap();
        assert_eq!(doc["permissions"]["deny"], serde_json::json!(["x"]));
        assert!(with_rule(serde_json::json!([1]), "allow", "x").is_err());
    }

    #[test]
    fn rules_persist_to_the_project_only_inside_one() {
        let cwd = Path::new("/w/p");
        let user = PathBuf::from("/home/u/config.json");
        let local = PathBuf::from("/w/p/.haikucode/settings.local.json");
        assert_eq!(persist_target_for(cwd, true, false, user.clone()), local);
        assert_eq!(persist_target_for(cwd, false, true, user.clone()), local);
        assert_eq!(persist_target_for(cwd, false, false, user.clone()), user);
    }

    #[test]
    fn tool_level_and_mcp_wildcard_rules() {
        let p = policy(&["read_file", "mcp__fs__*"], &["mcp__fs__delete"]);
        assert!(matches!(
            p.check("read_file", &["anything"], &env()),
            Decision::Allow(_)
        ));
        assert!(matches!(p.check("mcp__fs__read", &[], &env()), Decision::Allow(_)));
        assert!(matches!(p.check("mcp__fs__delete", &[], &env()), Decision::Deny(_)));
        assert_eq!(p.check("mcp__other__x", &[], &env()), Decision::Ask);
    }

    #[test]
    fn suggested_rules_are_sensible() {
        assert_eq!(
            suggest_rule("bash", "cargo test --all"),
            "bash(cargo test:*)"
        );
        assert_eq!(suggest_rule("bash", "git -C . status"), "bash(git:*)");
        assert_eq!(suggest_rule("bash", "ls -la && pwd"), "bash(ls:*)");
        assert_eq!(
            suggest_rule("edit_file", "src/ui/types.rs"),
            "edit_file(src/**)"
        );
        assert_eq!(
            suggest_rule("write_file", "./README.md"),
            "write_file(README.md)"
        );
        assert_eq!(suggest_rule("mcp__fs__write", ""), "mcp__fs__write");
    }

    #[test]
    fn persist_rule_appends_without_clobbering_other_keys() {
        let dir = std::env::temp_dir().join(format!("haikucode-policy-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let path = dir.join("settings.local.json");
        std::fs::write(
            &path,
            r#"{"hooks":{"Stop":[]},"permissions":{"deny":["bash(rm *)"]}}"#,
        )
        .unwrap();
        persist_rule(&path, "allow", "bash(git:*)").unwrap();
        persist_rule(&path, "allow", "bash(git:*)").unwrap(); // idempotent
        let v: Value = serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(
            v["permissions"]["allow"],
            serde_json::json!(["bash(git:*)"])
        );
        assert_eq!(v["permissions"]["deny"], serde_json::json!(["bash(rm *)"]));
        assert!(v["hooks"].is_object());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn absorb_reads_both_claude_and_flat_shapes() {
        let mut p = Policy::default();
        p.absorb(
            &serde_json::json!({"permissions": {"allow": ["Bash(ls:*)"], "deny": ["Bash(rm:*)"]}}),
        );
        p.absorb(&serde_json::json!({"allow": ["read_file"]}));
        assert_eq!(p.allow.len(), 2);
        assert_eq!(p.deny.len(), 1);
    }
}
