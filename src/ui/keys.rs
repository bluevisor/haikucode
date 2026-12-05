use super::*;

impl App {
    pub fn on_key(&mut self, key: KeyEvent, h: &Handles) {
        // Any key gives up a mouse selection: it is a momentary view of the
        // text, and keeping the highlight after the user moves on only
        // confuses the next frame.
        self.select = None;
        let action = key_action(self.key_ctx(), key);
        self.apply_key(action, key, h);
    }

    /// The little of the app's state `key_action` needs to decide.
    fn key_ctx(&self) -> KeyCtx {
        let mode = match self.mode {
            Mode::Password { .. } | Mode::Question { .. } | Mode::ProviderInput { .. } => KeyMode::Capture,
            Mode::Approval(_) => KeyMode::Approval,
            Mode::Settings { .. } | Mode::Select | Mode::ThemeSelect { .. } | Mode::StatuslineSelect { .. } => KeyMode::Panel,
            Mode::Busy => KeyMode::Busy,
            Mode::Idle => KeyMode::Idle,
        };
        KeyCtx {
            mode,
            draft_empty: self.input.is_empty(),
            slash_open: !self.slash_suggestions().is_empty(),
            slash_cmd: self.input.starts_with('/') && !self.input.contains(char::is_whitespace),
            has_suggestion: self.suggestion.is_some(),
            has_rule: self.appr_rule.is_some(),
            after_backslash: self.cursor > 0 && self.input.chars().nth(self.cursor - 1) == Some('\\'),
        }
    }

    /// Carry out what `key_action` decided. The decisions live there; this
    /// only has effects.
    fn apply_key(&mut self, action: KeyAction, key: KeyEvent, h: &Handles) {
        // Any key but the quit/clear ones disarms the double-press quit, so
        // Ctrl+C, typing, Ctrl+C doesn't exit.
        if self.mode == Mode::Idle && !matches!(action, KeyAction::QuitOrClear | KeyAction::ArmQuit | KeyAction::ClearDraft) {
            self.last_ctrl_c = None;
        }
        match action {
            KeyAction::None => {}
            KeyAction::CyclePerm => self.cycle_perm(h),
            KeyAction::ToggleThinking => self.toggle_thinking(h),
            KeyAction::Repaint => {
                self.force_clear = true;
                self.dirty();
            }
            KeyAction::Delegate => match self.mode {
                Mode::Password { .. } => self.on_key_password(key),
                Mode::Question { .. } => self.on_key_question(key),
                Mode::Settings { .. } => self.on_key_settings(key, h),
                Mode::Select => self.on_key_select(key, h),
                Mode::ProviderInput { step } => self.on_key_provider_input(step, key, h),
                Mode::ThemeSelect { .. } => self.on_key_themeselect(key, h),
                Mode::StatuslineSelect { .. } => self.on_key_statusline(key, h),
                Mode::Approval(_) | Mode::Busy | Mode::Idle => {}
            },
            KeyAction::Approve(a) => self.answer_approval(a, h),
            KeyAction::Interrupt => self.interrupt(h),
            KeyAction::QuitOrClear => {
                // A single press clears the line, Codex/Claude-Code style,
                // and arms the timer so the second press quits.
                if !self.double_press_quit() {
                    self.clear_input();
                }
            }
            KeyAction::ArmQuit => {
                self.double_press_quit();
            }
            KeyAction::ClearDraft => self.clear_input(),
            KeyAction::Edit(op) => self.apply_edit(op),
            KeyAction::Scroll(n) => self.scroll_lines(n),
            KeyAction::Page { up } => self.scroll_page(up),
            KeyAction::HistOrRow { down } => {
                if !self.move_row(down) {
                    if down {
                        self.history_next()
                    } else {
                        self.history_prev()
                    }
                }
            }
            KeyAction::PaletteMove { down } => {
                let n = self.slash_suggestions().len().max(1);
                let cur = self.suggest_idx.min(n - 1);
                self.suggest_idx = if down { (cur + 1) % n } else { (cur + n - 1) % n };
            }
            KeyAction::FillPalette => {
                let sugg = self.slash_suggestions();
                if !sugg.is_empty() {
                    let idx = self.suggest_idx.min(sugg.len() - 1);
                    self.input = sugg[idx].0.to_string();
                    self.cursor = self.char_len();
                    self.suggest_idx = 0;
                }
            }
            KeyAction::AcceptSuggestion => {
                if let Some(s) = self.suggestion.take() {
                    self.input = s;
                    self.cursor = self.char_len();
                }
            }
            KeyAction::Complete => self.complete(),
            KeyAction::Submit => self.submit_from_composer(h),
            KeyAction::Queue => self.queue_input(),
            KeyAction::PasteImage => {
                self.paste_clipboard_image();
                self.suggest_idx = 0;
            }
        }
    }

    /// Enter in the idle composer: `/mo` + Enter runs the highlighted
    /// `/model`, a command typed out in full runs as typed; `/effort hi` +
    /// Enter runs `/effort high`, a bare `/effort ` runs as typed (listing
    /// the options).
    fn submit_from_composer(&mut self, h: &Handles) {
        let sugg = self.slash_suggestions();
        let typed_option = self.input.contains(' ') && !self.input.ends_with(' ');
        let picks = !sugg.is_empty() && (!self.input.contains(' ') || typed_option);
        if picks && !sugg.iter().any(|(c, _)| *c == self.input) {
            self.input = sugg[self.suggest_idx.min(sugg.len() - 1)].0.to_string();
            self.suggest_idx = 0;
            // An option that still needs its argument: fill the line and let
            // the user finish it.
            if self.input.ends_with(' ') {
                self.cursor = self.char_len();
                return;
            }
        }
        self.submit(h);
    }

    fn answer_approval(&mut self, a: ApprovalKey, h: &Handles) {
        match a {
            ApprovalKey::Yes => {
                let _ = h.appr_tx.send(ApprovalResponse::Yes);
                self.set_busy();
            }
            ApprovalKey::No => {
                let _ = h.appr_tx.send(ApprovalResponse::No);
                self.set_busy();
            }
            ApprovalKey::Always => {
                // The worker flips the shared flag itself; save the mode too.
                self.set_perm(crate::agent::PERM_AUTO, h);
                let _ = h.appr_tx.send(ApprovalResponse::Always);
                self.set_busy();
            }
            ApprovalKey::Rule => {
                if let Some(rule) = self.appr_rule.take() {
                    let _ = h.appr_tx.send(ApprovalResponse::Rule(rule));
                    self.set_busy();
                }
            }
            ApprovalKey::Stop => {
                // Esc = deny AND stop the turn (Claude Code / Codex semantics);
                // N denies but lets the model carry on.
                let _ = h.appr_tx.send(ApprovalResponse::No);
                self.interrupt(h);
            }
        }
    }

    pub(super) fn do_esc(&mut self, h: &Handles) {
        match self.mode {
            Mode::Password { .. } => self.cancel_password(),
            Mode::Question { .. } => self.cancel_question(),
            Mode::ProviderInput { step } => self.wizard_back(step, h),
            Mode::Select => self.select_escape(h),
            Mode::Approval(_) => {
                let _ = h.appr_tx.send(ApprovalResponse::No);
                self.interrupt(h);
            }
            Mode::Settings { .. } | Mode::ThemeSelect { .. } => {
                self.clear_busy();
                self.picker = None;
            }
            Mode::StatuslineSelect { .. } => self.cancel_statusline(),
            Mode::Busy => self.interrupt(h),
            Mode::Idle => {
                self.busy_since = None;
                self.suggestion = None;
            }
        }
    }

    fn on_key_password(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.cancel_password(),
            KeyCode::Enter => {
                let val = std::mem::take(&mut self.pw_input);
                if let Some(tx) = self.pw_reply.take() {
                    let _ = tx.send(Some(val));
                }
                self.resume_busy();
            }
            KeyCode::Backspace => {
                self.pw_input.pop();
            }
            KeyCode::Char(c) => {
                self.pw_input.push(caps_char(&key, c));
            }
            _ => {}
        }
    }

    fn cancel_password(&mut self) {
        if let Some(tx) = self.pw_reply.take() {
            let _ = tx.send(None);
        }
        self.pw_input.clear();
        self.resume_busy();
    }

    fn on_key_question(&mut self, key: KeyEvent) {
        match key.code {
            KeyCode::Esc => self.cancel_question(),
            KeyCode::Enter => {
                let val = std::mem::take(&mut self.q_input);
                if let Some(tx) = self.q_reply.take() {
                    let _ = tx.send(Some(val));
                }
                self.resume_busy();
            }
            KeyCode::Backspace => {
                self.q_input.pop();
            }
            KeyCode::Char(c) => {
                self.q_input.push(caps_char(&key, c));
            }
            _ => {}
        }
    }

    fn cancel_question(&mut self) {
        if let Some(tx) = self.q_reply.take() {
            let _ = tx.send(None);
        }
        self.q_input.clear();
        self.resume_busy();
    }

    pub(super) fn cycle_perm(&mut self, h: &Handles) {
        let next = match self.perm() {
            crate::agent::PERM_ASK => crate::agent::PERM_AUTO,
            crate::agent::PERM_AUTO => crate::agent::PERM_PLAN,
            _ => crate::agent::PERM_ASK,
        };
        self.set_perm(next, h);
    }

    /// Switch the permission mode and save it, so the next session starts in
    /// the same mode (like effort and the brief view).
    pub(super) fn set_perm(&mut self, p: u8, h: &Handles) {
        self.perm.store(p, Ordering::Relaxed);
        self.patch(ConfigPatch::Permission(crate::config::PermMode::from_flag(p)), h);
    }

    pub(super) fn perm(&self) -> u8 {
        self.perm.load(Ordering::Relaxed)
    }

    /// Arms — or fires — the Ctrl+C/Ctrl+D (and empty-composer Esc) quit. True
    /// means the app is quitting and the caller should stop handling the key.
    fn double_press_quit(&mut self) -> bool {
        let now = Instant::now();
        if let Some(t) = self.last_ctrl_c {
            if now.duration_since(t) < DOUBLE_PRESS_TIMEOUT {
                self.should_quit = true;
                return true;
            }
        }
        self.last_ctrl_c = Some(now);
        false
    }

    fn interrupt(&mut self, h: &Handles) {
        h.shared.cancel.store(true, Ordering::Relaxed);
        // The half-typed draft stays in the composer (it used to be queued,
        // which sent it as the next prompt the moment the turn ended), and
        // queued follow-ups are held until the user speaks again.
        self.queue_paused = true;
        self.clear_busy();
        // Clear the suggestion so the user sees the hint again.
        self.suggestion = None;
    }
}

/// Which family of key handling the current mode wants.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KeyMode {
    /// A masked password, an ask_user question or the provider wizard's
    /// typed step: every key goes to that prompt, even Shift+Tab and Ctrl+T.
    Capture,
    /// The approval prompt.
    Approval,
    /// `/config`, a picker, the theme or status-row picker: their own keys,
    /// after the global shortcuts.
    Panel,
    /// The agent is running; the composer still edits.
    Busy,
    Idle,
}

/// What `key_action` needs to know about the app, and nothing else — so the
/// whole key map is testable without building an `App`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct KeyCtx {
    pub mode: KeyMode,
    pub draft_empty: bool,
    /// The `/` palette has rows to pick from.
    pub slash_open: bool,
    /// The draft is a bare `/command` being typed (no space yet).
    pub slash_cmd: bool,
    /// The agent offered a next prompt (the dimmed hint).
    pub has_suggestion: bool,
    /// The approval prompt offers a "don't ask again" rule.
    pub has_rule: bool,
    /// The char before the cursor is a backslash (`\`+Enter is a newline).
    pub after_backslash: bool,
}

/// An answer to the approval prompt.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum ApprovalKey {
    Yes,
    No,
    /// Approve everything from now on (YOLO).
    Always,
    /// Don't ask again for the offered pattern.
    Rule,
    /// Deny and stop the turn.
    Stop,
}

/// An edit to the composer's draft. Busy and idle share every one of them.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum EditOp {
    Insert(char),
    /// Shift/Alt+Enter, Ctrl+J: a line break, unless it would split a word.
    Newline,
    /// Enter after a trailing backslash: the backslash becomes the break.
    BackslashNewline,
    CharLeft,
    CharRight,
    WordLeft,
    WordRight,
    LineStart,
    LineEnd,
    Backspace,
    /// Delete the char under the cursor (or the newline that ends the line).
    Delete,
    /// Kill the word before the cursor into the kill ring.
    KillWordBack,
    /// Kill the word after the cursor into the kill ring.
    KillWordForward,
    KillToLineEnd,
    KillToLineStart,
    Yank,
}

/// What a key asks the app to do.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum KeyAction {
    None,
    CyclePerm,
    ToggleThinking,
    Repaint,
    /// Hand the key to the current mode's own handler (prompts and panels).
    Delegate,
    Approve(ApprovalKey),
    /// Stop the running turn.
    Interrupt,
    /// Ctrl+C/Ctrl+D on an idle empty line, or Ctrl+C on any idle line:
    /// clear the line and arm the double-press quit (or fire it).
    QuitOrClear,
    /// Esc on an empty idle line: arm (or fire) the double-press quit.
    ArmQuit,
    /// Esc on an idle draft: drop it.
    ClearDraft,
    Edit(EditOp),
    /// Roll the transcript this many lines.
    Scroll(isize),
    Page { up: bool },
    /// Up/Down: the draft's rows, then the prompt history.
    HistOrRow { down: bool },
    /// Up/Down while the `/` palette is open: its highlight.
    PaletteMove { down: bool },
    /// Tab on a bare `/command`: fill in the palette's highlighted row.
    FillPalette,
    /// Tab on an empty line with a suggested prompt: take it.
    AcceptSuggestion,
    /// Tab: complete the `@path` at the cursor.
    Complete,
    /// Enter while idle: run the line (or the palette's pick).
    Submit,
    /// Enter while busy: queue the line for after the turn.
    Queue,
    /// Ctrl+V: attach the clipboard's image.
    PasteImage,
}

/// The whole key map as one pure function (pattern B): the global
/// shortcuts, the approval keys, and the composer — one editing path for
/// busy and idle, so they can't drift apart again (busy used to delete one
/// char on Alt/Ctrl+Backspace and ignore Delete entirely).
///
/// Global shortcuts first. Cycle the permission mode in any state, except
/// while a masked prompt or an ask_user question is capturing every key.
/// Shift+Tab is the primary binding: it arrives as BackTab on ANSI
/// terminals, or as Tab+SHIFT under the Kitty keyboard protocol (which
/// setup_terminal pushes) — so both spellings must be recognized, and
/// neither may fall through to Tab autocomplete. The Pi's framebuffer
/// console can't report Shift+Tab at all (its keymap has no shift binding
/// for Tab), so Ctrl+P is the console-safe alias. Ctrl+T toggles full
/// thinking/tool output vs brief summaries; Ctrl+L repaints in every mode
/// (advertised in /help; recovers from a desynced screen after e.g. a
/// background job wrote to the tty).
pub(super) fn key_action(ctx: KeyCtx, key: KeyEvent) -> KeyAction {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let ctrl_or_alt = key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT);
    let letter = |c: char| matches!(key.code, KeyCode::Char(k) if k.eq_ignore_ascii_case(&c));
    let capture = ctx.mode == KeyMode::Capture;

    let shift_tab = key.code == KeyCode::BackTab || (key.code == KeyCode::Tab && key.modifiers.contains(KeyModifiers::SHIFT));
    if !capture && (shift_tab || (ctrl && letter('p'))) {
        return KeyAction::CyclePerm;
    }
    if !capture && ctrl && letter('t') {
        return KeyAction::ToggleThinking;
    }
    if ctrl && letter('l') {
        return KeyAction::Repaint;
    }

    let busy = match ctx.mode {
        KeyMode::Capture | KeyMode::Panel => return KeyAction::Delegate,
        KeyMode::Approval => return approval_key(ctx, key),
        KeyMode::Busy => true,
        KeyMode::Idle => false,
    };

    // Esc / Ctrl+C / Ctrl+D. While busy they stop the turn. While idle
    // Ctrl+C/Ctrl+D quit on a double press — a single press clears the line
    // (draft text must not swallow it) and arms the timer — and Esc clears
    // the line, or with an empty composer arms the same quit. Ctrl+D keeps
    // its readline meaning (delete-char) while there is a draft, busy or
    // idle, as in a shell.
    if key.code == KeyCode::Esc {
        return if busy {
            KeyAction::Interrupt
        } else if ctx.draft_empty {
            KeyAction::ArmQuit
        } else {
            KeyAction::ClearDraft
        };
    }
    if ctrl && matches!(key.code, KeyCode::Char('c') | KeyCode::Char('d')) {
        return if key.code == KeyCode::Char('d') && !ctx.draft_empty {
            KeyAction::Edit(EditOp::Delete)
        } else if busy {
            KeyAction::Interrupt
        } else {
            KeyAction::QuitOrClear
        };
    }
    if let Some(op) = readline_op(key) {
        return KeyAction::Edit(op);
    }

    match key.code {
        // Ctrl+J is a literal line feed: a newline everywhere, including the
        // Pi's framebuffer console where Shift+Enter is plain Enter.
        KeyCode::Char('j') if ctrl => KeyAction::Edit(EditOp::Newline),
        KeyCode::Char('v') if ctrl => KeyAction::PasteImage,
        KeyCode::Char(c) if !ctrl => KeyAction::Edit(EditOp::Insert(caps_char(&key, c))),
        KeyCode::Char(_) => KeyAction::None,
        KeyCode::Tab if busy => KeyAction::None,
        KeyCode::Tab if ctx.slash_cmd => KeyAction::FillPalette,
        KeyCode::Tab if ctx.has_suggestion && ctx.draft_empty => KeyAction::AcceptSuggestion,
        KeyCode::Tab => KeyAction::Complete,
        // Alt+Backspace/Delete (what macOS and most terminals send) and
        // Ctrl+Backspace/Delete (where Alt is not the app's to take — on
        // Haiku Alt is the menu accelerator) delete a word, through the kill
        // ring, so a kill that was one word too many comes back with Ctrl+Y.
        KeyCode::Backspace => KeyAction::Edit(if ctrl_or_alt { EditOp::KillWordBack } else { EditOp::Backspace }),
        KeyCode::Delete => KeyAction::Edit(if ctrl_or_alt { EditOp::KillWordForward } else { EditOp::Delete }),
        // Modified arrows: Ctrl/Alt+←/→ move by word (Ctrl+←/→ is the word
        // move that survives Haiku's Terminal), Ctrl/Alt+↑/↓ roll the
        // transcript a few lines — the scroll gesture that works on every
        // terminal (any terminal without mouse capture sends no wheel
        // events).
        KeyCode::Left if ctrl_or_alt => KeyAction::Edit(EditOp::WordLeft),
        KeyCode::Right if ctrl_or_alt => KeyAction::Edit(EditOp::WordRight),
        KeyCode::Up if ctrl_or_alt => KeyAction::Scroll(-SCROLL_STEP),
        KeyCode::Down if ctrl_or_alt => KeyAction::Scroll(SCROLL_STEP),
        KeyCode::Left => KeyAction::Edit(EditOp::CharLeft),
        // Like Tab, → takes what is on offer: the highlighted `/` palette
        // entry, or the ghost suggestion on an empty line. With nothing on
        // offer it is plain cursor motion.
        KeyCode::Right if !busy && ctx.slash_cmd && ctx.slash_open => KeyAction::FillPalette,
        KeyCode::Right if !busy && ctx.has_suggestion && ctx.draft_empty => KeyAction::AcceptSuggestion,
        KeyCode::Right => KeyAction::Edit(EditOp::CharRight),
        KeyCode::Home => KeyAction::Edit(EditOp::LineStart),
        KeyCode::End => KeyAction::Edit(EditOp::LineEnd),
        // While the `/` palette is open, plain arrows pick its entry.
        KeyCode::Up | KeyCode::Down if ctx.slash_open => KeyAction::PaletteMove { down: key.code == KeyCode::Down },
        // Plain arrows move between the rows of a multi-line draft; on its
        // first/last row (and so always for a one-line draft) they walk the
        // prompt history, like a shell.
        KeyCode::Up => KeyAction::HistOrRow { down: false },
        KeyCode::Down => KeyAction::HistOrRow { down: true },
        // Shift/Alt+Enter, or Enter right after a trailing backslash (which
        // the newline replaces) — the spelling that works on the Pi's
        // framebuffer console, where Shift+Enter is plain Enter.
        KeyCode::Enter if key.modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::ALT) => KeyAction::Edit(EditOp::Newline),
        KeyCode::Enter if ctx.after_backslash => KeyAction::Edit(EditOp::BackslashNewline),
        KeyCode::Enter if busy => KeyAction::Queue,
        KeyCode::Enter => KeyAction::Submit,
        // Scroll the output transcript; the input field is untouched.
        KeyCode::PageUp => KeyAction::Page { up: true },
        KeyCode::PageDown => KeyAction::Page { up: false },
        _ => KeyAction::None,
    }
}

fn approval_key(ctx: KeyCtx, key: KeyEvent) -> KeyAction {
    let a = match key.code {
        KeyCode::Char('y') | KeyCode::Char('Y') => ApprovalKey::Yes,
        KeyCode::Char('n') | KeyCode::Char('N') => ApprovalKey::No,
        KeyCode::Char('a') | KeyCode::Char('A') => ApprovalKey::Always,
        KeyCode::Char('p') | KeyCode::Char('P') if ctx.has_rule => ApprovalKey::Rule,
        KeyCode::Esc => ApprovalKey::Stop,
        _ => return KeyAction::None,
    };
    KeyAction::Approve(a)
}

/// Readline / Emacs line editing: the shortcuts anyone who has spent time in
/// a shell or Emacs reaches for.
///
/// Ctrl+A/E jump to the start/end of the line, Ctrl+B/F move a char,
/// Ctrl+K/U kill to the end/start of the line, Ctrl+W (and Alt+Backspace)
/// kill the word before the cursor, Alt+D the word after it, Ctrl+Y yanks
/// the last kill back, Ctrl+H is a backspace, Alt+B/F move by word, and
/// Ctrl+D deletes the char under the cursor when the line isn't empty (an
/// empty line still arms/quits, as a bare shell prompt does — `key_action`
/// handles it before this).
///
/// The app's own Ctrl bindings are matched before this and win: Ctrl+C/D
/// (quit), Ctrl+J (newline), Ctrl+L (repaint), Ctrl+P (permissions), Ctrl+T
/// (brief) and Ctrl+V (paste image).
///
/// Where the keys go on the way in — the audit behind picking them, checked
/// against Haiku's Terminal (src/apps/terminal in the Haiku tree), macOS and
/// Linux:
/// - Ctrl+letter is a plain 0x01..0x1a byte, and Haiku's Terminal writes
///   every key it doesn't specially handle straight through
///   (TermViewStates::DefaultState::KeyDown), so it works there too. The
///   exceptions are Ctrl+H (0x08), Ctrl+I (0x09) and Ctrl+M (0x0d), which
///   *are* Backspace, Tab and Enter on the wire — crossterm reports 0x08 as
///   Ctrl+H, so it is a usable alias here, but it is never the only binding
///   for an action. Ctrl+S/Ctrl+Q are avoided: XOFF/XON on a Linux console
///   freeze the output. Ctrl+J reaches us as 0x0a, which crossterm maps to
///   Ctrl+J in raw mode (it is only Enter outside raw mode).
/// - Alt+letter is the fragile class. On Haiku it is B_COMMAND_KEY, i.e.
///   Terminal's *menu* accelerator — Alt+A/C/F/G/L/P/Q/T/V/W are Select all,
///   Copy, Find, Find next, Clear all, Print, Quit, New tab, Paste, Close —
///   and the menu wins over the view, so Alt+F (next word) can never reach
///   us there. It also arrives as ESC+letter only when Terminal's
///   Settings → "Use Option as Meta key" is on (macOS needs its Option-as-Meta
///   equivalent); otherwise it is not reported as a modified key at all.
///   Hence no action is Alt-only: Ctrl+W/Alt+Backspace (back a word),
///   Alt+B/F and Ctrl+←/→ (by word, and Haiku's Terminal encodes
///   modifiers on the arrows as xterm `ESC[1;<mod><letter>`), Ctrl+Y.
/// - Haiku's Terminal strips modifiers from Backspace and Delete
///   (B_BACKSPACE/B_DELETE are rewritten without `mod`), so Ctrl+Backspace
///   and Ctrl+Delete degrade to a plain char delete there (checked live in
///   the UTM VM). Alt+Backspace still deletes a word with "Use Option as
///   Meta key" off; Alt+D needs the meta option. Ctrl+W, Alt+Backspace and
///   Ctrl+←/→ are the Haiku-safe spellings. It also keeps Ctrl+Shift+↑/↓ and
///   Shift+PgUp/PgDn for scrolling itself.
/// - A multiplexer eats one of them: tmux's default prefix is Ctrl+B and
///   GNU screen's is Ctrl+A (a popular tmux setting too). Those two reach
///   the app only as the prefix; Ctrl+A-in-tmux users get Ctrl+E/Home and
///   the arrows (which is why the arrow motions stay bound).
/// - Ctrl+P is *not* readline's history-back here: it cycles permission
///   modes because the Pi's console can't report Shift+Tab. Ctrl+N is left
///   alone so history isn't half-bound; ↑/↓ do that.
///
/// Ctrl+<letter> arrives as Char with CONTROL under both legacy and the
/// Kitty protocol; Alt+<letter> as Char with ALT, which used to fall through
/// and type the bare letter.
fn readline_op(key: KeyEvent) -> Option<EditOp> {
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    let alt = key.modifiers.contains(KeyModifiers::ALT);
    Some(match key.code {
        KeyCode::Char('a') if ctrl => EditOp::LineStart,
        KeyCode::Char('e') if ctrl => EditOp::LineEnd,
        KeyCode::Char('b') if ctrl => EditOp::CharLeft,
        KeyCode::Char('f') if ctrl => EditOp::CharRight,
        KeyCode::Char('b') if alt => EditOp::WordLeft,
        KeyCode::Char('f') if alt => EditOp::WordRight,
        KeyCode::Char('h') if ctrl => EditOp::Backspace,
        KeyCode::Char('d') if ctrl => EditOp::Delete,
        KeyCode::Char('d') if alt => EditOp::KillWordForward,
        KeyCode::Char('k') if ctrl => EditOp::KillToLineEnd,
        KeyCode::Char('u') if ctrl => EditOp::KillToLineStart,
        KeyCode::Char('w') if ctrl => EditOp::KillWordBack,
        KeyCode::Char('y') if ctrl => EditOp::Yank,
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ctx(mode: KeyMode) -> KeyCtx {
        KeyCtx {
            mode,
            draft_empty: false,
            slash_open: false,
            slash_cmd: false,
            has_suggestion: false,
            has_rule: false,
            after_backslash: false,
        }
    }

    fn k(code: KeyCode, m: KeyModifiers) -> KeyEvent {
        KeyEvent::new(code, m)
    }

    const NONE: KeyModifiers = KeyModifiers::NONE;
    const CTRL: KeyModifiers = KeyModifiers::CONTROL;
    const ALT: KeyModifiers = KeyModifiers::ALT;
    const SHIFT: KeyModifiers = KeyModifiers::SHIFT;

    /// Busy and idle edit the draft identically: the busy composer used to
    /// delete one char on Alt/Ctrl+Backspace, and ignored Delete.
    #[test]
    fn busy_editing_is_idle_editing() {
        let keys = [
            k(KeyCode::Char('x'), NONE),
            k(KeyCode::Char('X'), SHIFT),
            k(KeyCode::Backspace, NONE),
            k(KeyCode::Backspace, ALT),
            k(KeyCode::Backspace, CTRL),
            k(KeyCode::Delete, NONE),
            k(KeyCode::Delete, ALT),
            k(KeyCode::Delete, CTRL),
            k(KeyCode::Left, NONE),
            k(KeyCode::Right, NONE),
            k(KeyCode::Left, ALT),
            k(KeyCode::Right, CTRL),
            k(KeyCode::Up, CTRL),
            k(KeyCode::Down, ALT),
            k(KeyCode::Up, NONE),
            k(KeyCode::Down, NONE),
            k(KeyCode::Home, NONE),
            k(KeyCode::End, NONE),
            k(KeyCode::PageUp, NONE),
            k(KeyCode::PageDown, NONE),
            k(KeyCode::Enter, SHIFT),
            k(KeyCode::Enter, ALT),
            k(KeyCode::Char('j'), CTRL),
            k(KeyCode::Char('v'), CTRL),
            k(KeyCode::Char('d'), CTRL),
        ];
        let readline = "aebfhkuwy".chars().map(|c| k(KeyCode::Char(c), CTRL)).chain("bfd".chars().map(|c| k(KeyCode::Char(c), ALT)));
        for key in keys.into_iter().chain(readline) {
            assert_eq!(key_action(ctx(KeyMode::Busy), key), key_action(ctx(KeyMode::Idle), key), "{key:?}");
        }
        assert_eq!(key_action(ctx(KeyMode::Busy), k(KeyCode::Backspace, ALT)), KeyAction::Edit(EditOp::KillWordBack));
        assert_eq!(key_action(ctx(KeyMode::Busy), k(KeyCode::Backspace, CTRL)), KeyAction::Edit(EditOp::KillWordBack));
        assert_eq!(key_action(ctx(KeyMode::Busy), k(KeyCode::Delete, NONE)), KeyAction::Edit(EditOp::Delete));
        assert_eq!(key_action(ctx(KeyMode::Busy), k(KeyCode::Delete, ALT)), KeyAction::Edit(EditOp::KillWordForward));
    }

    /// Where busy and idle part ways on purpose: Enter queues instead of
    /// running, Esc/Ctrl+C stop the turn instead of clearing or quitting.
    #[test]
    fn busy_and_idle_differ_only_in_what_ends_a_line() {
        let enter = k(KeyCode::Enter, NONE);
        assert_eq!(key_action(ctx(KeyMode::Busy), enter), KeyAction::Queue);
        assert_eq!(key_action(ctx(KeyMode::Idle), enter), KeyAction::Submit);
        let esc = k(KeyCode::Esc, NONE);
        assert_eq!(key_action(ctx(KeyMode::Busy), esc), KeyAction::Interrupt);
        assert_eq!(key_action(ctx(KeyMode::Idle), esc), KeyAction::ClearDraft);
        assert_eq!(key_action(KeyCtx { draft_empty: true, ..ctx(KeyMode::Idle) }, esc), KeyAction::ArmQuit);
        let ctrl_c = k(KeyCode::Char('c'), CTRL);
        assert_eq!(key_action(ctx(KeyMode::Busy), ctrl_c), KeyAction::Interrupt);
        assert_eq!(key_action(ctx(KeyMode::Idle), ctrl_c), KeyAction::QuitOrClear);
        // Ctrl+D is delete-char on a draft, the turn's stop / the quit on an empty line.
        let ctrl_d = k(KeyCode::Char('d'), CTRL);
        let empty = |m| KeyCtx { draft_empty: true, ..ctx(m) };
        assert_eq!(key_action(empty(KeyMode::Busy), ctrl_d), KeyAction::Interrupt);
        assert_eq!(key_action(empty(KeyMode::Idle), ctrl_d), KeyAction::QuitOrClear);
        // A trailing backslash turns Enter into a newline in both.
        for m in [KeyMode::Busy, KeyMode::Idle] {
            assert_eq!(key_action(KeyCtx { after_backslash: true, ..ctx(m) }, enter), KeyAction::Edit(EditOp::BackslashNewline));
        }
        // Tab completes only while idle.
        assert_eq!(key_action(ctx(KeyMode::Busy), k(KeyCode::Tab, NONE)), KeyAction::None);
    }

    #[test]
    fn global_shortcuts_skip_only_the_prompts_that_capture_every_key() {
        let cycle = [k(KeyCode::BackTab, SHIFT), k(KeyCode::Tab, SHIFT), k(KeyCode::Char('p'), CTRL), k(KeyCode::Char('P'), CTRL)];
        for m in [KeyMode::Approval, KeyMode::Panel, KeyMode::Busy, KeyMode::Idle] {
            for key in cycle {
                assert_eq!(key_action(ctx(m), key), KeyAction::CyclePerm, "{m:?} {key:?}");
            }
            assert_eq!(key_action(ctx(m), k(KeyCode::Char('t'), CTRL)), KeyAction::ToggleThinking);
        }
        for key in cycle {
            assert_eq!(key_action(ctx(KeyMode::Capture), key), KeyAction::Delegate, "{key:?}");
        }
        assert_eq!(key_action(ctx(KeyMode::Capture), k(KeyCode::Char('t'), CTRL)), KeyAction::Delegate);
        // Ctrl+L repaints everywhere, prompts included.
        for m in [KeyMode::Capture, KeyMode::Approval, KeyMode::Panel, KeyMode::Busy, KeyMode::Idle] {
            assert_eq!(key_action(ctx(m), k(KeyCode::Char('l'), CTRL)), KeyAction::Repaint);
        }
        // Everything else in a prompt or panel is the mode's own.
        assert_eq!(key_action(ctx(KeyMode::Panel), k(KeyCode::Char('x'), NONE)), KeyAction::Delegate);
    }

    #[test]
    fn approval_keys() {
        let a = |code, rule| key_action(KeyCtx { has_rule: rule, ..ctx(KeyMode::Approval) }, k(code, NONE));
        assert_eq!(a(KeyCode::Char('y'), false), KeyAction::Approve(ApprovalKey::Yes));
        assert_eq!(a(KeyCode::Char('N'), false), KeyAction::Approve(ApprovalKey::No));
        assert_eq!(a(KeyCode::Char('a'), false), KeyAction::Approve(ApprovalKey::Always));
        assert_eq!(a(KeyCode::Esc, false), KeyAction::Approve(ApprovalKey::Stop));
        // P only when a pattern is on offer.
        assert_eq!(a(KeyCode::Char('p'), false), KeyAction::None);
        assert_eq!(a(KeyCode::Char('p'), true), KeyAction::Approve(ApprovalKey::Rule));
        assert_eq!(a(KeyCode::Char('x'), true), KeyAction::None);
    }

    #[test]
    fn tab_fills_the_palette_takes_the_suggestion_or_completes_a_path() {
        let tab = k(KeyCode::Tab, NONE);
        let idle = ctx(KeyMode::Idle);
        assert_eq!(key_action(KeyCtx { slash_cmd: true, ..idle }, tab), KeyAction::FillPalette);
        assert_eq!(key_action(KeyCtx { has_suggestion: true, draft_empty: true, ..idle }, tab), KeyAction::AcceptSuggestion);
        // With a draft, the suggestion waits and Tab completes the @path.
        assert_eq!(key_action(KeyCtx { has_suggestion: true, ..idle }, tab), KeyAction::Complete);
        assert_eq!(key_action(idle, tab), KeyAction::Complete);
    }

    #[test]
    fn right_takes_what_is_on_offer_like_tab() {
        let right = k(KeyCode::Right, NONE);
        let idle = ctx(KeyMode::Idle);
        assert_eq!(key_action(KeyCtx { slash_cmd: true, slash_open: true, ..idle }, right), KeyAction::FillPalette);
        assert_eq!(key_action(KeyCtx { has_suggestion: true, draft_empty: true, ..idle }, right), KeyAction::AcceptSuggestion);
        // Nothing on offer (or a `/word` matching no command): cursor motion.
        assert_eq!(key_action(KeyCtx { slash_cmd: true, ..idle }, right), KeyAction::Edit(EditOp::CharRight));
        assert_eq!(key_action(KeyCtx { has_suggestion: true, ..idle }, right), KeyAction::Edit(EditOp::CharRight));
        // While busy → only moves the cursor.
        let busy = KeyCtx { has_suggestion: true, draft_empty: true, ..ctx(KeyMode::Busy) };
        assert_eq!(key_action(busy, right), KeyAction::Edit(EditOp::CharRight));
    }

    #[test]
    fn arrows_pick_the_palette_row_while_it_is_open() {
        let open = KeyCtx { slash_open: true, ..ctx(KeyMode::Idle) };
        assert_eq!(key_action(open, k(KeyCode::Up, NONE)), KeyAction::PaletteMove { down: false });
        assert_eq!(key_action(open, k(KeyCode::Down, NONE)), KeyAction::PaletteMove { down: true });
        // Modified arrows still scroll the transcript.
        assert_eq!(key_action(open, k(KeyCode::Up, CTRL)), KeyAction::Scroll(-SCROLL_STEP));
        assert_eq!(key_action(ctx(KeyMode::Idle), k(KeyCode::Up, NONE)), KeyAction::HistOrRow { down: false });
    }

    #[test]
    fn unbound_control_chords_type_nothing() {
        // Ctrl+N, Ctrl+Q, Ctrl+S: no binding, and never the bare letter.
        for c in ['n', 'q', 's', 'x'] {
            assert_eq!(key_action(ctx(KeyMode::Idle), k(KeyCode::Char(c), CTRL)), KeyAction::None, "{c}");
        }
        // An Alt+letter with no readline meaning types the letter.
        assert_eq!(key_action(ctx(KeyMode::Idle), k(KeyCode::Char('x'), ALT)), KeyAction::Edit(EditOp::Insert('x')));
    }
}
