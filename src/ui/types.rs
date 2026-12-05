//! UI types: glyphs, line kinds, modes, pickers, and config snapshots.

use ratatui::crossterm::event::{KeyCode, KeyEvent};
use ratatui::style::Color;
use crate::config::AuthMethod;
use std::time::Duration;

pub const SPIN_U: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
pub const SPIN_A: [&str; 4] = ["|", "/", "-", "\\"];
pub const MAX_TRANSCRIPT: usize = 4000;

#[derive(Clone, Copy, PartialEq)]
pub enum CursorKind {
    Caret,   // hardware caret
    Reverse, // reverse-video over the char (Claude-style)
    Block,   // a solid ▒/# block (Apple ][ / DOS)
}

#[derive(Clone, Copy, PartialEq, Debug)]
pub enum Kind {
    User,
    Assistant,
    Reasoning,
    Tool,
    ToolResult,
    ToolErr,
    DiffAdd,
    DiffDel,
    DiffCtx,
    Notice,
    ErrorK,
    /// A deliberate blank separator line between transcript blocks.
    Blank,
    #[allow(dead_code)] Code,
    #[allow(dead_code)] Heading,
    #[allow(dead_code)] Banner,
    #[allow(dead_code)] BannerDim,
    /// Placeholder for the launch banner; expanded at the current width on
    /// every render so it reflows when the terminal is resized.
    BannerBlock,
    /// Tool-work progress note; styled like a notice, hidden in brief view.
    Progress,
}

/// Glyphs vary by terminal: the Pi's framebuffer console (TERM=linux) lacks
/// the fancy Unicode used over SSH, so we fall back to ASCII there.
#[derive(Clone, Copy)]
pub struct Glyphs {
    pub user: &'static str,
    pub assistant: &'static str,
    pub tool: &'static str,
    pub result: &'static str,
    pub error: &'static str,
    pub prompt: &'static str,
    pub rounded: bool,
}

pub const GLYPHS_U: Glyphs = Glyphs {
    user: "❯ ",
    assistant: "● ",
    // ⏺ and ⎿ are missing from DejaVu Sans Mono (the font that draws box
    // characters correctly in Haiku Terminal) and show as tofu; ◉ and └ aren't.
    tool: "◉ ",
    result: "└ ",
    error: "✗ ",
    prompt: "❯ ",
    rounded: true,
};
pub const GLYPHS_A: Glyphs = Glyphs {
    user: "> ",
    assistant: "* ",
    tool: "* ",
    result: "> ",
    error: "x ",
    prompt: "> ",
    rounded: false,
};

/// What this terminal can display and report, worked out once at startup
/// (pattern D) instead of re-reading TERM/COLORTERM wherever a frame, a theme
/// switch or a progress bar needed to know. Tests build one explicitly, so
/// the UI never depends on the environment it happens to run in.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct TermCaps {
    /// ASCII glyphs and frames instead of Unicode: dumb terminals, or forced
    /// with HAIKUCODE_ASCII=1 (HAIKUCODE_UNICODE=1 forces Unicode). TERM=linux
    /// stays Unicode: the framebuffer console renders the glyphs we use at
    /// single-cell width (set HAIKUCODE_ASCII=1 on consoles whose font
    /// doesn't cover them).
    pub ascii: bool,
    /// Every glyph is drawn in one cell (ASCII mode, or the Linux framebuffer
    /// console), so wide chars must be replaced before they desync the grid.
    pub single_width: bool,
    /// Only the 16 ANSI colors: the Pi's console ignores an `Rgb` escape and
    /// keeps whatever color was last set, so themes are snapped to ANSI.
    pub colors16: bool,
    /// Capture the mouse (see `want_mouse_capture`).
    pub mouse: bool,
    /// The terminal answered the Kitty keyboard-protocol probe, so modified
    /// keys arrive unambiguously. Only the terminal can say: `setup_terminal`
    /// fills it in; `from_env` leaves it false.
    pub kitty_keys: bool,
    /// The Unicode logo may use `▀`/`▄` half blocks (the platform table's
    /// call: Haiku Terminal's font smears them).
    pub half_blocks: bool,
    /// Clear the screen when leaving: the same terminals that get the ASCII
    /// fallback (a bare console), where the alternate screen can't be relied
    /// on to restore what was there.
    pub clear_on_exit: bool,
}

impl TermCaps {
    /// Build from an environment lookup (`std::env::var` in the app, a map in
    /// tests) and the OS.
    pub fn from_env(get: impl Fn(&str) -> Option<String>, os: crate::platform::Os) -> TermCaps {
        let term = get("TERM");
        let term = term.as_deref();
        let ascii = if get("HAIKUCODE_UNICODE").is_some() {
            false
        } else if get("HAIKUCODE_ASCII").is_some() {
            true
        } else {
            matches!(term, Some("dumb" | "vt100" | "") | None)
        };
        // COLORTERM=truecolor or 24bit means true color support, whatever TERM says.
        let truecolor = matches!(get("COLORTERM").as_deref(), Some("truecolor" | "24bit"));
        TermCaps {
            ascii,
            single_width: ascii || term == Some("linux"),
            colors16: !truecolor && matches!(term, Some("linux" | "dumb" | "vt100")),
            mouse: want_mouse_capture(get("HAIKUCODE_MOUSE").as_deref()),
            kitty_keys: false,
            half_blocks: crate::platform::caps(os).half_blocks,
            clear_on_exit: ascii,
        }
    }

    /// This process's terminal.
    pub fn detect() -> TermCaps {
        TermCaps::from_env(|k| std::env::var(k).ok(), crate::platform::CURRENT)
    }
}

/// Capture wheel events by default in every terminal, including Warp, so the
/// terminal cannot translate them into Up/Down keys that navigate input history.
/// Explicit HAIKUCODE_MOUSE=0/false/off/no opts out of application mouse handling.
pub fn want_mouse_capture(override_env: Option<&str>) -> bool {
    match override_env.map(str::to_ascii_lowercase).as_deref() {
        Some("1") | Some("true") | Some("on") | Some("yes") => true,
        Some("0") | Some("false") | Some("off") | Some("no") => false,
        _ => true,
    }
}

/// Slash commands: name, aliases, and the one-line description shown in the
/// `/` palette. The palette lists the names; `parse_command` resolves a name
/// or an alias through this table, so a command can't run without a row
/// here, nor have a row without running.
pub const SLASH_COMMANDS: &[(&str, &[&str], &str)] = &[
    ("/model", &[], "pick a model from the provider's list"),
    ("/new", &[], "start a new session (the current one stays saved)"),
    ("/config", &[], "settings: provider, model, key, reasoning, …"),
    ("/provider", &[], "set up a provider: pick it, sign in (API key or subscription), choose the model"),
    ("/compact", &[], "summarize older turns to free context"),
    ("/effort", &[], "reasoning effort: auto, off, low, medium, high, xhigh, max"),
    ("/reset", &[], "clear conversation context"),
    ("/yolo", &["/auto"], "toggle YOLO mode: approve everything (also /auto)"),
    ("/mcp", &[], "MCP servers: pick one to sign in, reconnect, approve…"),
    ("/memory", &[], "show persistent memory"),
    ("/theme", &[], "open the theme picker"),
    ("/statusline", &[], "choose and order the status bar's items"),
    ("/init", &[], "summarize this project into HAIKUCODE.md"),
    ("/diff", &[], "show what changed since this session started"),
    ("/undo", &[], "revert the last haikucode checkpoint commit"),
    ("/rewind", &[], "pick an earlier prompt: undo haikucode's edits since then and resume from there"),
    ("/resume", &[], "switch to another saved session in this directory"),
    ("/rename", &[], "name this session: /rename <name>"),
    ("/fork", &[], "carry on in a copy of this conversation (the original stays)"),
    ("/export", &[], "save the conversation as Markdown: /export [--all] [file]"),
    ("/sessions", &[], "list saved sessions; /sessions delete <id|name>"),
    ("/review", &[], "review the working tree / branch changes"),
    ("/status", &[], "model, cwd, git, permissions, context, cost"),
    ("/cost", &[], "session token usage and cost"),
    ("/permissions", &["/perms"], "list / allow / deny permission rules"),
    ("/hooks", &[], "list configured lifecycle hooks"),
    ("/trust", &[], "enable this repo's hooks and allow rules (/trust off turns them off)"),
    ("/commands", &["/skills"], "reload and list custom slash commands"),
    ("/thinking", &[], "toggle full thinking + tool output vs thoughts and live status (Ctrl+T)"),
    ("/clear", &[], "clear the screen transcript"),
    ("/update", &[], "install the latest Haiku Code release from GitHub"),
    ("/help", &[], "show help"),
    ("/exit", &["/quit", "/q"], "quit Haiku Code"),
];

/// Most suggestions shown under the composer for a `/` prefix.
pub const MAX_SUGGEST: usize = 8;
/// Window within which a second Ctrl+C/Ctrl+D exits (Claude Code style).
pub const DOUBLE_PRESS_TIMEOUT: Duration = Duration::from_secs(2);

/// Each slash command's options, as the full text they complete to. Shown in
/// the palette once a command and a space are typed (and listed by commands
/// run bare); an entry ending in a space still needs an argument, so picking
/// it fills the line instead of running it.
pub const SLASH_OPTIONS: &[(&str, &str)] = &[
    ("/provider list", "list every provider and how it signs in"),
    ("/provider add ", "add one: /provider add <name> <base_url> <model>"),
    ("/provider remove ", "forget a custom provider, its key and sign-in: /provider remove <name>"),
    ("/provider edit ", "edit a custom server: /provider edit <name> (active server if omitted)"),
    ("/effort auto", "send nothing: the model's own default"),
    ("/effort off", "no reasoning (or the provider's lowest)"),
    ("/effort low", "quick, light reasoning"),
    ("/effort medium", "balanced"),
    ("/effort high", "thorough"),
    ("/effort xhigh", "deeper; high where the provider stops there"),
    ("/effort max", "deepest; high/xhigh where the provider stops there"),
    ("/permissions list", "show the allow / deny rules in force"),
    ("/permissions allow ", "<rule> never ask, e.g. bash(cargo test:*)"),
    ("/permissions deny ", "<rule> always refuse, e.g. bash(rm:*)"),
    ("/permissions remove ", "<rule> drop a rule from the settings files"),
    ("/permissions reload", "re-read the settings files"),
    ("/yolo on", "approve everything"),
    ("/yolo off", "back to asking before edits"),
    ("/statusline reset", "back to the default status bar"),
    ("/statusline ", "<items…> set them in order, e.g. model git ctx time"),
    ("/thinking full", "show reasoning, tool output and diffs"),
    ("/thinking brief", "thinking summaries + current action (live only)"),
    ("/mcp approve ", "<server> trust a project's MCP server"),
    ("/mcp deny ", "<server> refuse a project's MCP server"),
    ("/mcp login ", "<server> sign in to a server that needs OAuth"),
    ("/mcp logout ", "<server> forget a server's login"),
    ("/mcp reconnect ", "<server> connect to a server again"),
    ("/sessions delete ", "<id|name> delete a saved session"),
    ("/export --all", "include haikucode's system/context messages"),
    ("/export ", "<file> write to this path (default: a file in this directory)"),
    ("/rename ", "<name> name this session"),
    ("/resume ", "<id|name> switch straight to that session"),
    ("/model ", "<model id> switch without the picker"),
    ("/review ", "<base> branch to review against (default main/master)"),
    ("/compact ", "<focus> what the summary should keep"),
    ("/update --force", "reinstall the latest release even if it's this version"),
];

/// `SLASH_OPTIONS` for one command (`/effort`), for listing when it runs bare.
pub fn options_of(cmd: &str) -> impl Iterator<Item = (&'static str, &'static str)> + '_ {
    SLASH_OPTIONS
        .iter()
        .copied()
        .filter(move |(o, _)| o.strip_prefix(cmd).is_some_and(|r| r.starts_with(' ')))
}

/// A row of the `/config` panel. The panel's cursor is a position in
/// `SettingRow::ALL`; everything about a row (label, value, what Enter does)
/// matches on this, never on a bare row number.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SettingRow {
    Provider,
    SignIn,
    BaseUrl,
    Model,
    ApiKey,
    Reasoning,
    Permissions,
    AutoCommit,
    Theme,
    ContextWindow,
    MaxToolCalls,
    PriceCurrency,
}

impl SettingRow {
    /// The rows in display order. Sign-in sits right under the provider it
    /// belongs to.
    pub const ALL: [SettingRow; 12] = [
        SettingRow::Provider,
        SettingRow::SignIn,
        SettingRow::BaseUrl,
        SettingRow::Model,
        SettingRow::ApiKey,
        SettingRow::Reasoning,
        SettingRow::Permissions,
        SettingRow::AutoCommit,
        SettingRow::Theme,
        SettingRow::ContextWindow,
        SettingRow::MaxToolCalls,
        SettingRow::PriceCurrency,
    ];

    pub const fn label(self) -> &'static str {
        match self {
            SettingRow::Provider => "provider",
            SettingRow::SignIn => "sign in",
            SettingRow::BaseUrl => "base url",
            SettingRow::Model => "model",
            SettingRow::ApiKey => "api key",
            SettingRow::Reasoning => "reasoning",
            SettingRow::Permissions => "permissions",
            SettingRow::AutoCommit => "auto-commit",
            SettingRow::Theme => "theme",
            SettingRow::ContextWindow => "context window",
            SettingRow::MaxToolCalls => "max tool calls",
            SettingRow::PriceCurrency => "price currency",
        }
    }

    /// The row at a cursor position (clamped, so a stale cursor can't panic).
    pub fn at(cursor: usize) -> SettingRow {
        SettingRow::ALL[cursor.min(SettingRow::ALL.len() - 1)]
    }
}

#[derive(Clone, Copy)]
pub enum BannerColor {
    /// A fixed color (no palette reactivity).
    #[allow(dead_code)] Fixed(Color),
    /// Rainbow art row: uses `palette.mono_banner` when set, else
    /// the Apple rainbow at the given index; `true` for a half-block row,
    /// whose lower halves take the next index's color.
    Rainbow(usize, bool),
    /// Uses `palette.accent`.
    Accent,
}

pub struct TLine {
    pub kind: Kind,
    pub text: String,
    /// First line of a block — shows the glyph; later lines align under it.
    pub lead: bool,
    /// Optional per-line fg override that resolves against the current palette.
    /// Banner colors are deferred so theme switches update the logo in real time.
    pub color: Option<BannerColor>,
}

#[derive(Clone, PartialEq, Debug)]
pub enum Mode {
    Idle,
    Busy,
    Approval(String),
    /// Interactive theme picker (`/theme` with no argument). `cursor` is the
    /// highlighted theme index; `prev` is the theme to restore if cancelled.
    ThemeSelect { cursor: usize, prev: String },
    /// The `/statusline` picker: every segment with whether it's shown, in
    /// display order. The status row previews it live; Esc leaves the saved
    /// row as it was.
    StatuslineSelect { cursor: usize, items: Vec<(String, bool)> },
    /// Masked sudo password entry, requested by the askpass helper. `prompt` is
    /// the text sudo asked with (e.g. "[sudo] password for user:").
    Password { prompt: String },
    /// The ask_user tool: a visible one-line answer to the agent's question.
    Question { prompt: String },
    /// The `/config` panel. `cursor` is a position in `SettingRow::ALL`;
    /// `edit` holds the text buffer while a free-text row (base url, model,
    /// api key, context window, max tool calls) is being edited.
    Settings { cursor: usize, edit: Option<String> },
    /// A generic selection list (state lives in `App::picker`): cursor +
    /// type-to-filter, used by `/model` for the fetched model list.
    Select,
    /// A typed answer in the `/provider` wizard (state in `App::wizard`).
    ProviderInput { step: ProviderStep },
}

/// The `/provider` wizard's typed steps, in order for a new provider; a
/// preset or saved provider without a key only asks for the key.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ProviderStep {
    Name,
    BaseUrl,
    ApiKey,
    Model,
}

/// One row of the `/provider` wizard's sign-in step.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AuthChoice {
    /// Keep what's saved for this method (a key, a sign-in).
    Keep(AuthMethod),
    /// Type a new key for an API-key or coding-plan method.
    EnterKey(AuthMethod),
    /// Sign in with the subscription in the browser.
    SignIn,
    /// Forget the subscription sign-in.
    SignOut,
    /// A keyless server.
    NoKey,
}

/// Which provider the `/provider` wizard is setting up.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DraftKind {
    /// A known provider (a preset or a saved custom one): sign-in and model.
    #[default]
    Preset,
    /// A new custom provider: name, address, sign-in and model.
    NewCustom,
    /// A saved custom provider: keeps its name, starts at its address.
    EditCustom,
}

impl DraftKind {
    /// Adding or editing a custom provider (it has name/address steps).
    pub fn custom(self) -> bool {
        self != DraftKind::Preset
    }
}

/// What committing the wizard does to the provider's saved API key.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum KeyEdit {
    /// Leave it as it is.
    #[default]
    Keep,
    /// Save this key.
    Set(String),
    /// Remove it (No key on a server that had one).
    Clear,
}

/// Where the wizard is, between its typed and picked steps.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum DraftPhase {
    /// Asking the user (a typed step or a picker).
    #[default]
    Collecting,
    /// A browser sign-in is in flight.
    SigningIn,
    /// Set up and switched; waiting on the server's model list.
    WaitingModels,
}

/// What the `/provider` wizard has collected so far.
#[derive(Clone, Debug, Default)]
pub struct ProviderDraft {
    pub kind: DraftKind,
    pub phase: DraftPhase,
    pub key: KeyEdit,
    pub name: String,
    pub base_url: String,
    pub model: String,
    /// The sign-in method chosen.
    pub method: AuthMethod,
    /// The sign-in step's rows, parallel to its picker's items.
    pub choices: Vec<AuthChoice>,
    /// Why the last answer was refused, shown under the prompt.
    pub error: Option<String>,
}

/// What committing a `Select` picker entry does.
#[derive(Clone, Copy)]
pub enum PickAction {
    /// Switch model to the chosen id.
    #[allow(dead_code)] Model,
    /// Rewind to before the chosen prompt ("N. preview").
    Rewind,
    /// Switch to the chosen session ("id  label · …").
    Resume,
    /// `/provider`: switch to the chosen provider, or start adding one.
    Provider,
    /// `/provider`'s sign-in step: an index into `ProviderDraft::choices`.
    Auth,
    /// `/mcp`: a server (an index into `App::mcp_rows`).
    McpServer,
    /// `/mcp`'s second step: an action for the server picked.
    McpAction,
}

/// State for `Mode::Select`: a filterable, scrollable list of choices.
pub struct Picker {
    pub title: String,
    pub items: Vec<String>,
    /// Item highlighted as the current value (shown with a marker).
    pub current: Option<usize>,
    pub filter: String,
    /// Cursor within the *filtered* view.
    pub cursor: usize,
    pub scroll: usize,
    pub action: PickAction,
    /// A line under the title (what this step is for), if any.
    pub hint: Option<String>,
}

/// Visible rows of a Select picker before it scrolls.
pub const PICKER_VISIBLE: usize = 8;

impl Picker {
    /// Indices of items matching the filter (case-insensitive substring).
    pub fn filtered(&self) -> Vec<usize> {
        if self.filter.is_empty() {
            return (0..self.items.len()).collect();
        }
        let f = self.filter.to_lowercase();
        (0..self.items.len())
            .filter(|&i| self.items[i].to_lowercase().contains(&f))
            .collect()
    }

    /// Keep the cursor inside the filtered list and the scroll window.
    pub fn clamp(&mut self, filtered_len: usize) {
        if filtered_len == 0 {
            self.cursor = 0;
            self.scroll = 0;
            return;
        }
        self.cursor = self.cursor.min(filtered_len - 1);
        if self.cursor < self.scroll {
            self.scroll = self.cursor;
        } else if self.cursor >= self.scroll + PICKER_VISIBLE {
            self.scroll = self.cursor + 1 - PICKER_VISIBLE;
        }
    }

    /// Move the highlight `delta` rows through the *filtered* view, clamping at
    /// both ends and scrolling the window along. Shared by the arrow keys and
    /// the Ctrl+j/k aliases in the picker key handler.
    pub fn step(&mut self, delta: isize) {
        let len = self.filtered().len();
        if len == 0 {
            self.cursor = 0;
            self.scroll = 0;
            return;
        }
        self.cursor = (self.cursor as isize + delta).clamp(0, len as isize - 1) as usize;
        self.clamp(len);
    }
}

/// What the UI starts from that isn't a setting: the terminal's capabilities
/// and the shared permission flag. Everything else (model, theme, window,
/// brief view, status row) is read from `settings`.
pub struct UiConfig {
    pub term: TermCaps,
    pub perm: std::sync::Arc<std::sync::atomic::AtomicU8>,
    /// The UI's copy of the config; every change goes through `App::patch`.
    pub settings: crate::config::Config,
}

/// Apply Caps Lock to a typed character. Under the Kitty keyboard protocol
/// (pushed in setup_terminal) the terminal reports the BASE key — 'a' even
/// with Caps Lock on — plus a CAPS_LOCK state flag, leaving case to the app.
/// Caps alone uppercases letters; Caps+Shift lowercases them, like a real
/// keyboard. Legacy terminals pre-shift the char and set no state flag, so
/// this is a no-op there.
pub fn caps_char(key: &KeyEvent, c: char) -> char {
    use ratatui::crossterm::event::KeyEventState;
    if !key.state.contains(KeyEventState::CAPS_LOCK) || !c.is_alphabetic() {
        return c;
    }
    let mapped: Vec<char> = if key.modifiers.contains(ratatui::crossterm::event::KeyModifiers::SHIFT) {
        c.to_lowercase().collect()
    } else {
        c.to_uppercase().collect()
    };
    if mapped.len() == 1 {
        mapped[0]
    } else {
        c
    }
}

/// How far a key moves the `Picker` highlight, or `None` if it isn't a
/// movement key and should be handled as filter input instead.
///
/// Plain arrows always work; `Ctrl+j`/`Ctrl+k` are the vi-style aliases, and
/// the bare `j`/`k` characters deliberately stay out of it because the list is
/// type-to-filter. PageUp/PageDown jump a whole visible window.
pub fn picker_step_for_key(key: &KeyEvent) -> Option<isize> {
    use ratatui::crossterm::event::KeyModifiers;
    let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
    match key.code {
        KeyCode::Up => Some(-1),
        KeyCode::Down => Some(1),
        KeyCode::Char('k') if ctrl => Some(-1),
        KeyCode::Char('j') if ctrl => Some(1),
        KeyCode::PageUp => Some(-(PICKER_VISIBLE as isize)),
        KeyCode::PageDown => Some(PICKER_VISIBLE as isize),
        _ => None,
    }
}

#[cfg(test)]
mod picker_tests {
    use super::*;
    use ratatui::crossterm::event::{KeyEvent, KeyModifiers};

    fn picker(n: usize) -> Picker {
        Picker {
            title: String::new(),
            items: (0..n).map(|i| format!("m{i}")).collect(),
            current: None,
            filter: String::new(),
            cursor: 0,
            scroll: 0,
            action: PickAction::Model,
            hint: None,
        }
    }

    fn env<'a>(vars: &'a [(&'a str, &'a str)]) -> impl Fn(&str) -> Option<String> + 'a {
        move |k| vars.iter().find(|(n, _)| *n == k).map(|(_, v)| v.to_string())
    }

    #[test]
    fn term_caps_come_from_the_environment_once() {
        use crate::platform::Os;
        let xterm = TermCaps::from_env(env(&[("TERM", "xterm-256color")]), Os::Linux);
        assert!(!xterm.ascii && !xterm.single_width && !xterm.colors16 && xterm.mouse && !xterm.clear_on_exit);
        assert!(xterm.half_blocks && !xterm.kitty_keys);

        // The Pi's framebuffer console: Unicode glyphs, one cell each, 16 colors.
        let console = TermCaps::from_env(env(&[("TERM", "linux")]), Os::Linux);
        assert!(!console.ascii && console.single_width && console.colors16);
        let truecolor = TermCaps::from_env(env(&[("TERM", "linux"), ("COLORTERM", "truecolor")]), Os::Linux);
        assert!(!truecolor.colors16);

        // No TERM at all, or a dumb one: ASCII, and the screen is cleared on exit.
        for vars in [&[][..], &[("TERM", "dumb")][..], &[("TERM", "vt100")][..], &[("TERM", "")][..]] {
            let c = TermCaps::from_env(env(vars), Os::Mac);
            assert!(c.ascii && c.single_width && c.clear_on_exit, "{vars:?}");
        }
        // The overrides, Unicode winning over ASCII.
        assert!(TermCaps::from_env(env(&[("TERM", "xterm"), ("HAIKUCODE_ASCII", "1")]), Os::Mac).ascii);
        assert!(!TermCaps::from_env(env(&[("HAIKUCODE_UNICODE", "1"), ("HAIKUCODE_ASCII", "1")]), Os::Mac).ascii);
        assert!(!TermCaps::from_env(env(&[("TERM", "xterm"), ("HAIKUCODE_MOUSE", "off")]), Os::Mac).mouse);
        // Half blocks are the platform's call.
        assert!(!TermCaps::from_env(env(&[("TERM", "xterm")]), Os::Haiku).half_blocks);
    }

    #[test]
    fn every_setting_row_is_listed_once_with_its_own_label() {
        let labels: Vec<&str> = SettingRow::ALL.iter().map(|r| r.label()).collect();
        let mut unique = labels.clone();
        unique.sort();
        unique.dedup();
        assert_eq!(unique.len(), labels.len(), "{labels:?}");
        // Sign-in right under the provider it belongs to.
        assert_eq!(&SettingRow::ALL[..2], &[SettingRow::Provider, SettingRow::SignIn]);
        assert_eq!(SettingRow::at(99), SettingRow::PriceCurrency);
    }

    #[test]
    fn only_custom_drafts_have_name_and_address_steps() {
        assert!(!DraftKind::Preset.custom());
        assert!(DraftKind::NewCustom.custom() && DraftKind::EditCustom.custom());
    }

    #[test]
    fn plain_arrows_move_the_cursor() {
        let mut p = picker(5);
        p.step(picker_step_for_key(&KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)).unwrap());
        assert_eq!(p.cursor, 1);
        p.step(picker_step_for_key(&KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)).unwrap());
        assert_eq!(p.cursor, 0);
    }

    #[test]
    fn plain_arrows_clamp_at_both_ends() {
        let mut p = picker(3);
        for _ in 0..5 {
            p.step(picker_step_for_key(&KeyEvent::new(KeyCode::Down, KeyModifiers::NONE)).unwrap());
        }
        assert_eq!(p.cursor, 2);
        for _ in 0..5 {
            p.step(picker_step_for_key(&KeyEvent::new(KeyCode::Up, KeyModifiers::NONE)).unwrap());
        }
        assert_eq!(p.cursor, 0);
    }

    #[test]
    fn ctrl_j_k_alias_the_arrows_but_bare_j_k_are_filter_input() {
        assert_eq!(
            picker_step_for_key(&KeyEvent::new(KeyCode::Char('j'), KeyModifiers::CONTROL)),
            Some(1)
        );
        assert_eq!(
            picker_step_for_key(&KeyEvent::new(KeyCode::Char('k'), KeyModifiers::CONTROL)),
            Some(-1)
        );
        assert_eq!(
            picker_step_for_key(&KeyEvent::new(KeyCode::Char('j'), KeyModifiers::NONE)),
            None
        );
        assert_eq!(
            picker_step_for_key(&KeyEvent::new(KeyCode::Char('k'), KeyModifiers::NONE)),
            None
        );
    }

    #[test]
    fn movement_respects_the_filter_and_scrolls() {
        let mut p = picker(20);
        p.filter = "m1".into(); // m1, m10..m19 => 11 rows
        assert_eq!(p.filtered().len(), 11);
        p.step(8);
        assert_eq!(p.cursor, 8);
        assert_eq!(p.scroll, 1, "cursor past the window scrolls the view");
        p.step(100);
        assert_eq!(p.cursor, 10);
        assert_eq!(p.scroll + PICKER_VISIBLE, 11);
        p.filter = "nope".into();
        p.step(1);
        assert_eq!((p.cursor, p.scroll), (0, 0), "empty filter list is safe");
    }
}
