//! Standalone UI helpers: formatting, path utilities, attachment expansion,
//! transcript line rendering, and terminal-width queries.

use super::palette::{self, Palette};
use super::types::{BannerColor, Glyphs, Kind, TermCaps};
use ratatui::layout::Rect;
use ratatui::style::{Color, Style};
use ratatui::text::{Line, Span};

pub use super::markdown::render_message;

pub fn perm_name(p: u8) -> &'static str {
    match p {
        crate::agent::PERM_AUTO => "yolo",
        crate::agent::PERM_PLAN => "plan",
        _ => "ask",
    }
}

/// Whether the terminal on stdin has hung up (its window closed, or the ssh
/// session behind it dropped).
#[cfg(target_os = "haiku")]
pub fn tty_hung_up() -> bool {
    let mut fd = libc::pollfd { fd: 0, events: libc::POLLIN, revents: 0 };
    let n = unsafe { libc::poll(&mut fd, 1, 0) };
    n > 0 && fd.revents & (libc::POLLHUP | libc::POLLERR | libc::POLLNVAL) != 0
}

/// Inset a rect by one column on each side for a small left/right margin.
pub fn pad1(r: Rect) -> Rect {
    Rect { x: r.x + 1, width: r.width.saturating_sub(2), ..r }
}

/// A solid mini progress bar. At normal usage it's the theme `accent`, then
/// escalates to amber → red as context fills, so it both matches the theme and
/// still warns. The empty track is a dimmed shade of the fill's hue, so the bar
/// reads as one element. On a 16-color terminal the amber/red and the track are
/// named ANSI colors instead: an RGB would be emitted as an escape sequence the
/// console ignores, leaving the bar in whatever color was last set.
pub fn bar(frac: f64, width: usize, accent: Color, sixteen: bool) -> Vec<Span<'static>> {
    let frac = frac.clamp(0.0, 1.0);
    let filled = (frac * width as f64).round() as usize;
    let fill = if frac < 0.8 {
        accent
    } else if frac < 0.95 {
        if sixteen {
            Color::Yellow
        } else {
            Color::Rgb(220, 190, 50)
        }
    } else if sixteen {
        Color::Red
    } else {
        Color::Rgb(220, 70, 70)
    };
    let track = if sixteen { Color::Black } else { track_color(accent) };
    let mut v = Vec::new();
    if filled > 0 {
        v.push(Span::styled(" ".repeat(filled), Style::default().bg(fill)));
    }
    if filled < width {
        v.push(Span::styled(" ".repeat(width - filled), Style::default().bg(track)));
    }
    v
}

/// A dark "slate" tinted toward `accent`'s hue: a neutral floor plus a small
/// proportional tint, so every theme's empty ctx-bar track shares ~the same
/// dark brightness but carries its own color cast.
pub fn track_color(accent: Color) -> Color {
    const FLOOR: f64 = 10.0;
    const TINT: f64 = 20.0;
    let (r, g, b) = palette::color_to_rgb(accent);
    let max = r.max(g).max(b).max(1) as f64;
    let chan = |v: u8| (FLOOR + (v as f64 / max) * TINT).round() as u8;
    Color::Rgb(chan(r), chan(g), chan(b))
}

pub fn humanize(n: u64) -> String {
    if n >= 1_000_000 {
        format!("{:.1}M", n as f64 / 1e6)
    } else if n >= 1_000 {
        format!("{:.1}k", n as f64 / 1e3)
    } else {
        n.to_string()
    }
}


fn expand_user(path: &str) -> std::path::PathBuf {
    if let Some(rest) = path.strip_prefix("~/") {
        if let Ok(home) = std::env::var("HOME") {
            return std::path::PathBuf::from(home).join(rest);
        }
    }
    std::path::PathBuf::from(path)
}

/// Strip a `@path` token: drop the `@` and any trailing sentence punctuation
/// so "@calc.py?" resolves to calc.py. Returns None for a bare "@".
fn attach_token(tok: &str) -> Option<&str> {
    let p = tok.strip_prefix('@')?;
    let p = p.trim_end_matches(|c: char| "?.,;:!)]}'\"".contains(c));
    (!p.is_empty()).then_some(p)
}

/// The text of an `@path` attachment: a regular file (symlinks followed, a
/// FIFO or device refused instead of hanging the composer), its first 1 MB
/// (the model sees 20 000 chars of it anyway). None for binary files.
fn read_attachment(path: &std::path::Path, shown: &str) -> Option<String> {
    use std::io::Read;
    const CAP: usize = 1_000_000;
    let (file, _) = crate::tools::open_regular(path, shown, true, "read").ok()?;
    let mut buf = Vec::new();
    file.take(CAP as u64).read_to_end(&mut buf).ok()?;
    match String::from_utf8(buf) {
        Ok(s) => Some(s),
        // Cut mid-character at the cap: keep the text before it.
        Err(e) if e.as_bytes().len() == CAP && e.utf8_error().valid_up_to() + 3 >= CAP => {
            let n = e.utf8_error().valid_up_to();
            let mut bytes = e.into_bytes();
            bytes.truncate(n);
            String::from_utf8(bytes).ok()
        }
        Err(_) => None,
    }
}

/// Expand `@path` tokens into appended fenced file contents for the model.
/// Image paths are skipped (handled by `extract_images`). Returns
/// (text_to_send, attached_paths). Display text keeps the raw `@path`.
pub fn expand_attachments(text: &str) -> (String, Vec<String>) {
    let mut attached = Vec::new();
    let mut blocks = String::new();
    for tok in text.split_whitespace() {
        let Some(p) = attach_token(tok) else { continue };
        if crate::tools::is_image_path(p) {
            continue;
        }
        if let Some(content) = read_attachment(&expand_user(p), p) {
            let body = crate::api::truncate(&content, 20000);
            blocks.push_str(&format!("\n\n--- {p} ---\n```\n{body}\n```"));
            attached.push(p.to_string());
        }
    }
    if attached.is_empty() {
        (text.to_string(), attached)
    } else {
        (format!("{text}{blocks}"), attached)
    }
}

/// Resolve `@image.png` tokens to base64 data URIs. Returns (uris, names) so
/// the caller can both attach the images and report what was attached.
pub fn extract_images(text: &str) -> (Vec<String>, Vec<String>) {
    let mut uris = Vec::new();
    let mut names = Vec::new();
    for tok in text.split_whitespace() {
        let Some(p) = attach_token(tok) else { continue };
        if !crate::tools::is_image_path(p) {
            continue;
        }
        if let Ok(uri) = crate::tools::image_data_uri(p) {
            uris.push(uri);
            names.push(p.to_string());
        }
    }
    (uris, names)
}

/// How long a clipboard helper may take. They run on the UI thread, and
/// `xclip -o` waits forever on a selection owner that stopped answering.
const PASTE_DEADLINE: std::time::Duration = std::time::Duration::from_secs(5);
const COPY_DEADLINE: std::time::Duration = std::time::Duration::from_secs(2);
/// Largest clipboard image read (a 4K screenshot PNG is a few MB).
const MAX_IMAGE: usize = 64 * 1024 * 1024;
/// Enough of a helper's stderr to say why it failed.
const ERR_CAP: usize = 16 * 1024;

/// Create a directory only this user can enter, at a name nobody had: the
/// create fails rather than reuse an existing path (or someone's symlink),
/// so the files clipboard tools write into it by name can't be redirected.
fn make_private_dir(base: &std::path::Path, stem: &str) -> Result<std::path::PathBuf, String> {
    use std::sync::atomic::{AtomicU64, Ordering};
    static N: AtomicU64 = AtomicU64::new(0);
    for _ in 0..32 {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.subsec_nanos() as u64 ^ d.as_secs().rotate_left(32))
            .unwrap_or(0);
        let nonce = nanos ^ N.fetch_add(1, Ordering::Relaxed).wrapping_mul(0x9e37_79b9_7f4a_7c15);
        let dir = base.join(format!("{stem}-{}-{nonce:016x}", std::process::id()));
        let mut b = std::fs::DirBuilder::new();
        #[cfg(unix)]
        {
            use std::os::unix::fs::DirBuilderExt;
            b.mode(0o700);
        }
        match b.create(&dir) {
            Ok(()) => return Ok(dir),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(format!("temp dir {}: {e}", dir.display())),
        }
    }
    Err("couldn't create a private temp dir".into())
}

/// This process's private directory for pasted images, made on first use.
fn paste_dir() -> Result<&'static std::path::Path, String> {
    static DIR: std::sync::OnceLock<Result<std::path::PathBuf, String>> = std::sync::OnceLock::new();
    DIR.get_or_init(|| make_private_dir(&std::env::temp_dir(), "haikucode-paste"))
        .as_ref()
        .map(|p| p.as_path())
        .map_err(Clone::clone)
}

/// A fresh path, inside the private paste dir, for an image the composer
/// attaches by `@path`. No whitespace in it, since `@path` tokens split on
/// whitespace.
fn paste_temp_path(ext: &str) -> Result<std::path::PathBuf, String> {
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    let n = N.fetch_add(1, Ordering::Relaxed);
    Ok(paste_dir()?.join(format!("paste-{n}.{ext}")))
}

/// Write `bytes` to a file that must not exist yet (never through a
/// symlink someone left at that name), readable by this user only.
fn write_new(path: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600);
    }
    o.open(path)?.write_all(bytes)
}

/// Run a clipboard helper with `extra` args after the table's, through the
/// process boundary (deadline, own process group, capped output).
fn clip_run(
    tool: crate::platform::ClipTool,
    extra: &[&std::ffi::OsStr],
    deadline: std::time::Duration,
    cap: usize,
    stdin: Option<&[u8]>,
) -> std::io::Result<crate::proc::Output> {
    let mut cmd = std::process::Command::new(tool.0);
    cmd.args(tool.1).args(extra);
    crate::proc::run(&mut cmd, deadline, cap, stdin)
}

/// Whether a helper ran to a clean exit.
fn clip_ok(out: &crate::proc::Output) -> bool {
    matches!(out.end, crate::proc::End::Exited(s) if s.success())
}

/// The PNG a stdout-paste helper (`wl-paste`, `xclip -o`) printed, or why
/// there is none. A helper that ran but printed something else means the
/// clipboard holds no image; one that hung means the app owning the
/// selection stopped answering.
fn png_from(cmd: &str, out: &crate::proc::Output) -> Result<Vec<u8>, String> {
    if out.end == crate::proc::End::TimedOut {
        return Err(format!("{cmd} didn't answer: the app holding the clipboard may be stuck"));
    }
    if out.stdout.dropped > 0 {
        return Err("the clipboard image is too large".into());
    }
    if clip_ok(out) && out.stdout.bytes.starts_with(b"\x89PNG") {
        return Ok(out.stdout.bytes.clone());
    }
    Err("no image on the clipboard".into())
}

/// Save the system clipboard's image to a temp PNG and return its path.
/// Terminals only paste text, so an image copied to the clipboard (a
/// screenshot, say) never arrives as a paste event; Ctrl+V fetches it here.
/// Which tools, in which order, is the platform table's call.
pub fn clipboard_image() -> Result<String, String> {
    use crate::platform::{self, ClipOp, PasteVia};
    let os = platform::CURRENT;
    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    let tools = platform::clipboard_tools(os, wayland, ClipOp::PasteImage);
    match platform::caps(os).paste {
        PasteVia::Unsupported => Err("clipboard images aren't supported here; drop the file in or type @path".into()),
        PasteVia::Stdout => {
            let mut missing = Vec::new();
            for &(cmd, args) in tools {
                match clip_run((cmd, args), &[], PASTE_DEADLINE, MAX_IMAGE, None) {
                    // Couldn't start: not installed, try the next one.
                    Err(_) => missing.push(cmd),
                    Ok(out) => {
                        let png = png_from(cmd, &out)?;
                        let path = paste_temp_path("png")?;
                        write_new(&path, &png).map_err(|e| e.to_string())?;
                        return Ok(path.to_string_lossy().into_owned());
                    }
                }
            }
            Err(format!("reading clipboard images needs {}", missing.join(" or ")))
        }
        PasteVia::AppleScript => {
            let path = paste_temp_path("png")?;
            let p = path.to_string_lossy().into_owned();
            let script = format!(
                "set f to open for access POSIX file \"{p}\" with write permission\n\
                 try\n\
                 write (the clipboard as «class PNGf») to f\n\
                 on error e\n\
                 close access f\n\
                 error e\n\
                 end try\n\
                 close access f"
            );
            let tool = tools.first().copied().ok_or("no clipboard tool")?;
            let out = clip_run(tool, &["-e".as_ref(), script.as_ref()], PASTE_DEADLINE, ERR_CAP, None)
                .map_err(|e| format!("{}: {e}", tool.0))?;
            let ok = clip_ok(&out) && std::fs::metadata(&path).is_ok_and(|m| m.len() > 0);
            if !ok {
                let _ = std::fs::remove_file(&path);
                return Err("no image on the clipboard".into());
            }
            Ok(p)
        }
        // `clipboard -s` saves the whole clipboard, image included, as a
        // flattened BMessage; the bitmap in it goes through the PNG translator.
        PasteVia::HaikuClipboard => {
            let path = paste_temp_path("png")?;
            let msg = paste_temp_path("msg")?;
            let bits = paste_temp_path("bits")?;
            let tool = tools.first().copied().ok_or("no clipboard tool")?;
            let saved = clip_run(tool, &[msg.as_os_str()], PASTE_DEADLINE, ERR_CAP, None)
                .map_err(|e| format!("{}: {e}", tool.0))?;
            let clip = std::fs::read(&msg).unwrap_or_default();
            let _ = std::fs::remove_file(&msg);
            let image = clip_ok(&saved).then(|| super::beclip::clipboard_bits(&clip)).flatten();
            let Some(image) = image else {
                return Err("no image on the clipboard".into());
            };
            write_new(&bits, &image).map_err(|e| e.to_string())?;
            let out = clip_run(
                ("translate", &[]),
                &[bits.as_os_str(), path.as_os_str(), "image/png".as_ref()],
                PASTE_DEADLINE,
                ERR_CAP,
                None,
            );
            let _ = std::fs::remove_file(&bits);
            let ok = out.is_ok_and(|o| clip_ok(&o)) && std::fs::metadata(&path).is_ok_and(|m| m.len() > 0);
            if !ok {
                let _ = std::fs::remove_file(&path);
                return Err("couldn't convert the clipboard image to PNG".into());
            }
            Ok(path.to_string_lossy().into_owned())
        }
    }
}

/// Split pasted text into shell-style words: backslash escapes and single or
/// double quotes, as terminals write a dragged-in file's path. `file://` URLs
/// (some Linux terminals) become plain paths.
fn shell_words(s: &str) -> Vec<String> {
    let mut words = Vec::new();
    let mut cur = String::new();
    let mut quote: Option<char> = None;
    let mut started = false;
    let mut chars = s.chars();
    while let Some(c) = chars.next() {
        match (quote, c) {
            (Some(q), c) if c == q => quote = None,
            (Some(_), c) => cur.push(c),
            (None, '\'' | '"') => {
                quote = Some(c);
                started = true;
            }
            (None, '\\') => {
                if let Some(n) = chars.next() {
                    cur.push(n);
                }
                started = true;
            }
            (None, c) if c.is_whitespace() => {
                if started {
                    words.push(std::mem::take(&mut cur));
                    started = false;
                }
            }
            (None, c) => {
                cur.push(c);
                started = true;
            }
        }
    }
    if started {
        words.push(cur);
    }
    words
        .into_iter()
        .map(|w| match w.strip_prefix("file://") {
            Some(rest) => percent_decode(rest),
            None => w,
        })
        .collect()
}

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%' && i + 2 < b.len() {
            if let (Some(h), Some(l)) = (hex(b[i + 1]), hex(b[i + 2])) {
                out.push((h * 16 + l) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// If a paste is nothing but image file paths (files dragged into the
/// terminal), return them as `@path` attachments. A path with whitespace is
/// copied to a temp file first, since `@path` tokens split on whitespace.
pub fn pasted_image_attachments(text: &str) -> Option<String> {
    let words = shell_words(text);
    if words.is_empty() {
        return None;
    }
    let mut out = Vec::new();
    for w in &words {
        if !crate::tools::is_image_path(w) || !expand_user(w).is_file() {
            return None;
        }
        if w.contains(char::is_whitespace) {
            let ext = std::path::Path::new(w).extension()?.to_str()?.to_ascii_lowercase();
            let tmp = paste_temp_path(&ext).ok()?;
            std::fs::copy(expand_user(w), &tmp).ok()?;
            out.push(format!("@{}", tmp.display()));
        } else {
            out.push(format!("@{w}"));
        }
    }
    Some(out.join(" "))
}

/// Filesystem completions for a path prefix; dirs get a trailing '/'.
pub fn complete_path(prefix: &str) -> Vec<String> {
    let (dir, base) = match prefix.rfind('/') {
        Some(i) => (&prefix[..=i], &prefix[i + 1..]),
        None => ("", prefix),
    };
    let search_dir = if dir.is_empty() { expand_user(".") } else { expand_user(dir) };
    let Ok(entries) = std::fs::read_dir(&search_dir) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if !name.starts_with(base) {
            continue;
        }
        // Hide dotfiles unless the user explicitly typed a leading dot.
        if name.starts_with('.') && !base.starts_with('.') {
            continue;
        }
        let is_dir = entry.file_type().map(|t| t.is_dir()).unwrap_or(false);
        let suffix = if is_dir { "/" } else { "" };
        out.push(format!("{dir}{name}{suffix}"));
    }
    out.sort();
    out
}

pub fn longest_common_prefix(items: &[String]) -> String {
    let Some(first) = items.first() else {
        return String::new();
    };
    let mut end = first.chars().count();
    for s in &items[1..] {
        let common = first
            .chars()
            .zip(s.chars())
            .take_while(|(a, b)| a == b)
            .count();
        end = end.min(common);
    }
    first.chars().take(end).collect()
}

/// Make a transcript line safe to hand to the terminal. Tool output and model
/// text can carry control characters — a raw ESC (e.g. ANSI colors from a
/// command) starts an escape sequence mid-frame, and a raw tab advances the
/// real cursor further than ratatui's one-cell bookkeeping; both leave stray
/// characters on screen that the diff never cleans up. Whole escape sequences
/// are dropped (see `eat_escape`) rather than just the ESC byte, so a
/// `ls --color` or `grep --color` result can't leave `[1;31m` parameter text
/// on screen looking like corrupted colors. Tabs become spaces, other control
/// chars are dropped. With `single_width` (ASCII terminals and the framebuffer
/// console, whose font draws every glyph in one cell), chars that aren't
/// single-cell width (emoji, CJK) are replaced with '?' — ratatui books them as
/// two cells, the console draws one, and the diff desyncs.
pub fn clean_text(text: &str, single_width: bool) -> std::borrow::Cow<'_, str> {
    use unicode_width::UnicodeWidthChar;
    let dirty = |c: char| c.is_control() || (single_width && c.width() != Some(1));
    if !text.chars().any(dirty) {
        return std::borrow::Cow::Borrowed(text);
    }
    let mut out = String::with_capacity(text.len());
    let mut it = text.chars().peekable();
    while let Some(c) = it.next() {
        if c == '\x1b' {
            eat_escape(&mut it);
        } else if c == '\t' {
            out.push_str("    ");
        } else if c.is_control() {
            // drop
        } else if single_width && c.width() != Some(1) {
            out.push('?');
        } else {
            out.push(c);
        }
    }
    std::borrow::Cow::Owned(out)
}

/// Consume the rest of an ANSI escape sequence whose introducer (ESC) has just
/// been read, so none of it reaches the screen. Handles the forms that show up
/// in real command output: CSI (`ESC [ … final`), the OSC/APC string forms
/// (ended by BEL or `ESC \`), and the one- and two-character escapes
/// (`ESC ( B`, `ESC 7`, …).
fn eat_escape(it: &mut std::iter::Peekable<std::str::Chars<'_>>) {
    // Intermediate bytes (0x20..=0x2F) may precede the final byte.
    while matches!(it.peek(), Some(c) if ('\u{20}'..='\u{2f}').contains(c)) {
        it.next();
    }
    match it.next() {
        // CSI: parameters/intermediates then a final byte 0x40..=0x7E.
        Some('[') => {
            for c in it.by_ref() {
                if ('\u{40}'..='\u{7e}').contains(&c) {
                    break;
                }
            }
        }
        // OSC / DCS / SOS / PM / APC: a string ended by BEL or ST (ESC \).
        Some(']') | Some('P') | Some('X') | Some('^') | Some('_') => {
            while let Some(c) = it.next() {
                if c == '\x07' {
                    break;
                }
                if c == '\x1b' {
                    it.next();
                    break;
                }
            }
        }
        _ => {}
    }
}

/// Lead glyph for the ask_user question panel: the model is asking, the answer
/// goes on the row below it. Both the panel's height and its wrap width derive
/// from this, so the two can't drift apart.
pub const QUESTION_LEAD: &str = "? ";

/// Most rows an ask_user question panel shows before it clips. The panel shares
/// the screen with the transcript, so one runaway question can't be allowed to
/// eat the whole view.
pub const QUESTION_MAX_ROWS: usize = 6;

/// The wrapped, sanitized rows of an ask_user question, at most
/// [`QUESTION_MAX_ROWS`] of them. The prompt is model text, so it goes through
/// [`clean_text`] like every other drawn string (a raw newline or ANSI escape
/// in a question would either break the frame or spill its colors), and it
/// keeps its own line structure — the same split-then-wrap rule transcript
/// entries follow, so a multi-line question isn't reflowed into one paragraph.
/// A prompt longer than the cap ends in an ellipsis, so a clipped question is
/// never mistaken for the whole thing.
pub fn question_lines(prompt: &str, width: usize, single_width: bool) -> Vec<String> {
    let w = width.max(1);
    let mut out: Vec<String> = Vec::new();
    // Split *before* cleaning: `clean_text` drops control characters, so a
    // newline handed to it first would be eaten and the question would collapse
    // into one run-on paragraph.
    for raw in prompt.split('\n') {
        let clean = clean_text(raw, single_width);
        if clean.is_empty() {
            out.push(String::new());
            continue;
        }
        out.extend(textwrap::wrap(&clean, w).into_iter().map(|c| c.into_owned()));
    }
    if out.is_empty() {
        out.push(String::new());
    }
    if out.len() > QUESTION_MAX_ROWS {
        out.truncate(QUESTION_MAX_ROWS);
        let ellipsis = if single_width { "..." } else { "…" };
        let last = out.last_mut().unwrap();
        // Trim the clipped row so the marker itself still fits the width.
        while last.chars().count() + ellipsis.chars().count() > w {
            last.pop();
        }
        last.push_str(ellipsis);
    }
    out
}

/// Render one transcript entry. The text may carry embedded newlines (tool
/// results, diffs, error dumps), so it is split first: each source line is
/// wrapped on its own, and only the very first gets the leading glyph. Handing
/// the whole multi-line string to the wrapper would collapse the newlines into
/// spaces and reflow the entry into a single paragraph, which garbles anything
/// line-structured like `ls` or a stack trace.
#[allow(clippy::too_many_arguments)]
pub fn render_tline(
    out: &mut Vec<Line<'static>>,
    kind: Kind,
    text: &str,
    lead: bool,
    color: Option<BannerColor>,
    width: usize,
    g: Glyphs,
    p: &Palette,
    term: &TermCaps,
) {
    for (i, raw) in text.split('\n').enumerate() {
        render_one_line(out, kind, raw, lead && i == 0, color, width, g, p, term);
    }
}

#[allow(clippy::too_many_arguments)]
fn render_one_line(
    out: &mut Vec<Line<'static>>,
    kind: Kind,
    text: &str,
    lead: bool,
    color: Option<BannerColor>,
    width: usize,
    g: Glyphs,
    p: &Palette,
    term: &TermCaps,
) {
    let text = &*clean_text(text, term.single_width);
    let sixteen = term.colors16;
    let (indent, glyph) = layout(kind, g);
    let (mut base, mut glyph_style) = palette::colors(kind, p);
    let mut art = None;
    if let Some(bc) = color {
        let rainbow = if sixteen { palette::APPLE_RAINBOW_16 } else { palette::APPLE_RAINBOW };
        let c = match bc {
            BannerColor::Fixed(c) => c,
            BannerColor::Rainbow(i, _) => palette::banner_row_color(p, &rainbow, i, sixteen),
            BannerColor::Accent => p.accent,
        };
        if let BannerColor::Rainbow(i, half) = bc {
            let below = palette::banner_row_color(p, &rainbow, i + 1, sixteen);
            art = Some((c, half.then_some(below)));
        }
        base = base.fg(c);
    }
    // Highlight the user's own prompts with a full-width gray band so they
    // stand out when scrolling back through output.
    let bg = if kind == Kind::User {
        Some(p.user_bg)
    } else {
        None
    };
    if let Some(c) = bg {
        base = base.bg(c);
        glyph_style = glyph_style.bg(c);
    }
    let pad_style = bg.map(|c| Style::default().bg(c)).unwrap_or_default();

    let prefix_w = indent + glyph.chars().count();
    let wrap_w = width.saturating_sub(prefix_w).max(1);
    let no_wrap = matches!(kind, Kind::Banner | Kind::BannerDim);
    let wrapped: Vec<String> = if text.is_empty() {
        vec![String::new()]
    } else if no_wrap {
        // Block art must never word-wrap; truncate to the visible width.
        vec![text.chars().take(wrap_w).collect()]
    } else {
        textwrap::wrap(text, wrap_w).into_iter().map(|c| c.into_owned()).collect()
    };
    for (j, piece) in wrapped.into_iter().enumerate() {
        let mut spans: Vec<Span<'static>> = Vec::new();
        if j == 0 && lead {
            if indent > 0 {
                spans.push(Span::styled(" ".repeat(indent), pad_style));
            }
            if !glyph.is_empty() {
                spans.push(Span::styled(glyph.to_string(), glyph_style));
            }
        } else {
            spans.push(Span::styled(" ".repeat(prefix_w), pad_style));
        }
        let used = prefix_w + piece.chars().count();
        match art {
            Some((top, bottom)) => spans.extend(art_spans(&piece, top, bottom, p.bg, base, sixteen)),
            None => spans.push(Span::styled(piece, base)),
        }
        // Extend the gray band to the full width.
        if bg.is_some() && used < width {
            spans.push(Span::styled(" ".repeat(width - used), pad_style));
        }
        out.push(Line::from(spans));
    }
}

/// A logo row as colored cells. A half-block row (`bottom` set) keeps `▀`/`▄`
/// in their pixel row's color and turns `█` into `▀` over the lower row's
/// color, so each pixel row keeps its own stripe. Other rows draw `█` and its
/// `░` shadow as background-colored spaces: fonts draw block elements at their
/// own widths (Haiku Terminal's fallback glyph is wider than a cell, so the
/// logo smeared across the line); a space is one cell everywhere.
fn art_spans(piece: &str, top: Color, bottom: Option<Color>, bg: Color, base: Style, sixteen: bool) -> Vec<Span<'static>> {
    let shadow = palette::shadow_color(top, bg, sixteen);
    let cell = |ch: char| match (ch, bottom) {
        ('█', Some(b)) => ('▀', Style::default().fg(top).bg(b)),
        ('▀', Some(_)) => ('▀', Style::default().fg(top)),
        ('▄', Some(b)) => ('▄', Style::default().fg(b)),
        ('█', None) => (' ', Style::default().bg(top)),
        ('░', None) => (' ', Style::default().bg(shadow)),
        _ => (ch, base),
    };
    let mut spans: Vec<Span<'static>> = Vec::new();
    let (mut run, mut cur) = (String::new(), base);
    for ch in piece.chars() {
        let (out, st) = cell(ch);
        if st != cur && !run.is_empty() {
            spans.push(Span::styled(std::mem::take(&mut run), cur));
        }
        cur = st;
        run.push(out);
    }
    if !run.is_empty() {
        spans.push(Span::styled(run, cur));
    }
    spans
}

/// Indentation and leading glyph per line kind (theme-independent).
pub fn layout(kind: Kind, g: Glyphs) -> (usize, &'static str) {
    match kind {
        Kind::User => (0, g.user),
        Kind::Assistant => (0, g.assistant),
        Kind::Reasoning => (2, ""),
        Kind::Tool => (2, g.tool),
        Kind::ToolResult | Kind::ToolErr => (4, g.result),
        Kind::DiffAdd | Kind::DiffDel | Kind::DiffCtx => (4, ""),
        Kind::Notice | Kind::Progress => (2, ""),
        Kind::ErrorK => (0, g.error),
        Kind::Blank => (0, ""),
        Kind::Code => (2, ""),
        Kind::Heading => (0, g.assistant),
        Kind::Banner | Kind::BannerDim | Kind::BannerBlock => (0, ""),
    }
}

/// Current terminal width in columns (for sizing the launch banner).
pub fn term_width() -> u16 {
    ratatui::crossterm::terminal::size().map(|(w, _)| w).unwrap_or(80)
}

pub fn setting_max_tool_calls(n: u32) -> String {
    if n == 0 { "auto".into() } else { n.to_string() }
}

pub fn parse_max_tool_calls(s: &str) -> u32 {
    s.parse().unwrap_or(0)
}

/// The text under a screen-cell selection, read back from the frame that was
/// drawn: rows `a` to `b` in either order, clipped to `area` (the transcript,
/// so a row never picks up the box's border), each stripped of trailing blanks
/// and joined with newlines. Reading the cells rather than the transcript
/// means the copy is exactly what the user saw — wrapped where it wrapped,
/// tool output and diffs included — without the renderer having to expose its
/// layout. A wide character's second cell carries an empty symbol and is
/// skipped, so CJK text isn't doubled.
pub fn selected_text(
    buf: &ratatui::buffer::Buffer,
    area: Rect,
    a: (u16, u16),
    b: (u16, u16),
) -> String {
    use unicode_width::UnicodeWidthStr;

    let (start, end) = if (a.1, a.0) <= (b.1, b.0) { (a, b) } else { (b, a) };
    let last_col = area.right().saturating_sub(1);
    let last_row = area.bottom().saturating_sub(1);
    let mut rows = Vec::new();
    for row in start.1..=end.1.min(last_row) {
        // Continuation rows run the transcript's width; the first and last
        // start and stop where the drag did, all of it inside `area`.
        let from = (if row == start.1 { start.0.max(area.x) } else { area.x }).min(last_col);
        let to = (if row == end.1 { end.0 } else { last_col }).min(last_col);
        let mut line = String::new();
        // Cells covered by the second half of a wide character keep a blank
        // symbol of their own: stepping over them is what keeps 世界 from
        // copying as "世 界".
        let mut skip = 0;
        for col in from..=to {
            if skip > 0 {
                skip -= 1;
                continue;
            }
            if let Some(cell) = buf.cell((col, row)) {
                let symbol = cell.symbol();
                line.push_str(symbol);
                skip = symbol.width().saturating_sub(1);
            }
        }
        rows.push(line.trim_end().to_string());
    }
    let mut out = String::new();
    for (i, line) in rows.iter().enumerate() {
        if i > 0 {
            out.push('\n');
        }
        out.push_str(line);
    }
    out.trim_end().to_string()
}

/// Put `text` on the system clipboard. Each platform has its own tool (the
/// platform table's `clipboard_tools`: Haiku's `clipboard -i`, macOS's
/// `pbcopy`, wl-copy/xclip/xsel in the session's order) — and when none runs
/// (ssh to a box without them, a bare console) OSC 52 asks the terminal
/// itself, which iTerm, Kitty, WezTerm, Alacritty and Ghostty honour.
pub fn copy_to_clipboard(text: &str) -> Result<(), String> {
    use crate::platform::{self, ClipOp};
    use std::io::Write;

    let wayland = std::env::var_os("WAYLAND_DISPLAY").is_some();
    for &tool in platform::clipboard_tools(platform::CURRENT, wayland, ClipOp::Copy) {
        // Output discarded (cap 0): wl-copy and xclip fork a helper that
        // serves the selection and would hold a captured pipe open.
        if clip_run(tool, &[], COPY_DEADLINE, 0, Some(text.as_bytes())).is_ok_and(|o| clip_ok(&o)) {
            return Ok(());
        }
    }

    let sequence = format!("\x1b]52;c;{}\x07", base64(text.as_bytes()));
    let mut out = std::io::stdout();
    out.write_all(sequence.as_bytes())
        .and_then(|()| out.flush())
        .map_err(|e| format!("clipboard: {e}"))
}

/// Standard base64 with padding, for OSC 52 (the clipboard escape carries the
/// text as base64).
fn base64(data: &[u8]) -> String {
    const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let mut out = String::with_capacity(data.len().div_ceil(3) * 4);
    for chunk in data.chunks(3) {
        let b = [chunk[0], *chunk.get(1).unwrap_or(&0), *chunk.get(2).unwrap_or(&0)];
        let n = (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32;
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(ALPHABET[(n >> (18 - 6 * i) & 0x3f) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A truecolor Unicode terminal, whatever this test process's TERM says.
    fn test_term() -> TermCaps {
        TermCaps::from_env(|k| (k == "TERM").then(|| "xterm-256color".to_string()), crate::platform::Os::Linux)
    }

    /// The 16-color console gets named ANSI colors, never an RGB escape it
    /// would ignore; truecolor keeps the shades.
    #[test]
    fn the_context_bar_snaps_to_ansi_on_a_16_color_console() {
        let bg = |spans: &[Span<'static>]| spans.iter().map(|s| s.style.bg.unwrap()).collect::<Vec<_>>();
        assert_eq!(bg(&bar(0.97, 8, Color::Cyan, true)), vec![Color::Red]);
        assert_eq!(bg(&bar(0.5, 8, Color::Cyan, true)), vec![Color::Cyan, Color::Black]);
        assert!(matches!(bg(&bar(0.97, 8, Color::Cyan, false))[0], Color::Rgb(..)));
    }

    /// A selection copies the cells that were drawn: wide characters once
    /// (their second cell is empty), trailing blanks trimmed, rows in reading
    /// order whichever end the drag started from.
    #[test]
    fn selected_text_is_exactly_what_was_drawn() {
        use ratatui::buffer::Buffer;
        use ratatui::widgets::{Paragraph, Widget};

        let mut buf = Buffer::empty(Rect::new(0, 0, 14, 3));
        Paragraph::new("hello 世界").render(Rect::new(0, 0, 14, 1), &mut buf);
        Paragraph::new("  indent  ").render(Rect::new(0, 1, 14, 1), &mut buf);

        let area = Rect::new(0, 0, 14, 3);
        assert_eq!(selected_text(&buf, area, (0, 0), (13, 1)), "hello 世界\n  indent");
        // Bottom-right to top-left is the same selection.
        assert_eq!(selected_text(&buf, area, (13, 1), (0, 0)), "hello 世界\n  indent");
        // Partial rows, from either end of the drag.
        assert_eq!(selected_text(&buf, area, (7, 1), (2, 0)), "llo 世界\n  indent");
        assert_eq!(selected_text(&buf, area, (2, 0), (7, 1)), "llo 世界\n  indent");
        // A blank row copies nothing at all, not a run of spaces.
        assert_eq!(selected_text(&buf, area, (0, 2), (13, 2)), "");

        // Clipped to the transcript: a row inside a box stops at its last
        // column, so the border never comes along.
        let inner = Rect::new(1, 0, 12, 3);
        assert_eq!(selected_text(&buf, inner, (0, 0), (13, 1)), "ello 世界\n indent");
    }

    /// OSC 52 carries the clipboard text as standard base64.
    #[test]
    fn base64_matches_the_standard_vectors() {
        assert_eq!(base64(b""), "");
        assert_eq!(base64(b"f"), "Zg==");
        assert_eq!(base64(b"fo"), "Zm8=");
        assert_eq!(base64(b"foo"), "Zm9v");
        assert_eq!(base64(b"foobar"), "Zm9vYmFy");
        assert_eq!(base64("hé".as_bytes()), "aMOp");
    }

    /// Haiku Terminal drew `█` wider than a cell and smeared the logo, so cell
    /// rows reach the screen as background-colored spaces.
    #[test]
    fn logo_cell_rows_render_as_colored_cells_not_block_glyphs() {
        let p = palette::palette_by_name("Rainbow");
        let mut out = Vec::new();
        render_tline(&mut out, Kind::Banner, " ██ ░░x", false, Some(BannerColor::Rainbow(0, false)), 80, super::super::types::GLYPHS_U, &p, &test_term());
        let spans = &out[0].spans;
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "      x");
        assert_eq!(spans.iter().filter(|s| s.style.bg.is_some()).count(), 2, "fill and shadow: {spans:?}");
    }

    /// A half-block row's full cells are `▀` over the next pixel row's color.
    #[test]
    fn logo_half_rows_color_each_pixel_row() {
        let p = palette::palette_by_name("Rainbow");
        let mut out = Vec::new();
        render_tline(&mut out, Kind::Banner, " ██ ▄x", false, Some(BannerColor::Rainbow(0, true)), 80, super::super::types::GLYPHS_U, &p, &test_term());
        let spans = &out[0].spans;
        let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, " ▀▀ ▄x");
        let full = spans.iter().find(|s| s.content == "▀▀").unwrap();
        assert!(full.style.fg.is_some() && full.style.bg.is_some() && full.style.fg != full.style.bg, "{spans:?}");
    }

    /// A question is model text like any other drawn string, so it must be
    /// sanitized (an escape sequence or a raw newline in a one-row Span either
    /// spills colors or breaks the frame) and it must keep its line structure.
    #[test]
    fn a_question_is_sanitized_and_keeps_its_own_lines() {
        let rows = question_lines("first line\x1b[31m\nsecond line", 40, false);
        assert_eq!(rows, vec!["first line", "second line"]);
        // Tabs become spaces, control characters are dropped, never drawn.
        let rows = question_lines("a\tb\x07c", 40, false);
        assert_eq!(rows, vec!["a    bc"]);
    }

    #[test]
    fn a_question_wraps_to_the_width_it_is_given() {
        let rows = question_lines("alpha beta gamma delta", 10, false);
        assert_eq!(rows, vec!["alpha beta", "gamma", "delta"]);
        // A single overlong token is hard-split rather than clipped.
        let rows = question_lines("abcdefghijkl", 5, false);
        assert_eq!(rows.join(""), "abcdefghijkl");
    }

    #[test]
    fn a_runaway_question_is_clipped_and_marked() {
        let long = (0..40).map(|i| format!("row{i}")).collect::<Vec<_>>().join("\n");
        let rows = question_lines(&long, 20, false);
        assert_eq!(rows.len(), QUESTION_MAX_ROWS);
        assert_eq!(rows[0], "row0");
        assert!(
            rows.last().unwrap().ends_with('…'),
            "a clipped question says so: {rows:?}"
        );
        // On a single-width terminal the marker is ASCII (an ellipsis would be
        // turned into '?'), and it still fits the width.
        let rows = question_lines(&long, 20, true);
        assert!(rows.last().unwrap().ends_with("..."));
        assert!(rows.iter().all(|r| r.chars().count() <= 20));
    }

    /// An `@path` naming a FIFO used to hang the composer in open(); a
    /// regular file still attaches, and a huge one is read only up to the cap.
    #[test]
    #[cfg(unix)]
    fn attachments_refuse_fifos_and_cap_the_read() {
        let dir = std::env::temp_dir().join(format!("haikucode-attach-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("pipe");
        let c = std::ffi::CString::new(fifo.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let (tx, rx) = std::sync::mpsc::channel();
        let f = fifo.clone();
        std::thread::spawn(move || {
            let _ = tx.send(read_attachment(&f, "pipe"));
        });
        assert_eq!(rx.recv_timeout(std::time::Duration::from_secs(10)).expect("blocked on a FIFO"), None);
        let big = dir.join("big.txt");
        std::fs::write(&big, "é".repeat(600_000)).unwrap(); // 1.2 MB, two bytes a char
        let text = read_attachment(&big, "big.txt").unwrap();
        assert_eq!(text.len(), 1_000_000, "capped at a character boundary");
        let (sent, attached) = expand_attachments(&format!("look @{}", big.display()));
        assert_eq!(attached.len(), 1);
        assert!(sent.contains("[truncated"), "the model still gets the truncated head");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// Clipboard images land in a fresh 0700 directory, and files written
    /// there refuse an existing name — so a symlink planted at a predictable
    /// /tmp name can't redirect the write.
    #[test]
    #[cfg(unix)]
    fn paste_files_are_private_and_never_follow_a_planted_name() {
        use std::os::unix::fs::PermissionsExt;
        let base = std::env::temp_dir().join(format!("haikucode-privdir-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();
        let a = make_private_dir(&base, "t").unwrap();
        let b = make_private_dir(&base, "t").unwrap();
        assert_ne!(a, b, "every call gets its own directory");
        assert_eq!(std::fs::metadata(&a).unwrap().permissions().mode() & 0o777, 0o700);

        let f = a.join("x.png");
        write_new(&f, b"\x89PNG").unwrap();
        assert_eq!(std::fs::metadata(&f).unwrap().permissions().mode() & 0o777, 0o600);
        assert!(write_new(&f, b"again").is_err(), "an existing file is never overwritten");
        let target = base.join("victim");
        std::fs::write(&target, b"keep").unwrap();
        let link = a.join("link.png");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        assert!(write_new(&link, b"evil").is_err(), "a symlink is never followed");
        assert_eq!(std::fs::read(&target).unwrap(), b"keep");
        assert!(paste_temp_path("png").unwrap().starts_with(paste_dir().unwrap()));
        let _ = std::fs::remove_dir_all(&base);
    }

    /// A paste helper that hangs, overflows, or prints something that isn't
    /// a PNG each say so; only a clean exit with PNG bytes is an image.
    #[test]
    #[cfg(unix)]
    fn paste_output_is_classified() {
        use crate::proc::{End, Output, Stream};
        use std::os::unix::process::ExitStatusExt;
        let out = |end, bytes: &[u8], dropped| Output {
            end,
            stdout: Stream { bytes: bytes.to_vec(), dropped, lines: 0 },
            stderr: Stream::default(),
        };
        let ok = End::Exited(std::process::ExitStatus::from_raw(0));
        let failed = End::Exited(std::process::ExitStatus::from_raw(1 << 8));
        assert_eq!(png_from("xclip", &out(ok, b"\x89PNGdata", 0)).unwrap(), b"\x89PNGdata");
        assert!(png_from("xclip", &out(End::TimedOut, b"", 0)).unwrap_err().contains("didn't answer"));
        assert!(png_from("xclip", &out(ok, b"\x89PNG", 9)).unwrap_err().contains("too large"));
        assert_eq!(png_from("xclip", &out(ok, b"hello", 0)).unwrap_err(), "no image on the clipboard");
        assert_eq!(png_from("xclip", &out(failed, b"\x89PNG", 0)).unwrap_err(), "no image on the clipboard");
    }

    /// A helper that never exits is cut off at the deadline instead of
    /// freezing the UI thread.
    #[test]
    #[cfg(unix)]
    fn a_hung_clipboard_tool_hits_the_deadline() {
        let t = std::time::Instant::now();
        let out = clip_run(("sleep", &["30"]), &[], std::time::Duration::from_millis(200), 0, None).unwrap();
        assert_eq!(out.end, crate::proc::End::TimedOut);
        assert!(t.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn dragged_paths_split_like_a_shell() {
        assert_eq!(shell_words(r"/a/My\ Shot.png '/b/c d.jpg' x"), ["/a/My Shot.png", "/b/c d.jpg", "x"]);
        assert_eq!(shell_words("file:///tmp/a%20b.png\n"), ["/tmp/a b.png"]);
        assert!(shell_words("  ").is_empty());
    }

    #[test]
    fn pasted_image_paths_become_attachments() {
        let d = std::env::temp_dir().join(format!("haikucode-pasteimg-{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let plain = d.join("shot.png");
        let spaced = d.join("my shot.png");
        std::fs::write(&plain, b"\x89PNG").unwrap();
        std::fs::write(&spaced, b"\x89PNG").unwrap();
        let p = plain.display().to_string();
        assert_eq!(pasted_image_attachments(&p).as_deref(), Some(format!("@{p}").as_str()));
        // A path with a space is copied somewhere whitespace-free.
        let esc = spaced.display().to_string().replace(' ', "\\ ");
        let att = pasted_image_attachments(&esc).unwrap();
        assert!(att.starts_with('@') && !att.contains(' '), "{att}");
        assert!(std::path::Path::new(&att[1..]).is_file());
        // Ordinary text, or a path that isn't an image or doesn't exist, pastes as text.
        assert!(pasted_image_attachments("fix the bug").is_none());
        assert!(pasted_image_attachments(&format!("{p} please")).is_none());
        assert!(pasted_image_attachments("/nope/missing.png").is_none());
        let _ = std::fs::remove_dir_all(&d);
    }
}
