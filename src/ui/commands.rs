use super::*;

impl App {
    pub(super) fn submit(&mut self, h: &Handles) {
        let text = std::mem::take(&mut self.input);
        self.cursor = 0;
        if text.is_empty() {
            return;
        }
        self.history.push(text.clone());
        self.hist_idx = self.history.len();
        self.pending.clear();
        self.suggestion = None;
        self.rebuild_cmd_uses();
        self.scroll_to_bottom();
        self.dispatch(text, h);
    }

    /// Drop the composer's draft line. Unlike `take_input` this keeps it out of
    /// the history (a Ctrl+C/Esc'd draft isn't a command the user ran) and
    /// leaves the queued-input undo buffer alone.
    pub(super) fn clear_input(&mut self) {
        self.input.clear();
        self.cursor = 0;
        self.suggest_idx = 0;
        self.suggestion = None;
    }

    pub(super) fn queue_input(&mut self) {
        if let Some(text) = self.take_input() {
            if !text.is_empty() {
                self.queued.push(text);
            }
        }
    }

    fn take_input(&mut self) -> Option<String> {
        let text = std::mem::take(&mut self.input);
        self.cursor = 0;
        if text.is_empty() {
            return None;
        }
        self.history.push(text.clone());
        self.hist_idx = self.history.len();
        self.pending.clear();
        self.rebuild_cmd_uses();
        self.scroll_to_bottom();
        Some(text)
    }



    pub(super) fn set_busy(&mut self) {
        self.awaiting_response = false;
        self.current_activity = None;
        self.mode = Mode::Busy;
        self.busy_since = Some(Instant::now());
    }

    /// Back to Busy after a mid-turn prompt (approval, question, password)
    /// without restarting the elapsed timer — the turn never stopped.
    pub(super) fn resume_busy(&mut self) {
        self.mode = Mode::Busy;
        if self.busy_since.is_none() {
            self.busy_since = Some(Instant::now());
        }
    }

    pub(super) fn clear_busy(&mut self) {
        self.awaiting_response = false;
        self.current_activity = None;
        self.mode = Mode::Idle;
        self.busy_since = None;
        self.tool_running = None;
    }

    pub(super) fn dispatch(&mut self, text: String, h: &Handles) {
        if self.mode == Mode::Busy {
            self.queued.push(text);
            return;
        }
        if let Some(cmd) = text.strip_prefix('/') {
            self.run_command(cmd, h);
            return;
        }
        // `!cmd` runs a shell command directly (Claude Code style): output shows
        // like a tool result and lands in the conversation for the model.
        if let Some(cmd) = text.strip_prefix('!') {
            let cmd = cmd.trim();
            if !cmd.is_empty() && !text.starts_with("!!") {
                self.push(Kind::User, format!("! {cmd}"));
                self.set_busy();
                let _ = h.cmd_tx.send(WorkerCmd::Shell(cmd.to_string()));
                return;
            }
        }
        self.send_prompt(text, h);
    }

    /// Start a turn with `text` as the user's prompt (attachments expanded).
    pub(super) fn send_prompt(&mut self, text: String, h: &Handles) {
        self.send_prompt_as(text.clone(), text, h);
    }

    /// Like `send_prompt`, but the transcript shows `shown` (e.g. `/review`)
    /// instead of the full expanded template the worker receives.
    pub(super) fn send_prompt_as(&mut self, shown: String, text: String, h: &Handles) {
        // Echo the prompt into the transcript (with its full-width band) before
        // the turn starts, so the user can see what they asked for while
        // scrolling back — and so the attachments they referenced are named.
        // A long paste is echoed in part; the model still gets all of it.
        let shown_typed = shown.clone();
        self.push(Kind::User, echo_excerpt(&shown));
        let (task_text, attached) = expand_attachments(&text);
        let (images, img_names) = extract_images(&text);
        let mut all = attached;
        all.extend(img_names);
        if !all.is_empty() {
            self.push(Kind::Notice, format!("attached: {}", all.join(", ")));
        }
        self.set_busy();
        self.awaiting_response = true;
        self.current_activity = Some("waiting for model…".into());
        let _ = h.cmd_tx.send(WorkerCmd::User { text: task_text, images, typed: shown_typed });
    }

    /// Run a `/command` line (without its slash): parse it, then carry out
    /// what was parsed. The parser decides; this only has effects.
    pub(super) fn run_command(&mut self, line: &str, h: &Handles) {
        let custom: Vec<&str> = self.custom_cmds.iter().map(|c| c.name.as_str()).collect();
        let ctx = CmdCtx {
            yolo: self.perm() == crate::agent::PERM_AUTO,
            show_thinking: self.settings.show_thinking,
            custom: &custom,
        };
        let cmd = parse_command(line, &ctx);
        self.apply_command(cmd, h);
    }

    fn apply_command(&mut self, cmd: Cmd, h: &Handles) {
        match cmd {
            Cmd::Model(Some(id)) => self.patch(ConfigPatch::Model(id), h),
            Cmd::Model(None) => {
                let _ = h.cmd_tx.send(WorkerCmd::ListModels);
                self.mode = Mode::Select;
            }
            Cmd::New => {
                let _ = h.cmd_tx.send(WorkerCmd::New);
                self.transcript.clear();
                self.reset_session_counters();
                self.dirty();
            }
            Cmd::Config => self.mode = Mode::Settings { cursor: 0, edit: None },
            Cmd::Provider(arg) => self.provider_command(arg.as_deref(), h),
            Cmd::Effort(Some(level)) => {
                self.set_reasoning(level, h);
                self.push(Kind::Notice, format!("reasoning effort: {level}"));
            }
            Cmd::Effort(None) => {
                self.push(Kind::Notice, format!("reasoning effort: {}", self.settings.reasoning));
                self.show_options("/effort");
            }
            Cmd::Compact(focus) => {
                self.set_busy();
                let _ = h.cmd_tx.send(WorkerCmd::Compact(focus));
            }
            Cmd::Diff => self.show_diff(),
            Cmd::Undo => self.undo_checkpoint(h),
            Cmd::Rewind => {
                let _ = h.cmd_tx.send(WorkerCmd::ListTurns);
                self.mode = Mode::Select;
            }
            Cmd::Resume(Some(key)) => {
                let _ = h.cmd_tx.send(WorkerCmd::Resume(key));
            }
            Cmd::Resume(None) => self.open_session_picker(h),
            Cmd::Rename(Some(name)) => {
                let _ = h.cmd_tx.send(WorkerCmd::Rename(name));
            }
            Cmd::Rename(None) => self.show_options("/rename"),
            Cmd::Fork => {
                let _ = h.cmd_tx.send(WorkerCmd::Fork);
            }
            Cmd::Export(arg) => {
                let _ = h.cmd_tx.send(WorkerCmd::Export(arg));
            }
            Cmd::Sessions(arg) => {
                if arg.is_none() {
                    self.show_options("/sessions");
                }
                let _ = h.cmd_tx.send(WorkerCmd::Sessions(arg.unwrap_or_default()));
            }
            Cmd::Cost => {
                for line in self.cost_lines() {
                    self.push(Kind::Notice, line);
                }
            }
            Cmd::Status => self.show_status(),
            Cmd::Review(base) => {
                let shown = format!("/review{}", base.as_deref().map(|a| format!(" {a}")).unwrap_or_default());
                let base = base.as_deref().unwrap_or("the default branch (main or master)");
                let task = format!(
                    "Review the code changes in this repository like a careful senior engineer. \
                     First run `git status --short` and `git diff` for uncommitted work, then \
                     `git log --oneline {base}..HEAD` and `git diff {base}...HEAD` for committed \
                     work on this branch (skip whichever is empty; if {base} doesn't exist, review \
                     the last few commits). Report findings ordered by severity: bugs and \
                     correctness first, then security, then simplifications. For each, give \
                     file:line, what is wrong, and a concrete fix. Do not edit any files. End \
                     with a one-line verdict: ship / fix first."
                );
                self.push(Kind::Notice, format!("reviewing changes vs {base}…"));
                self.send_prompt_as(shown, task, h);
            }
            Cmd::Permissions(p) => self.permissions_command(p, h),
            Cmd::Trust(arg) => match crate::trust::command(arg.as_deref()) {
                Ok(m) => {
                    self.push(Kind::Notice, m);
                    let _ = h.cmd_tx.send(WorkerCmd::ReloadSettings);
                }
                Err(e) => self.push(Kind::ErrorK, e),
            },
            Cmd::Hooks => {
                for line in crate::hooks::Hooks::load().describe() {
                    self.push(Kind::Notice, line);
                }
            }
            Cmd::Commands => self.list_custom_commands(),
            Cmd::Reset => {
                let _ = h.cmd_tx.send(WorkerCmd::Reset);
                self.transcript.clear();
                self.dirty();
            }
            Cmd::Yolo(on) => {
                let next = if on { crate::agent::PERM_AUTO } else { crate::agent::PERM_ASK };
                self.set_perm(next, h);
                self.push(Kind::Notice, format!("permissions: {}", perm_name(self.perm())));
            }
            Cmd::Mcp(arg) => {
                let _ = h.cmd_tx.send(match arg {
                    None => WorkerCmd::ListMcp,
                    Some(a) => WorkerCmd::Mcp(a),
                });
            }
            Cmd::Memory => self.show_memory(),
            Cmd::Theme(Some(name)) => {
                let p = palette_by_name(&name);
                self.set_palette(p);
                self.patch(ConfigPatch::Theme(p.name.to_string()), h);
                self.push(Kind::Notice, format!("theme set to {}", p.name));
            }
            Cmd::Theme(None) => {
                let current = THEMES.iter().position(|&n| n == self.settings.theme).unwrap_or(0);
                self.preview_theme(current, self.settings.theme.clone());
            }
            Cmd::Statusline(None) => self.open_statusline_picker(),
            Cmd::Statusline(Some(list)) => self.set_statusline(list, h),
            Cmd::Init => self.init_project(h),
            Cmd::Update { force } => {
                self.push(Kind::Notice, "checking GitHub for a newer Haiku Code…");
                let _ = h.cmd_tx.send(WorkerCmd::Update(force));
            }
            Cmd::Thinking(show) => {
                if show != self.settings.show_thinking {
                    self.toggle_thinking(h);
                }
            }
            Cmd::Clear => {
                self.transcript.clear();
                self.dirty();
            }
            Cmd::Help => self.show_help(),
            Cmd::Exit => self.should_quit = true,
            Cmd::Custom { name, arg } => {
                let Some(c) = self.custom_cmds.iter().find(|c| c.name == name) else { return };
                let body = crate::commands::expand(&c.body, arg.as_deref().unwrap_or(""));
                let shown = format!("/{}{}", c.name, arg.as_deref().map(|a| format!(" {a}")).unwrap_or_default());
                self.push(Kind::Notice, format!("{shown} → {}", c.source.display()));
                self.send_prompt_as(shown, body, h);
            }
            Cmd::McpPrompt { name, args } => {
                // The worker fetches it, then hands it back (McpPromptReady)
                // to send as an ordinary turn.
                self.set_busy();
                let _ = h.cmd_tx.send(WorkerCmd::McpPrompt { name, args });
            }
            Cmd::Invalid { msg, options } => {
                self.push(Kind::ErrorK, msg);
                if let Some(cmd) = options {
                    self.show_options(cmd);
                }
            }
            Cmd::Unknown(name) => self.push(Kind::ErrorK, format!("unknown command: /{name} (try /help)")),
        }
    }

    /// `/commands`: re-discover custom commands and list them.
    fn list_custom_commands(&mut self) {
        let n = self.reload_custom_commands();
        if n == 0 {
            self.push(
                Kind::Notice,
                "no custom commands. Add .haikucode/commands/<name>.md (body = prompt, \
                 $ARGUMENTS = what you type after /name) or ~/config/settings/haikucode/commands/.",
            );
        } else {
            self.push(Kind::Notice, format!("{n} custom command(s):"));
            let rows: Vec<String> = self
                .custom_cmds
                .iter()
                .map(|c| format!("  /{:<14} {}  ({})", c.name, c.description, c.source.display()))
                .collect();
            for r in rows {
                self.push(Kind::Notice, r);
            }
        }
    }

    /// `/memory`: read and show the persistent memory file.
    fn show_memory(&mut self) {
        match crate::tools::load_memory() {
            Ok(Some(text)) => self.push(Kind::Notice, format!("memory:\n{text}")),
            Ok(None) => self.push(Kind::Notice, String::from("no persistent memory.")),
            Err(e) => self.push(Kind::ErrorK, format!("{e}")),
        }
    }

    /// `/init`: ask the agent to summarize the working directory.
    fn init_project(&mut self, h: &Handles) {
        self.set_busy();
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        let task = format!(
            "Summarise this codebase into a HAIKUCODE.md (or AGENTS.md / CLAUDE.md \
             if one already exists) that Haiku Code (a coding agent) can read at \
             startup. Include key architecture, conventions, and safety notes. \
             Keep it under 300 lines. Use the existing HAIKUCODE.md as a starting \
             point if it exists. Working directory: {}",
            cwd.display()
        );
        let _ = h.cmd_tx.send(WorkerCmd::User { text: task, images: vec![], typed: "/init".into() });
    }

    /// `/diff`: everything that changed since this session started — the
    /// auto-commit checkpoints plus the uncommitted working tree.
    fn show_diff(&mut self) {
        let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
        if !crate::tools::in_git_repo(&cwd) {
            self.push(Kind::Notice, "not a git repository.");
            return;
        }
        let base = self.session_rev.clone();
        let (stat, full) = match &base {
            Some(rev) => (
                crate::tools::git_run(&cwd, &["diff", "--stat", rev], 20),
                crate::tools::git_run(&cwd, &["diff", rev], 20),
            ),
            None => (
                crate::tools::git_run(&cwd, &["diff", "--stat", "HEAD"], 20),
                crate::tools::git_run(&cwd, &["diff", "HEAD"], 20),
            ),
        };
        match (stat, full) {
            (Ok(stat), Ok(full)) if stat.trim().is_empty() && full.trim().is_empty() => {
                self.push(Kind::Notice, "no changes since this session started.");
            }
            (Ok(stat), Ok(full)) => {
                let label = base.as_deref().map(|r| format!("since {}", &r[..r.len().min(7)])).unwrap_or_else(|| "uncommitted".into());
                self.push(Kind::Notice, format!("changes {label}:"));
                for l in stat.lines() {
                    self.push(Kind::Notice, format!("  {l}"));
                }
                let mut lines: Vec<&str> = full.lines().collect();
                let total = lines.len();
                if total > 400 {
                    lines.truncate(400);
                }
                let text = lines.join("\n");
                self.handle_diff_text(&text);
                if total > 400 {
                    self.push(Kind::Notice, format!("… {} more lines (run `!git diff` for all)", total - 400));
                }
            }
            (Err(e), _) | (_, Err(e)) => self.push(Kind::ErrorK, format!("git diff failed: {e}")),
        }
    }

    fn handle_diff_text(&mut self, d: &str) {
        for (i, ln) in d.lines().enumerate() {
            let kind = if ln.starts_with('+') {
                Kind::DiffAdd
            } else if ln.starts_with('-') {
                Kind::DiffDel
            } else {
                Kind::DiffCtx
            };
            self.transcript.push(TLine { kind, text: ln.to_string(), lead: i == 0, color: None });
        }
        self.after_push();
    }

    /// `/undo`: revert the most recent haikucode checkpoint commit (only ever a
    /// commit haikucode made, so a user's own commit is never touched).
    fn undo_checkpoint(&mut self, h: &Handles) {
        let cwd = std::env::current_dir().unwrap_or_else(|_| ".".into());
        if !crate::tools::in_git_repo(&cwd) {
            self.push(Kind::Notice, "not a git repository.");
            return;
        }
        let subject = match crate::tools::git_run(&cwd, &["log", "-1", "--format=%h %s"], 10) {
            Ok(s) => s.trim().to_string(),
            Err(e) => {
                self.push(Kind::ErrorK, format!("git log failed: {e}"));
                return;
            }
        };
        let Some((sha, msg)) = subject.split_once(' ') else {
            self.push(Kind::Notice, "nothing to undo.");
            return;
        };
        if !msg.starts_with("haikucode:") {
            self.push(Kind::Notice, format!("last commit isn't a haikucode checkpoint ({subject}); nothing undone."));
            return;
        }
        match crate::tools::git_run(&cwd, &["revert", "--no-edit", "HEAD"], 30) {
            Ok(_) => {
                self.push(Kind::Notice, format!("reverted {subject}"));
                let _ = h.cmd_tx.send(WorkerCmd::Inject(format!(
                    "[The user ran /undo: commit {sha} \"{msg}\" was reverted. The files are back to \
                     their previous state; re-read them before editing again.]"
                )));
                self.git_checked_at = None;
            }
            Err(e) => {
                let _ = crate::tools::git_run(&cwd, &["revert", "--abort"], 10);
                self.push(Kind::ErrorK, format!("revert failed: {e}"));
            }
        }
    }

    /// Count a usage report, priced at the list in effect when it arrives:
    /// a later provider, model or currency change never re-prices it, and
    /// nothing has to remember to "bank" the old price first.
    pub(super) fn add_spent(&mut self, s: money::Spent) {
        self.sess_prompt += s.prompt;
        self.sess_completion += s.completion;
        self.sess_cached += s.cached;
        self.sess_written += s.written;
        if let Some(p) = self.settings.effective_price_list() {
            let c = s.cost(p.price_in, p.price_cached(), p.price_out);
            self.priced_cost = Some(self.priced_cost.unwrap_or(0.0) + c);
        }
    }

    /// Session cost so far, cache hits at the cached-input price; `None` when
    /// the active server's price is unknown (a custom provider without a
    /// price list) and nothing earlier was priced — the readout is hidden.
    pub(super) fn session_cost(&self) -> Option<f64> {
        match self.settings.effective_price_list() {
            Some(_) => Some(self.priced_cost.unwrap_or(0.0)),
            // Priced spend from earlier stays visible on an unpriced server.
            None => self.priced_cost.filter(|c| *c > 0.0),
        }
    }

    /// The unit the cost readout is quoted in (the effective price list's);
    /// the account balance carries its own.
    pub(super) fn price_currency(&self) -> money::Currency {
        money::Currency::parse(&self.settings.price_currency())
    }

    /// `/new` and `/resume` start a new session: its counters start at zero.
    pub(super) fn reset_session_counters(&mut self) {
        self.sess_prompt = 0;
        self.sess_completion = 0;
        self.sess_cached = 0;
        self.sess_written = 0;
        self.priced_cost = None;
    }

    /// Change the reasoning setting: live in the worker, persisted, and shown.
    pub(super) fn set_reasoning(&mut self, level: crate::config::Reasoning, h: &Handles) {
        self.patch(ConfigPatch::Reasoning(level), h);
    }

    pub(super) fn cost_lines(&self) -> Vec<String> {
        let tokens = self.sess_prompt + self.sess_completion;
        // A custom server without a price list: the cost is hidden.
        let cost = match self.session_cost() {
            Some(c) => format!(" · {}", money::fmt_cost_tagged(c, &self.price_currency())),
            None => String::new(),
        };
        let mut v = vec![format!(
            "session: {} tokens ({} in / {} out){}",
            humanize(tokens),
            humanize(self.sess_prompt),
            humanize(self.sess_completion),
            cost
        )];
        if self.sess_cached + self.sess_written > 0 {
            v.push(format!(
                "cache: {} input tokens read from cache, {} written",
                humanize(self.sess_cached),
                humanize(self.sess_written)
            ));
        }
        v.push(format!(
            "context: {} / {} tokens ({}%)",
            humanize(self.last_prompt_tokens as u64),
            humanize(self.ctx_limit as u64),
            (self.last_prompt_tokens as f64 / self.ctx_limit as f64 * 100.0).round() as u32
        ));
        if let Some(b) = &self.balance {
            v.push(format!("balance: {}", b.render_tagged()));
        }
        v
    }

    fn show_status(&mut self) {
        let cwd = std::env::current_dir().map(|p| p.display().to_string()).unwrap_or_default();
        let git = match crate::tools::git_head(&std::path::PathBuf::from(&cwd)) {
            Some((b, dirty)) => format!("{b}{}", if dirty { " (dirty)" } else { "" }),
            None => "not a repo".into(),
        };
        let policy = crate::policy::Policy::load();
        let hooks = crate::hooks::Hooks::load();
        let mut lines = vec![
            format!("Haiku Code {}", env!("CARGO_PKG_VERSION")),
            format!(
                "model:       {} ({} · {})",
                self.settings.model,
                self.settings.provider,
                crate::config::method_short(&self.settings.provider, self.settings.auth())
            ),
            format!("cwd:         {cwd}"),
            format!("git:         {git}"),
            format!("permissions: {} · {} allow / {} deny rule(s)", perm_name(self.perm()), policy.allow.len(), policy.deny.len()),
            format!("hooks:       {}", hooks.hooks.len()),
            format!("mcp servers: {}", self.settings.mcp_servers.len()),
            format!("custom cmds: {}", self.custom_cmds.len()),
            format!("auto-commit: {}", if self.settings.auto_commit { "on" } else { "off" }),
            format!("session:     {}", self.session_label),
        ];
        lines.extend(self.cost_lines());
        for l in lines {
            self.push(Kind::Notice, l);
        }
    }

    /// `/permissions` (already parsed into a `PermCmd`).
    fn permissions_command(&mut self, p: PermCmd, h: &Handles) {
        match p {
            PermCmd::List => {
                for line in crate::policy::Policy::load().describe() {
                    self.push(Kind::Notice, line);
                }
                self.show_options("/permissions");
            }
            PermCmd::Add { allow, rule } => {
                let verb = if allow { "allow" } else { "deny" };
                let path = crate::policy::persist_target();
                match crate::policy::persist_rule(&path, verb, &rule) {
                    Ok(()) => {
                        self.push(Kind::Notice, format!("{verb} {rule} → {}", path.display()));
                        let _ = h.cmd_tx.send(WorkerCmd::ReloadSettings);
                    }
                    Err(e) => self.push(Kind::ErrorK, format!("could not save: {e}")),
                }
            }
            PermCmd::Remove(rule) => {
                let n = crate::policy::remove_rule(&rule);
                self.push(Kind::Notice, format!("removed {rule} from {n} file(s)"));
                let _ = h.cmd_tx.send(WorkerCmd::ReloadSettings);
            }
            PermCmd::Reload => {
                let _ = h.cmd_tx.send(WorkerCmd::ReloadSettings);
            }
        }
    }

    /// List a command's options (from `SLASH_OPTIONS`) under a heading.
    pub(super) fn show_options(&mut self, cmd: &str) {
        let rows: Vec<String> = types::options_of(cmd)
            .map(|(o, d)| format!("  {:<22} {d}", o.trim_end()))
            .collect();
        if rows.is_empty() {
            return;
        }
        self.push(Kind::Notice, format!("{cmd} options:"));
        for r in rows {
            self.push(Kind::Notice, r);
        }
    }

    fn show_help(&mut self) {
        self.push(Kind::Notice, String::from("commands:"));
        for (name, _, desc) in SLASH_COMMANDS {
            self.push(Kind::Notice, format!("  {name:<12} {desc}"));
        }
        if !self.custom_palette.is_empty() {
            self.push(Kind::Notice, String::from("custom commands:"));
            let rows: Vec<String> = self.custom_palette.iter().map(|(n, d)| format!("  {n:<12} {d}")).collect();
            for r in rows {
                self.push(Kind::Notice, r);
            }
        }
        self.push(Kind::Notice, String::from("  @file       attach a file"));
        self.push(Kind::Notice, String::from("  !cmd        run a shell command (output goes to the model too)"));
        self.push(Kind::Notice, "  Shift/Alt+Enter, Ctrl+J, \\+Enter  new line (Enter sends; never inside a word)");
        self.push(Kind::Notice, "  (Haiku's Terminal can't tell Shift+Enter from Enter: use \\+Enter or Ctrl+J)");
        self.push(Kind::Notice, "  ↑/↓         move between draft lines, else browse history");
        self.push(Kind::Notice, "  Home/End    start / end of the line");
        self.push(Kind::Notice, "  Ctrl+A/E    start / end of the line (readline)");
        self.push(Kind::Notice, "  Ctrl+B/F    back / forward a char · Alt+B/F by word");
        self.push(Kind::Notice, "  Ctrl+K/U    delete to the end / start of the line");
        self.push(Kind::Notice, "  Ctrl+W, Alt+Backspace  delete the word before · Ctrl+Y yanks it back");
        self.push(Kind::Notice, "  Ctrl+D      delete the char under the cursor (empty line: quit)");
        self.push(Kind::Notice, "  (Ctrl+<letter> works on every terminal. Alt+<letter> is the fragile");
        self.push(Kind::Notice, "   one: on Haiku it is Terminal's menu key (Alt+F = Find) and needs");
        self.push(Kind::Notice, "   Settings → \"Use Option as Meta key\", on macOS Option-as-Meta,");
        self.push(Kind::Notice, "   and tmux/screen keep Ctrl+B/Ctrl+A for themselves)");
        self.push(Kind::Notice, "  PgUp/PgDn   scroll the output a page");
        self.push(Kind::Notice, "  Ctrl/Alt+↑/↓  scroll the output 3 lines");
        self.push(Kind::Notice, "  drag        select output or input text (releasing copies it)");
        self.push(Kind::Notice, "  click       in the input: put the caret there");
        self.push(Kind::Notice, String::from("  Tab         autocomplete"));
        self.push(Kind::Notice, String::from("  Shift+Tab   cycle permissions (ask / YOLO / plan; remembered)"));
        self.push(Kind::Notice, String::from("  approvals   Y yes · N no · P don't ask again for this pattern · A YOLO (approve everything)"));
        self.push(Kind::Notice, String::from("  Esc         interrupt the agent / clear the line"));
        self.push(Kind::Notice, String::from("  Ctrl+C      clear the line (twice = quit)"));
        self.push(Kind::Notice, String::from("  Ctrl+L      force clear/repaint"));
        self.push(Kind::Notice, String::from("  Ctrl+T      show full thinking / thoughts and live status"));
    }
}

/// What `parse_command` needs to know about the app.
pub(super) struct CmdCtx<'a> {
    /// YOLO is on (a bare `/yolo` toggles it off).
    pub yolo: bool,
    /// The full-thinking view is on (a bare `/thinking` toggles it).
    pub show_thinking: bool,
    /// Custom command names (without the slash).
    pub custom: &'a [&'a str],
}

/// `/permissions`, parsed.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum PermCmd {
    List,
    Add { allow: bool, rule: String },
    Remove(String),
    Reload,
}

/// A slash command with its arguments checked: everything `run_command`
/// needs to act, and nothing it has to validate again.
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Cmd {
    /// A model id, or None for the picker.
    Model(Option<String>),
    New,
    Config,
    Provider(Option<String>),
    /// A level to set, or None to show the current one.
    Effort(Option<crate::config::Reasoning>),
    /// What the summary should keep.
    Compact(Option<String>),
    Diff,
    Undo,
    Rewind,
    Resume(Option<String>),
    Rename(Option<String>),
    Fork,
    Export(String),
    Sessions(Option<String>),
    Cost,
    Status,
    /// The base branch to review against.
    Review(Option<String>),
    Permissions(PermCmd),
    /// `/trust` (approve this repo's widening settings), `/trust off`.
    Trust(Option<String>),
    Hooks,
    Commands,
    Reset,
    /// YOLO on or off (a bare `/yolo` is resolved against the current mode).
    Yolo(bool),
    Mcp(Option<String>),
    Memory,
    Theme(Option<String>),
    /// Segments to show, or None for the picker.
    Statusline(Option<Vec<String>>),
    Init,
    Update { force: bool },
    /// Whether the full-thinking view should be on afterwards.
    Thinking(bool),
    Clear,
    Help,
    Exit,
    Custom { name: String, arg: Option<String> },
    McpPrompt { name: String, args: String },
    /// A known command with an argument it can't take: the error, and the
    /// command whose options to list under it.
    Invalid { msg: String, options: Option<&'static str> },
    Unknown(String),
}

/// The canonical name (no slash) of a built-in command or alias, from the
/// `SLASH_COMMANDS` table.
fn builtin(word: &str) -> Option<&'static str> {
    let slashed = |n: &str| n.strip_prefix('/') == Some(word);
    SLASH_COMMANDS
        .iter()
        .find(|(name, aliases, _)| slashed(name) || aliases.iter().any(|a| slashed(a)))
        .map(|(name, _, _)| &name[1..])
}

/// Parse a `/command` line (without its slash) into what to do (pattern
/// B): every argument check lives here, every effect in `run_command`.
/// Built-ins win over custom commands of the same name, then MCP prompts.
pub(super) fn parse_command(line: &str, ctx: &CmdCtx) -> Cmd {
    // `/model ` (trailing space) must not become `Model("")` and persist an
    // empty model name; a blank argument is no argument.
    let (word, arg) = match line.trim().split_once(char::is_whitespace) {
        Some((c, a)) => (c, Some(a.trim()).filter(|a| !a.is_empty())),
        None => (line.trim(), None),
    };
    let owned = || arg.map(str::to_string);
    let unknown_option = |other: &str, cmd: &'static str| Cmd::Invalid { msg: format!("unknown option '{other}'"), options: Some(cmd) };
    let Some(name) = builtin(word) else {
        return if ctx.custom.contains(&word) {
            Cmd::Custom { name: word.to_string(), arg: owned() }
        } else if word.starts_with("mcp__") {
            Cmd::McpPrompt { name: word.to_string(), args: arg.unwrap_or("").to_string() }
        } else {
            Cmd::Unknown(word.to_string())
        };
    };
    match name {
        "model" => Cmd::Model(owned()),
        "new" => Cmd::New,
        "config" => Cmd::Config,
        "provider" => Cmd::Provider(owned()),
        "effort" => match arg {
            None => Cmd::Effort(None),
            Some(a) => match crate::config::Reasoning::parse(a) {
                Some(level) => Cmd::Effort(Some(level)),
                None => Cmd::Invalid { msg: format!("unknown effort '{a}'"), options: Some("/effort") },
            },
        },
        "compact" => Cmd::Compact(owned()),
        "diff" => Cmd::Diff,
        "undo" => Cmd::Undo,
        "rewind" => Cmd::Rewind,
        "resume" => Cmd::Resume(owned()),
        "rename" => Cmd::Rename(owned()),
        "fork" => Cmd::Fork,
        "export" => Cmd::Export(arg.unwrap_or("").to_string()),
        "sessions" => Cmd::Sessions(owned()),
        "cost" => Cmd::Cost,
        "status" => Cmd::Status,
        "review" => Cmd::Review(owned()),
        "permissions" => parse_permissions(arg.unwrap_or("")),
        "trust" => Cmd::Trust(owned()),
        "hooks" => Cmd::Hooks,
        "commands" => Cmd::Commands,
        "reset" => Cmd::Reset,
        "yolo" => match arg.map(str::to_ascii_lowercase).as_deref() {
            Some("on") => Cmd::Yolo(true),
            Some("off") => Cmd::Yolo(false),
            None => Cmd::Yolo(!ctx.yolo),
            Some(other) => unknown_option(other, "/yolo"),
        },
        "mcp" => Cmd::Mcp(owned()),
        "memory" => Cmd::Memory,
        "theme" => Cmd::Theme(owned()),
        "statusline" => match arg {
            None => Cmd::Statusline(None),
            Some(a) if a.eq_ignore_ascii_case("reset") || a.eq_ignore_ascii_case("default") => {
                Cmd::Statusline(Some(statusline::DEFAULT.iter().map(|s| s.to_string()).collect()))
            }
            Some(a) => match statusline::parse(a) {
                Ok(list) => Cmd::Statusline(Some(list)),
                Err(e) => Cmd::Invalid { msg: format!("/statusline: {e}"), options: Some("/statusline") },
            },
        },
        "init" => Cmd::Init,
        "update" => match arg {
            None => Cmd::Update { force: false },
            Some("--force") => Cmd::Update { force: true },
            Some(other) => unknown_option(other, "/update"),
        },
        "thinking" => match arg.map(str::to_ascii_lowercase).as_deref() {
            None => Cmd::Thinking(!ctx.show_thinking),
            Some("full" | "on") => Cmd::Thinking(true),
            Some("brief" | "off") => Cmd::Thinking(false),
            Some(other) => unknown_option(other, "/thinking"),
        },
        "clear" => Cmd::Clear,
        "help" => Cmd::Help,
        "exit" => Cmd::Exit,
        // A row in SLASH_COMMANDS with no arm here: the drift test fails.
        _ => Cmd::Unknown(word.to_string()),
    }
}

/// `/permissions [list | allow|deny <rule> | remove <rule> | reload]`.
fn parse_permissions(arg: &str) -> Cmd {
    let (verb, rule) = arg.split_once(' ').map(|(a, b)| (a, b.trim())).unwrap_or((arg, ""));
    let p = match verb {
        "" | "list" => PermCmd::List,
        "allow" | "deny" if !rule.is_empty() => {
            if crate::policy::Rule::parse(rule).is_none() {
                return Cmd::Invalid { msg: format!("bad rule: {rule}"), options: None };
            }
            PermCmd::Add { allow: verb == "allow", rule: rule.to_string() }
        }
        "remove" | "rm" if !rule.is_empty() => PermCmd::Remove(rule.to_string()),
        "reload" => PermCmd::Reload,
        _ => {
            return Cmd::Invalid {
                msg: format!("/permissions {arg}: missing or unknown option"),
                options: Some("/permissions"),
            }
        }
    };
    Cmd::Permissions(p)
}

#[cfg(test)]
mod parse_tests {
    use super::*;

    fn ctx() -> CmdCtx<'static> {
        CmdCtx { yolo: false, show_thinking: false, custom: &["deploy", "model"] }
    }

    fn parse(line: &str) -> Cmd {
        parse_command(line, &ctx())
    }

    /// The palette and the dispatcher can't drift: every listed command and
    /// alias parses, an alias parses like its command, and anything that
    /// parses as a built-in has a row (the parser only resolves names
    /// through the table).
    #[test]
    fn every_listed_command_and_alias_parses_and_nothing_else_does() {
        for (name, aliases, _) in SLASH_COMMANDS {
            let bare = &name[1..];
            let cmd = parse(bare);
            assert!(!matches!(cmd, Cmd::Unknown(_) | Cmd::Custom { .. } | Cmd::McpPrompt { .. }), "{name} → {cmd:?}");
            for alias in *aliases {
                assert_eq!(std::mem::discriminant(&parse(&alias[1..])), std::mem::discriminant(&cmd), "{alias} vs {name}");
            }
        }
        // A plausible command that isn't in the table doesn't run.
        for word in ["trust_me", "settings", "quitt", "yolo2"] {
            assert_eq!(parse(word), Cmd::Unknown(word.to_string()));
        }
        // Names resolve only through the table.
        assert_eq!(builtin("q"), Some("exit"));
        assert_eq!(builtin("perms"), Some("permissions"));
        assert_eq!(builtin("nope"), None);
    }

    #[test]
    fn a_blank_argument_is_no_argument() {
        assert_eq!(parse("model "), Cmd::Model(None));
        assert_eq!(parse("model   gpt-x  "), Cmd::Model(Some("gpt-x".into())));
        assert_eq!(parse("  compact  "), Cmd::Compact(None));
        assert_eq!(parse("review main"), Cmd::Review(Some("main".into())));
        assert_eq!(parse("export"), Cmd::Export(String::new()));
    }

    #[test]
    fn arguments_are_checked_before_anything_runs() {
        use crate::config::Reasoning;
        assert_eq!(parse("effort high"), Cmd::Effort(Reasoning::parse("high")));
        assert!(matches!(parse("effort turbo"), Cmd::Invalid { options: Some("/effort"), .. }));
        assert_eq!(parse("update"), Cmd::Update { force: false });
        assert_eq!(parse("update --force"), Cmd::Update { force: true });
        assert!(matches!(parse("update now"), Cmd::Invalid { options: Some("/update"), .. }));
        assert_eq!(parse("statusline"), Cmd::Statusline(None));
        let default: Vec<String> = statusline::DEFAULT.iter().map(|s| s.to_string()).collect();
        assert_eq!(parse("statusline RESET"), Cmd::Statusline(Some(default)));
        assert!(matches!(parse("statusline bogus-seg"), Cmd::Invalid { options: Some("/statusline"), .. }));
        assert!(matches!(parse("permissions allow"), Cmd::Invalid { options: Some("/permissions"), .. }));
        assert_eq!(parse("perms"), Cmd::Permissions(PermCmd::List));
        assert_eq!(parse("permissions rm bash(x:*)"), Cmd::Permissions(PermCmd::Remove("bash(x:*)".into())));
        assert_eq!(
            parse("permissions deny bash(rm:*)"),
            Cmd::Permissions(PermCmd::Add { allow: false, rule: "bash(rm:*)".into() })
        );
    }

    /// Toggles are resolved against the current state, so the effect is a
    /// plain "set to".
    #[test]
    fn toggles_resolve_against_the_current_state() {
        let on = CmdCtx { yolo: true, show_thinking: true, custom: &[] };
        assert_eq!(parse("yolo"), Cmd::Yolo(true));
        assert_eq!(parse_command("auto", &on), Cmd::Yolo(false));
        assert_eq!(parse_command("yolo ON", &on), Cmd::Yolo(true));
        assert_eq!(parse("yolo off"), Cmd::Yolo(false));
        assert!(matches!(parse("auto maybe"), Cmd::Invalid { options: Some("/yolo"), .. }));
        assert_eq!(parse("thinking"), Cmd::Thinking(true));
        assert_eq!(parse_command("thinking", &on), Cmd::Thinking(false));
        assert_eq!(parse_command("thinking Full", &on), Cmd::Thinking(true));
        assert_eq!(parse("thinking brief"), Cmd::Thinking(false));
        assert!(matches!(parse("thinking loud"), Cmd::Invalid { options: Some("/thinking"), .. }));
    }

    #[test]
    fn custom_commands_and_mcp_prompts_come_after_the_built_ins() {
        assert_eq!(parse("deploy prod now"), Cmd::Custom { name: "deploy".into(), arg: Some("prod now".into()) });
        // A custom command can't shadow a built-in.
        assert_eq!(parse("model"), Cmd::Model(None));
        assert_eq!(parse("mcp__srv__p a b"), Cmd::McpPrompt { name: "mcp__srv__p".into(), args: "a b".into() });
        assert_eq!(parse("frobnicate"), Cmd::Unknown("frobnicate".into()));
    }
}
