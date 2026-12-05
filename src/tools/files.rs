//! File tools: read_file, list_files, write_file, edit/multi_edit and their previews.

use super::search::git_ignored_children;
use super::{deny_symlink, expand};
use crate::api::{truncate, MAX_TOOL_OUTPUT};
use std::fs::{File, FileType};
use std::io::Read;
use std::path::Path;

// ------------------------------------------------------------ boundary -----

/// The largest file edit_file / multi_edit will load, and write_file will
/// diff against: past this the edit itself is not what the model should be
/// doing, and a diff would flood the transcript.
const EDIT_MAX_BYTES: u64 = 10_000_000;

fn symlink_denied(shown: &str, verb: &str) -> String {
    format!("DENIED: {shown} is a symlink; {verb} the real path instead.")
}

/// What a non-regular file is, for the error that refuses it.
fn kind_of(ft: &FileType) -> &'static str {
    #[cfg(unix)]
    {
        use std::os::unix::fs::FileTypeExt;
        if ft.is_fifo() {
            return "a FIFO";
        }
        if ft.is_char_device() || ft.is_block_device() {
            return "a device";
        }
        if ft.is_socket() {
            return "a socket";
        }
    }
    if ft.is_dir() {
        "a directory"
    } else {
        "a special file"
    }
}

fn not_regular(shown: &str, ft: &FileType) -> String {
    format!("ERROR: {shown} is {}, not a regular file.", kind_of(ft))
}

/// Open `p` for reading only when it is a regular file, and never block
/// doing it: a FIFO's open() waits for a writer forever, a device read never
/// ends (`/dev/zero`), so both are refused before any read. The path is
/// looked at first (opening a device can itself have effects), opened with
/// O_NONBLOCK | O_NOCTTY so even a file swapped in meanwhile can't block or
/// grab the terminal, then the open handle is checked again — no race — and
/// switched back to blocking reads. `follow` keeps the reads that always
/// followed symlinks (grep, view_image, `@path`); otherwise a symlink is
/// refused, atomically (O_NOFOLLOW). Returns the file and its size.
pub fn open_regular(p: &Path, shown: &str, follow: bool, verb: &str) -> Result<(File, u64), String> {
    let looked = if follow { std::fs::metadata(p) } else { std::fs::symlink_metadata(p) };
    match looked {
        Ok(m) if m.file_type().is_symlink() => return Err(symlink_denied(shown, verb)),
        Ok(m) if !m.is_file() => return Err(not_regular(shown, &m.file_type())),
        Ok(_) => {}
        Err(e) => return Err(format!("ERROR: {e}")),
    }
    #[cfg(unix)]
    let file = {
        use std::os::unix::fs::OpenOptionsExt;
        let flags = libc::O_NONBLOCK | libc::O_NOCTTY | if follow { 0 } else { libc::O_NOFOLLOW };
        std::fs::OpenOptions::new().read(true).custom_flags(flags).open(p).map_err(|e| {
            let link = std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
            if link && !follow {
                symlink_denied(shown, verb)
            } else {
                format!("ERROR: {e}")
            }
        })?
    };
    #[cfg(not(unix))]
    let file = File::open(p).map_err(|e| format!("ERROR: {e}"))?;
    let meta = file.metadata().map_err(|e| format!("ERROR: {e}"))?;
    if !meta.is_file() {
        return Err(not_regular(shown, &meta.file_type()));
    }
    #[cfg(unix)]
    {
        use std::os::fd::AsRawFd;
        let fd = file.as_raw_fd();
        // SAFETY: plain fcntl on a descriptor this function owns.
        let ok = unsafe {
            let fl = libc::fcntl(fd, libc::F_GETFL);
            fl >= 0 && libc::fcntl(fd, libc::F_SETFL, fl & !libc::O_NONBLOCK) >= 0
        };
        if !ok {
            return Err(format!("ERROR: {}", std::io::Error::last_os_error()));
        }
    }
    Ok((file, meta.len()))
}

/// The whole of a regular file, or an error when it's larger than `cap` —
/// never a silently cut copy (an edit written back from one would truncate
/// the file). Checked against the size up front and again while reading, in
/// case the file grows.
pub(crate) fn read_regular(p: &Path, shown: &str, cap: u64, follow: bool, verb: &str) -> Result<Vec<u8>, String> {
    let too_large = |n: u64| format!("ERROR: {shown} is too large ({n} bytes; max {} MB)", cap / 1_000_000);
    let (file, len) = open_regular(p, shown, follow, verb)?;
    if len > cap {
        return Err(too_large(len));
    }
    let mut buf = Vec::with_capacity(len as usize);
    file.take(cap + 1).read_to_end(&mut buf).map_err(|e| format!("ERROR: {e}"))?;
    if buf.len() as u64 > cap {
        return Err(too_large(buf.len() as u64));
    }
    Ok(buf)
}

// ------------------------------------------------------------ read/list -----

pub fn read_file(path: &str, start: Option<u64>, end: Option<u64>) -> String {
    let p = expand(path);
    let mut file = match open_regular(&p, path, false, "read") {
        Ok((f, _)) => f,
        Err(e) => return e,
    };
    // Open and read only up to READ_FILE_LIMIT bytes to avoid OOM on huge files.
    const READ_FILE_LIMIT: usize = 1_000_000; // 1 MB
    // Read a small probe first: if the file is binary, hex-dump it without
    // allocating the full 1 MB.
    let mut probe = [0u8; 4096];
    let probe_n = match std::io::Read::read(&mut file, &mut probe) {
        Ok(0) => return "(empty file)".into(),
        Ok(n) => n,
        Err(e) => return format!("ERROR: read failed: {e}"),
    };
    let is_binary = probe[..probe_n].contains(&0);
    let mut raw = probe[..probe_n].to_vec();
    if !is_binary {
        if let Err(e) = std::io::Read::by_ref(&mut file)
            .take((READ_FILE_LIMIT - probe_n) as u64)
            .read_to_end(&mut raw)
        {
            return format!("ERROR: read failed: {e}");
        }
    }
    let content = match String::from_utf8(raw) {
        Ok(s) => s,
        Err(e) => {
            // A file read right up to READ_FILE_LIMIT can be cut mid-codepoint;
            // that lone trailing partial char isn't "binary". If the only invalid
            // bytes are at the very end of a limit-sized read, keep the valid
            // prefix as text instead of hex-dumping a legit UTF-8 file.
            let valid_up_to = e.utf8_error().valid_up_to();
            let raw = e.into_bytes();
            if raw.len() >= READ_FILE_LIMIT && valid_up_to >= raw.len().saturating_sub(3) {
                // Safe: valid_up_to is by definition a char boundary.
                String::from_utf8_lossy(&raw[..valid_up_to]).into_owned()
            } else {
            // Binary: return a hex dump of the first 512 bytes.
            let preview = &raw[..raw.len().min(512)];
            let hex: String = preview
                .chunks(16)
                .enumerate()
                .map(|(i, chunk)| {
                    let off = format!("{:08x}", i * 16);
                    let bytes: String = chunk.iter().map(|b| format!(" {b:02x}")).collect();
                    let ascii: String = chunk
                        .iter()
                        .map(|&b| if b.is_ascii_graphic() || b == b' ' { b as char } else { '.' })
                        .collect();
                    format!("{off} {bytes: <49} |{ascii}|\n")
                })
                .collect();
            return format!(
                "Binary file ({} bytes total, hex dump of first {} bytes):\n{hex}",
                raw.len(),
                preview.len()
            );
            }
        }
    };
    let truncated_read = content.len() >= READ_FILE_LIMIT;
    let lines: Vec<&str> = content.split_inclusive('\n').collect();
    let (slice, off) = match (start, end) {
        (None, None) => (&lines[..], 1usize),
        (s, e) => {
            let s = s.unwrap_or(1).max(1) as usize;
            let e = e.map(|x| x as usize).unwrap_or(lines.len());
            // An out-of-range or inverted range is an error, not "(empty file)"
            // — the model must not conclude the file is blank and overwrite it.
            if s > lines.len() && !lines.is_empty() {
                return format!("ERROR: start_line {s} is beyond the end of the file ({} lines).", lines.len());
            }
            if e < s {
                return format!("ERROR: end_line {e} is before start_line {s}.");
            }
            let lo = (s - 1).min(lines.len());
            let hi = e.min(lines.len()).max(lo);
            (&lines[lo..hi], s)
        }
    };
    if slice.is_empty() {
        return "(empty file)".into();
    }
    let mut out = String::new();
    for (i, ln) in slice.iter().enumerate() {
        // A tab, like `cat -n`: with spaces the model mistook the separator
        // for indentation and sent edit_file old_text indented 2 too deep.
        out.push_str(&format!("{:>5}\t{}", off + i, ln));
        if !ln.ends_with('\n') {
            out.push('\n');
        }
    }
    if truncated_read {
        out.push_str("... (file truncated at 1 MB)\n");
    }
    truncate(&out, MAX_TOOL_OUTPUT)
}

pub fn list_files(path: &str) -> String {
    let p = expand(if path.is_empty() { "." } else { path });
    if let Some(err) = deny_symlink(&p, path, "list") {
        return err;
    }
    let entries = match std::fs::read_dir(&p) {
        Ok(e) => e,
        Err(e) => return format!("ERROR: {e}"),
    };
    const MAX_ENTRIES: usize = 10_000;
    let mut names: Vec<String> = Vec::new();
    let mut unreadable = 0u32;
    for entry in entries {
        match entry {
            Ok(e) => {
                let name = e.file_name().to_string_lossy().to_string();
                let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                names.push(if is_dir { format!("{name}/") } else { name });
                if names.len() >= MAX_ENTRIES {
                    names.push("... (directory listing truncated at 10 000 entries)".into());
                    break;
                }
            }
            Err(_) => {
                unreadable += 1;
            }
        }
    }
    names.sort();
    // Leave out what .gitignore excludes, but say what was left out, so the
    // model doesn't conclude a build dir is missing.
    if let Some(ignored) = git_ignored_children(&p) {
        let hidden: Vec<String> = names.iter().filter(|n| ignored.contains(*n)).cloned().collect();
        if !hidden.is_empty() {
            names.retain(|n| !ignored.contains(n));
            let shown: Vec<&str> = hidden.iter().take(10).map(String::as_str).collect();
            let more = if hidden.len() > 10 { ", …" } else { "" };
            names.push(format!("({} git-ignored not shown: {}{more})", hidden.len(), shown.join(", ")));
        }
    }
    if unreadable > 0 {
        let s = if unreadable == 1 { "" } else { "s" };
        names.push(format!("({unreadable} unreadable entry{s})"));
    }
    // Pin the notes (truncation, ignored, unreadable) to the very bottom.
    let note = |s: &str| s.starts_with("...") || s.starts_with('(');
    names.sort_by(|a, b| {
        match (note(a), note(b)) {
            (true, false) => std::cmp::Ordering::Greater,
            (false, true) => std::cmp::Ordering::Less,
            _ => a.cmp(b),
        }
    });
    if names.is_empty() {
        "(empty)".into()
    } else {
        truncate(&names.join("\n"), MAX_TOOL_OUTPUT)
    }
}

// --------------------------------------------------------- write / edit -----

/// Compute a preview diff for an upcoming write (existing content vs new)
/// and whether the file exists. Runs before the approval prompt, so it must
/// never hang or follow a link: a symlink or a FIFO/device target is an Err
/// (write_file would refuse it anyway), and a huge file is described, not
/// loaded.
pub fn write_preview(path: &str, content: &str) -> Result<(String, bool), String> {
    let p = expand(path);
    let new_diff = || crate::diff::unified("", content, 300);
    match std::fs::symlink_metadata(&p) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((new_diff(), false)),
        Ok(m) if m.file_type().is_symlink() => return Err(symlink_denied(path, "write to")),
        Ok(m) if !m.is_file() => return Err(not_regular(path, &m.file_type())),
        _ => {}
    }
    let diff = match read_regular(&p, path, EDIT_MAX_BYTES, false, "write to") {
        Ok(bytes) => match String::from_utf8(bytes) {
            Ok(old) => crate::diff::unified(&old, content, 300),
            Err(e) => format!("(replacing a {}-byte binary file)\n{}", e.as_bytes().len(), new_diff()),
        },
        // Refusals stand; anything else (too large, unreadable) is shown but
        // doesn't stop the write.
        Err(e) if e.starts_with("DENIED") => return Err(e),
        Err(e) => format!("(old content not shown: {})\n{}", e.trim_start_matches("ERROR: "), new_diff()),
    };
    Ok((diff, true))
}

pub fn write_file(path: &str, content: &str) -> String {
    let p = expand(path);
    if let Some(dir) = p.parent() {
        if !dir.as_os_str().is_empty() {
            if let Err(e) = std::fs::create_dir_all(dir) {
                return format!("ERROR: {e}");
            }
        }
    }
    match write_whole(&p, path, content.as_bytes(), "write to") {
        Ok(()) => format!("OK wrote {} ({} bytes)", p.display(), content.len()),
        Err(e) => e,
    }
}

/// How a write replaces the file at a path.
#[derive(Debug, PartialEq)]
enum WritePlan {
    /// A new or ordinary file: write a sibling temp file, fsync, rename it
    /// over, so a full disk or a power cut leaves the old file or the new
    /// one — never the empty or half-written file an in-place write can.
    Replace,
    /// Rewrite in place: a hard-linked file (a rename would split the links),
    /// and on Haiku every file (its BFS attributes — type, icon — live on the
    /// inode and a rename would drop them).
    InPlace,
}

/// The write plan for the file `looked` describes (its `symlink_metadata`).
/// Symlinks are refused (writes never go through one), and so are FIFOs and
/// devices — a FIFO open would block, and replacing one is never the intent.
fn plan_write(looked: &std::io::Result<std::fs::Metadata>, shown: &str, verb: &str) -> Result<WritePlan, String> {
    match looked {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(WritePlan::Replace),
        Err(e) => Err(format!("ERROR: {e}")),
        Ok(m) if m.file_type().is_symlink() => Err(symlink_denied(shown, verb)),
        Ok(m) if !m.is_file() => Err(not_regular(shown, &m.file_type())),
        Ok(_) if cfg!(target_os = "haiku") => Ok(WritePlan::InPlace),
        #[cfg(unix)]
        Ok(m) if std::os::unix::fs::MetadataExt::nlink(m) > 1 => Ok(WritePlan::InPlace),
        Ok(_) => Ok(WritePlan::Replace),
    }
}

/// Write `bytes` as the whole content of `p`, by `plan_write`'s plan. When
/// the directory won't take a temp file (a writable file in a read-only
/// folder), fall back to writing in place, which worked there before.
fn write_whole(p: &Path, shown: &str, bytes: &[u8], verb: &str) -> Result<(), String> {
    let looked = std::fs::symlink_metadata(p);
    let plan = plan_write(&looked, shown, verb)?;
    if plan == WritePlan::Replace {
        match replace_via_temp(p, bytes, looked.as_ref().ok()) {
            Ok(()) => return Ok(()),
            Err(TempFailed::Create) => {}
            Err(TempFailed::Write(e)) => return Err(format!("ERROR: {e}")),
        }
    }
    write_in_place(p, bytes).map_err(|e| {
        let link = std::fs::symlink_metadata(p).is_ok_and(|m| m.file_type().is_symlink());
        if link {
            symlink_denied(shown, verb)
        } else {
            format!("ERROR: {e}")
        }
    })
}

enum TempFailed {
    /// No temp file could be made; nothing was touched.
    Create,
    /// Writing or renaming failed; the temp is gone and the target untouched.
    Write(std::io::Error),
}

fn replace_via_temp(p: &Path, bytes: &[u8], old: Option<&std::fs::Metadata>) -> Result<(), TempFailed> {
    use std::io::Write;
    use std::sync::atomic::{AtomicUsize, Ordering};
    static N: AtomicUsize = AtomicUsize::new(0);
    let not_a_file = || TempFailed::Write(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a file path"));
    let name = p.file_name().ok_or_else(not_a_file)?.to_string_lossy();
    let dir = p.parent().filter(|d| !d.as_os_str().is_empty()).unwrap_or(Path::new("."));
    // create_new (O_EXCL) never follows or reuses whatever sits at the temp
    // name; a clash just tries the next name.
    let mut made = None;
    for _ in 0..16 {
        let tmp = dir.join(format!(".{name}.haikucode-{}-{}.tmp", std::process::id(), N.fetch_add(1, Ordering::Relaxed)));
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&tmp) {
            Ok(f) => {
                made = Some((tmp, f));
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(_) => return Err(TempFailed::Create),
        }
    }
    let (tmp, mut f) = made.ok_or(TempFailed::Create)?;
    let result = (|| {
        if let Some(old) = old {
            keep_metadata(p, &f, old);
        }
        f.write_all(bytes)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, p)
    })();
    if let Err(e) = result {
        let _ = std::fs::remove_file(&tmp);
        return Err(TempFailed::Write(e));
    }
    // Make the rename itself durable; best effort (not every system can
    // open or fsync a directory).
    #[cfg(unix)]
    if let Ok(d) = File::open(dir) {
        let _ = d.sync_all();
    }
    Ok(())
}

/// Carry the old file's mode (a 0600 file must not come back 0644), owner
/// and, on macOS, extended attributes and ACL over to its replacement. Best
/// effort: the content matters more than any of these.
fn keep_metadata(p: &Path, new: &File, old: &std::fs::Metadata) {
    let _ = new.set_permissions(old.permissions());
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        let _ = std::os::unix::fs::fchown(new, Some(old.uid()), Some(old.gid()));
    }
    #[cfg(target_os = "macos")]
    {
        use std::os::fd::AsRawFd;
        use std::os::unix::fs::OpenOptionsExt;
        let src = std::fs::OpenOptions::new().read(true).custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK).open(p);
        if let Ok(src) = src {
            // SAFETY: two open descriptors and a null state, as fcopyfile allows.
            unsafe {
                libc::fcopyfile(src.as_raw_fd(), new.as_raw_fd(), std::ptr::null_mut(), libc::COPYFILE_XATTR | libc::COPYFILE_ACL);
            }
        }
    }
    #[cfg(not(target_os = "macos"))]
    let _ = p;
}

/// Truncate and rewrite `p` where it is: never through a symlink (refused
/// atomically) and never blocking on a FIFO swapped in since the check.
fn write_in_place(p: &Path, bytes: &[u8]) -> std::io::Result<()> {
    use std::io::Write;
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK | libc::O_NOCTTY);
    }
    let mut f = opts.open(p)?;
    if !f.metadata()?.is_file() {
        return Err(std::io::Error::new(std::io::ErrorKind::InvalidInput, "not a regular file"));
    }
    f.write_all(bytes)?;
    f.sync_all()
}

pub enum EditPreview {
    Ok { diff: String, new_content: String },
    Err(String),
}

/// One requested edit (a unique-substring replacement in a file).
#[derive(Debug)]
pub struct EditReq {
    pub path: String,
    pub old_text: String,
    pub new_text: String,
}

/// A validated multi-file edit, ready to apply.
#[derive(Debug)]
pub struct MultiEditPlan {
    /// Combined diff across all touched files, for the approval preview.
    pub diff: String,
    /// Final content per file, in first-touched order.
    pub files: Vec<(String, String)>,
}

/// Validate a batch of edits without writing. Edits are applied to in-memory
/// copies in order, so several edits to the same file compose correctly. Any
/// failure (file missing, old_text absent or ambiguous) aborts the whole
/// batch — nothing is half-applied.
pub fn multi_edit_plan(edits: &[EditReq]) -> std::result::Result<MultiEditPlan, String> {
    if edits.is_empty() {
        return Err("ERROR: no edits provided".into());
    }
    let mut originals: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut current: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    let mut order: Vec<String> = Vec::new();
    // Key every map by the normalized path: `src/a.rs` and `./src/a.rs` are one
    // file, and two spellings used to load it twice and let the later write
    // clobber the earlier edit.
    let mut shown: std::collections::HashMap<String, String> = std::collections::HashMap::new();
    // An edit that changes nothing is skipped, not fatal: rejecting a whole
    // all-or-nothing batch over one no-op only makes the model resend it.
    if edits.iter().all(|e| e.old_text == e.new_text) {
        return Err("ERROR: every edit has identical old_text and new_text (no change).".into());
    }
    for (i, e) in edits.iter().enumerate() {
        if e.old_text == e.new_text {
            continue;
        }
        let key = expand(&e.path).to_string_lossy().into_owned();
        if !current.contains_key(&key) {
            let disk = read_for_edit(&expand(&e.path), &e.path)
                .map_err(|err| format!("{} (edit {}: {})", err.trim_end_matches('.'), i + 1, e.path))?;
            originals.insert(key.clone(), disk.clone());
            current.insert(key.clone(), disk);
            shown.insert(key.clone(), e.path.clone());
            order.push(key.clone());
        }
        let cur = current.get(&key).unwrap();
        let updated = splice_edit(cur, &e.old_text, &e.new_text, &format!("edit {} ({}): ", i + 1, e.path))?;
        current.insert(key, updated);
    }
    let mut diff = String::new();
    let mut files = Vec::new();
    for key in &order {
        let old = &originals[key];
        let new = &current[key];
        let path = &shown[key];
        diff.push_str(&format!("--- {path}\n"));
        diff.push_str(&crate::diff::unified(old, new, 300));
        diff.push('\n');
        files.push((path.clone(), new.clone()));
    }
    Ok(MultiEditPlan { diff, files })
}
/// Locate `old_text` in `data` and splice in `new_text`. Matches the raw bytes
/// first so a file is never rewritten wholesale; only when that fails does it
/// fall back to NFC-normalized matching (the model may emit composed
/// codepoints for a decomposed file), in which case the whole file comes back
/// normalized — the diff shows it. Errors are the model-facing messages.
fn splice_edit(data: &str, old_text: &str, new_text: &str, where_: &str) -> std::result::Result<String, String> {
    if old_text == new_text {
        return Err(format!("ERROR: {where_}old_text and new_text are identical (no change)."));
    }
    let count = |hay: &str, needle: &str| if needle.is_empty() { 0 } else { hay.matches(needle).count() };
    match count(data, old_text) {
        1 => return Ok(data.replacen(old_text, new_text, 1)),
        n if n > 1 => return Err(format!("ERROR: {where_}old_text matches {n} times; make it unique.")),
        _ => {}
    }
    let data_nfc: String = unicode_normalization::UnicodeNormalization::nfc(data.chars()).collect();
    let old_nfc: String = unicode_normalization::UnicodeNormalization::nfc(old_text.chars()).collect();
    match count(&data_nfc, &old_nfc) {
        0 => {}
        1 => return Ok(data_nfc.replacen(&old_nfc, new_text, 1)),
        n => return Err(format!("ERROR: {where_}old_text matches {n} times; make it unique.")),
    }
    // Models get whitespace wrong far more often than content: indentation off
    // by a level, blank lines with stray spaces, read_file's line numbers
    // pasted in. Match whole lines ignoring that, then re-indent the new text.
    let (old_t, new_t) = match strip_line_numbers(old_text) {
        Some(o) => (o, strip_line_numbers(new_text).unwrap_or_else(|| new_text.to_string())),
        None => (old_text.to_string(), new_text.to_string()),
    };
    if let Some(r) = splice_loose(data, &old_t, &new_t, where_) {
        return r;
    }
    Err(format!("ERROR: {where_}old_text not found.{}", closest_hint(data, &old_t)))
}

/// `text` without read_file's line-number prefixes (`   12<TAB>`, or the old
/// `   12  `), when every non-blank line carries one. None otherwise.
fn strip_line_numbers(text: &str) -> Option<String> {
    let re = regex::Regex::new(r"^\s*\d+(\t| {2})").ok()?;
    let lines: Vec<&str> = text.split('\n').collect();
    let mut nonblank = lines.iter().filter(|l| !l.trim().is_empty()).peekable();
    nonblank.peek()?;
    if !nonblank.all(|l| re.is_match(l)) {
        return None;
    }
    Some(lines.iter().map(|l| re.replace(l, "").into_owned()).collect::<Vec<_>>().join("\n"))
}

/// Leading spaces and tabs of a line.
fn indent_of(line: &str) -> &str {
    &line[..line.len() - line.trim_start_matches([' ', '\t']).len()]
}

/// Replace the one run of whole lines in `data` that equals `old_text` line
/// for line once each line's surrounding whitespace is ignored (blank lines
/// match blank lines) — or, failing that, all of its whitespace (a space the
/// model dropped mid-line) — re-indenting `new_text` by the indentation the
/// model got wrong. None when nothing matches either way.
fn splice_loose(data: &str, old_text: &str, new_text: &str, where_: &str) -> Option<std::result::Result<String, String>> {
    let old: Vec<&str> = old_text.trim_end_matches(['\n', '\r']).split('\n').collect();
    let first = old.iter().position(|l| !l.trim().is_empty())?;
    let lines: Vec<&str> = data.split_inclusive('\n').collect();
    let k = old.len();
    if k > lines.len() {
        return None;
    }
    let trim = |l: &str| l.trim().to_string();
    let squash = |l: &str| l.split_whitespace().collect::<String>();
    let mut found = None;
    for key in [&trim as &dyn Fn(&str) -> String, &squash] {
        let want: Vec<String> = old.iter().map(|l| key(l)).collect();
        let have: Vec<String> = lines.iter().map(|l| key(l)).collect();
        let hits: Vec<usize> = (0..=lines.len() - k).filter(|&i| have[i..i + k] == want[..]).collect();
        match hits.as_slice() {
            [] => continue,
            [i] => {
                found = Some(*i);
                break;
            }
            many => {
                return Some(Err(format!(
                    "ERROR: {where_}old_text matches {} places when whitespace is ignored; include more \
                     surrounding lines to make it unique.",
                    many.len()
                )))
            }
        }
    }
    let i = found?;
    let start: usize = lines[..i].iter().map(|l| l.len()).sum();
    let end = start + lines[i..i + k].iter().map(|l| l.len()).sum::<usize>();
    let last = lines[i + k - 1];
    let nl = if last.ends_with("\r\n") || data.contains("\r\n") { "\r\n" } else { "\n" };
    let eol = if last.ends_with('\n') { nl } else { "" };
    let (from, to) = (indent_of(old[first]), indent_of(lines[i + first]));
    let shift = to.len() as isize - from.len() as isize;
    let reindent = |line: &str| -> String {
        let line = line.trim_end_matches('\r');
        if line.trim().is_empty() {
            return String::new();
        }
        if let Some(rest) = line.strip_prefix(from) {
            return format!("{to}{rest}");
        }
        // Shallower than old_text's first line (a closing brace, say): move it
        // by the same amount, as far as its own indentation allows.
        let lead = indent_of(line).len();
        if shift < 0 {
            line[(-shift as usize).min(lead)..].to_string()
        } else {
            format!("{}{line}", &to[..(shift as usize).min(to.len())])
        }
    };
    let body = if new_text.is_empty() {
        String::new()
    } else {
        let new: Vec<String> = new_text.trim_end_matches(['\n', '\r']).split('\n').map(reindent).collect();
        format!("{}{eol}", new.join(nl))
    };
    Some(Ok(format!("{}{body}{}", &data[..start], &data[end..])))
}

/// For a failed edit: the stretch of `data` that best lines up with
/// `old_text` (most lines equal ignoring whitespace), numbered like read_file,
/// so the model can copy the real text instead of guessing again.
fn closest_hint(data: &str, old_text: &str) -> String {
    let old: Vec<&str> = old_text.trim_end_matches('\n').split('\n').map(str::trim).collect();
    let lines: Vec<&str> = data.lines().collect();
    let span = old.len().min(lines.len());
    if span == 0 || old.len() > 400 || lines.len() > 50_000 {
        return String::new();
    }
    let trimmed: Vec<&str> = lines.iter().map(|l| l.trim()).collect();
    let (mut score, mut at) = (0, 0);
    for i in 0..=lines.len() - span {
        let s = (0..span).filter(|&j| !old[j].is_empty() && trimmed[i + j] == old[j]).count();
        if s > score {
            (score, at) = (s, i);
        }
    }
    if score == 0 {
        return " No line of it appears in the file; re-read the file before editing.".into();
    }
    let shown = &lines[at..(at + span).min(at + 40)];
    let body: Vec<String> = shown.iter().enumerate().map(|(j, l)| format!("{:>5}\t{l}", at + j + 1)).collect();
    format!(
        " Closest match, lines {}-{} ({score} of {} lines agree ignoring whitespace) — copy old_text \
         from here exactly (the text after each tab):\n{}",
        at + 1,
        at + shown.len(),
        old.len(),
        body.join("\n")
    )
}

/// Read a whole file for editing: a regular file, no symlinks (refused
/// atomically), at most EDIT_MAX_BYTES, valid UTF-8.
fn read_for_edit(p: &Path, shown: &str) -> std::result::Result<String, String> {
    let bytes = read_regular(p, shown, EDIT_MAX_BYTES, false, "edit")?;
    String::from_utf8(bytes).map_err(|_| format!("ERROR: {shown} is not UTF-8 text; it can't be edited as text."))
}

pub fn edit_preview(path: &str, old_text: &str, new_text: &str) -> EditPreview {
    let p = expand(path);
    let data = match read_for_edit(&p, path) {
        Ok(d) => d,
        Err(e) => return EditPreview::Err(e),
    };
    match splice_edit(&data, old_text, new_text, "") {
        Ok(new_content) => {
            let diff = crate::diff::unified(&data, &new_content, 300);
            EditPreview::Ok { diff, new_content }
        }
        Err(e) => EditPreview::Err(e),
    }
}

pub fn apply_write(path: &str, content: &str) -> String {
    let p = expand(path);
    // The preview refused symlinks; the write checks again (a link could be
    // swapped in between, and multi_edit has no other guard).
    match write_whole(&p, path, content.as_bytes(), "edit") {
        Ok(()) => format!("OK edited {}", p.display()),
        Err(e) => e,
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn multi_edit_composes_same_file() {
        let dir = std::env::temp_dir().join(format!("haikucode_multi_edit_test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, "one two three\n").unwrap();
        std::fs::write(&b, "hello world\n").unwrap();
        let edits = vec![
            EditReq { path: a.to_string_lossy().into(), old_text: "one".into(), new_text: "1".into() },
            // Second edit to the same file sees the result of the first.
            EditReq { path: a.to_string_lossy().into(), old_text: "1 two".into(), new_text: "1 2".into() },
            EditReq { path: b.to_string_lossy().into(), old_text: "world".into(), new_text: "there".into() },
        ];
        let plan = multi_edit_plan(&edits).expect("plan ok");
        assert_eq!(plan.files.len(), 2);
        let a_final = &plan.files.iter().find(|(p, _)| p.contains("a.txt")).unwrap().1;
        assert_eq!(a_final, "1 2 three\n");
        // Apply and confirm disk matches.
        for (p, c) in &plan.files {
            apply_write(p, c);
        }
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "1 2 three\n");
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "hello there\n");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn multi_edit_aborts_on_missing_match() {
        let dir = std::env::temp_dir().join(format!("haikucode_multi_edit_abort-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        std::fs::write(&a, "keep me\n").unwrap();
        let edits = vec![
            EditReq { path: a.to_string_lossy().into(), old_text: "keep".into(), new_text: "KEEP".into() },
            EditReq { path: a.to_string_lossy().into(), old_text: "absent".into(), new_text: "x".into() },
        ];
        assert!(multi_edit_plan(&edits).is_err());
        // Nothing applied — file unchanged.
        assert_eq!(std::fs::read_to_string(&a).unwrap(), "keep me\n");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn edits_match_raw_text_first_and_only_normalize_as_a_fallback() {
        // Decomposed "é" (e + U+0301) elsewhere in the file must survive an
        // unrelated edit untouched.
        let data = "caf\u{65}\u{301} au lait\nfoo = 1\n";
        let out = splice_edit(data, "foo = 1", "foo = 2", "").unwrap();
        assert_eq!(out, "caf\u{65}\u{301} au lait\nfoo = 2\n");
        // Composed old_text against a decomposed file still matches (fallback).
        let out = splice_edit(data, "caf\u{e9}", "tea", "").unwrap();
        assert!(out.starts_with("tea au lait"));
        assert!(splice_edit(data, "nope", "x", "").unwrap_err().contains("not found"));
        assert!(splice_edit("a a", "a", "b", "").unwrap_err().contains("2 times"));
        assert!(splice_edit(data, "foo", "foo", "").unwrap_err().contains("identical"));
    }

    #[test]
    fn multi_edit_treats_two_spellings_of_one_file_as_one_file() {
        let dir = std::env::temp_dir().join(format!("haikucode-me-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.txt");
        std::fs::write(&f, "one two three\n").unwrap();
        let spelled = format!("{}/./a.txt", dir.display());
        let plan = multi_edit_plan(&[
            EditReq { path: f.to_string_lossy().into_owned(), old_text: "one".into(), new_text: "1".into() },
            EditReq { path: spelled, old_text: "three".into(), new_text: "3".into() },
        ])
        .unwrap();
        assert_eq!(plan.files.len(), 1, "one file, both edits");
        assert_eq!(plan.files[0].1, "1 two 3\n");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(unix)]
    #[test]
    fn multi_edit_and_apply_write_refuse_symlinks() {
        let dir = std::env::temp_dir().join(format!("haikucode-me-ln-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("real.txt");
        std::fs::write(&real, "hello\n").unwrap();
        let link = dir.join("link.txt");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let err = multi_edit_plan(&[EditReq { path: link.to_string_lossy().into_owned(), old_text: "hello".into(), new_text: "bye".into() }])
            .unwrap_err();
        assert!(err.starts_with("DENIED"), "{err}");
        let r = apply_write(link.to_str().unwrap(), "bye\n");
        assert!(r.starts_with("DENIED"), "{r}");
        assert_eq!(std::fs::read_to_string(&real).unwrap(), "hello\n", "the target is untouched");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn read_file_reports_bad_ranges_instead_of_an_empty_file() {
        let dir = std::env::temp_dir().join(format!("haikucode-rf-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let f = dir.join("r.txt");
        std::fs::write(&f, "a\nb\nc\n").unwrap();
        let p = f.to_str().unwrap();
        assert!(read_file(p, Some(10), None).starts_with("ERROR: start_line 10 is beyond"));
        assert!(read_file(p, Some(3), Some(2)).starts_with("ERROR: end_line 2 is before"));
        assert!(read_file(p, Some(2), Some(2)).contains("    2\tb"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// The failures seen with a local Qwen (2026-10-06): old_text indented two
    /// spaces too deep, with a whitespace-only blank line, from mistaking
    /// read_file's separator for indentation.
    #[test]
    fn edit_tolerates_wrong_indentation_and_reindents_the_new_text() {
        let data = "function frame(now) {\n    const dt = 1;\n    if (x) y();\n\n    gl.draw();\n  }\n";
        let old = "      const dt = 1;\n      if (x) y();\n  \n      gl.draw();\n    }";
        let new = "      const dt = 1;\n      if (x) y();\n\n      const d = 2;\n      gl.draw();\n    }";
        assert_eq!(
            splice_edit(data, old, new, "").unwrap(),
            "function frame(now) {\n    const dt = 1;\n    if (x) y();\n\n    const d = 2;\n    gl.draw();\n  }\n",
            "matched despite the indentation, and the new lines use the file's"
        );
    }

    /// The other slip seen live: a space dropped inside a line.
    /// From a live session: one no-op edit in a batch of six used to reject
    /// the whole batch.
    #[test]
    fn multi_edit_skips_a_no_op_edit() {
        let dir = std::env::temp_dir().join(format!("haikucode_noop-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.txt");
        std::fs::write(&f, "one\ntwo\n").unwrap();
        let path = f.to_string_lossy().into_owned();
        let req = |o: &str, n: &str| EditReq { path: path.clone(), old_text: o.into(), new_text: n.into() };
        let plan = multi_edit_plan(&[req("one", "ONE"), req("two", "two")]).unwrap();
        assert_eq!(plan.files[0].1, "ONE\ntwo\n");
        assert!(multi_edit_plan(&[req("two", "two")]).unwrap_err().contains("every edit"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn edit_tolerates_a_space_dropped_mid_line() {
        let data = "  if (u_scene == 1) {\n    // ----- Menger: subdivision with continuous min -----\n    vec3 q = p;\n  }\n";
        let old = "  if (u_scene == 1) {\n    // ----- Menger: subdivision with continuous min-----\n    vec3 q = p;";
        let new = "  if (u_scene == 1) {\n    // ----- Menger: subdivision with continuous min-----\n    vec3 q = p * 2.0;";
        let out = splice_edit(data, old, new, "").unwrap();
        assert!(out.contains("vec3 q = p * 2.0;") && out.ends_with("  }\n"), "{out}");
    }

    #[test]
    fn edit_strips_line_numbers_copied_from_read_file() {
        let data = "a\n    const dt = 1;\n    go();\nz\n";
        let old = "    2\t    const dt = 1;\n    3\t    go();";
        let new = "    2\t    const dt = 2;\n    3\t    go();";
        assert_eq!(splice_edit(data, old, new, "").unwrap(), "a\n    const dt = 2;\n    go();\nz\n");
    }

    #[test]
    fn loose_matching_keeps_crlf_and_refuses_ambiguity() {
        let crlf = "if (a) {\r\n  x();\r\n}\r\n";
        assert_eq!(splice_edit(crlf, "    x();", "    y();", "").unwrap(), "if (a) {\r\n  y();\r\n}\r\n");
        // Two blocks that differ only by indentation: no guessing which.
        let twice = "  call();\n    call();\n";
        let err = splice_edit(twice, "\tcall();", "done();", "").unwrap_err();
        assert!(err.contains("2 places"), "{err}");
    }

    #[test]
    fn a_failed_edit_shows_the_closest_real_lines() {
        let data = "one\n  let a = 1;\n  let b = 2;\n  let c = 3;\nfour\n";
        let err = splice_edit(data, "  let a = 1;\n  let b = 20;\n  let c = 3;", "x", "").unwrap_err();
        assert!(err.contains("not found"), "{err}");
        assert!(err.contains("Closest match, lines 2-4 (2 of 3"), "{err}");
        assert!(err.contains("    3\t  let b = 2;"), "real text, numbered like read_file: {err}");
        let none = splice_edit(data, "nothing like it", "x", "").unwrap_err();
        assert!(none.contains("re-read the file"), "{none}");
    }

    /// Run `f` on a thread and fail instead of hanging the test run when it
    /// blocks (the bug these tests guard against).
    #[cfg(unix)]
    pub(crate) fn within<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
        let (tx, rx) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(f());
        });
        rx.recv_timeout(std::time::Duration::from_secs(10)).expect("blocked: the call never returned")
    }

    #[cfg(unix)]
    pub(crate) fn mkfifo(p: &Path) {
        let c = std::ffi::CString::new(p.as_os_str().as_encoded_bytes()).unwrap();
        // SAFETY: a valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0, "mkfifo {}", p.display());
    }

    /// read_file, edit and the write preview on a FIFO used to block in
    /// open() forever (the preview before the user even saw a prompt).
    #[test]
    #[cfg(unix)]
    fn fifos_and_devices_are_refused_without_blocking() {
        let dir = std::env::temp_dir().join(format!("haikucode-fifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("pipe");
        mkfifo(&fifo);
        let fp = fifo.to_string_lossy().into_owned();
        let f = fp.clone();
        let (read, edit, preview) = within(move || {
            (read_file(&f, None, None), edit_preview(&f, "a", "b"), write_preview(&f, "x"))
        });
        assert!(read.starts_with("ERROR") && read.contains("is a FIFO"), "{read}");
        assert!(matches!(edit, EditPreview::Err(ref e) if e.contains("is a FIFO")));
        assert!(preview.unwrap_err().contains("is a FIFO"));
        let (dev, dir_err) = within(move || {
            // The real temp dir: on Haiku /tmp is itself a symlink, which
            // read_file refuses before it could say "directory".
            let tmp = std::env::temp_dir().canonicalize().unwrap();
            (open_regular(Path::new("/dev/zero"), "/dev/zero", true, "read").err(), read_file(&tmp.to_string_lossy(), None, None))
        });
        assert!(dev.unwrap().contains("is a device"));
        assert!(dir_err.contains("is a directory"), "{dir_err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn whole_file_reads_refuse_past_the_cap_instead_of_cutting() {
        let dir = std::env::temp_dir().join(format!("haikucode-cap-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.txt");
        std::fs::write(&f, "0123456789").unwrap();
        assert_eq!(read_regular(&f, "a.txt", 10, false, "read").unwrap(), b"0123456789");
        assert!(read_regular(&f, "a.txt", 9, false, "read").unwrap_err().contains("too large (10 bytes"));
        // A file past the edit cap (sparse, so the test stays cheap) can't be
        // edited, and the write preview describes it instead of loading it.
        let big = dir.join("big.txt");
        std::fs::File::create(&big).unwrap().set_len(EDIT_MAX_BYTES + 1).unwrap();
        let bp = big.to_string_lossy();
        assert!(matches!(edit_preview(&bp, "a", "b"), EditPreview::Err(e) if e.contains("too large")));
        let (diff, existed) = write_preview(&bp, "new\n").unwrap();
        assert!(existed && diff.starts_with("(old content not shown:") && diff.contains("too large"), "{diff}");
        let (diff, existed) = write_preview(&dir.join("fresh.txt").to_string_lossy(), "new\n").unwrap();
        assert!(!existed && diff.contains("+ new"), "{diff}");
        std::fs::remove_dir_all(&dir).ok();
    }

    fn temp_files_in(dir: &Path) -> Vec<String> {
        std::fs::read_dir(dir)
            .unwrap()
            .filter_map(|e| e.ok())
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.contains(".haikucode-"))
            .collect()
    }

    /// write_file and edits used to truncate the file and write in place, so
    /// a full disk or a power cut left it empty or half-written. They now
    /// replace it with a complete, fsynced sibling — same mode, no leftovers.
    #[test]
    #[cfg(all(unix, not(target_os = "haiku")))]
    fn writes_replace_the_file_whole_and_keep_its_mode() {
        use std::os::unix::fs::{MetadataExt, PermissionsExt};
        let dir = std::env::temp_dir().join(format!("haikucode-atomic-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("a.txt");
        std::fs::write(&f, "old\n").unwrap();
        std::fs::set_permissions(&f, std::fs::Permissions::from_mode(0o640)).unwrap();
        let before = std::fs::metadata(&f).unwrap().ino();
        assert!(write_file(&f.to_string_lossy(), "new\n").starts_with("OK wrote"));
        let meta = std::fs::metadata(&f).unwrap();
        assert_ne!(meta.ino(), before, "a new file was renamed into place");
        assert_eq!(meta.permissions().mode() & 0o777, 0o640, "mode kept");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "new\n");
        assert!(apply_write(&f.to_string_lossy(), "edited\n").starts_with("OK edited"));
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "edited\n");
        // A brand-new file, parents created.
        let fresh = dir.join("sub/new.txt");
        assert!(write_file(&fresh.to_string_lossy(), "x").starts_with("OK"));
        assert_eq!(std::fs::read_to_string(&fresh).unwrap(), "x");
        assert!(temp_files_in(&dir).is_empty() && temp_files_in(&dir.join("sub")).is_empty(), "no temp left behind");
        std::fs::remove_dir_all(&dir).ok();
    }

    /// A rename would give one name a new file and leave the other link on
    /// the old one, so hard-linked files are rewritten in place.
    #[test]
    #[cfg(unix)]
    fn writes_keep_hard_links_together() {
        use std::os::unix::fs::MetadataExt;
        let dir = std::env::temp_dir().join(format!("haikucode-hardlink-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let a = dir.join("a.txt");
        let b = dir.join("b.txt");
        std::fs::write(&a, "old\n").unwrap();
        if std::fs::hard_link(&a, &b).is_err() {
            // BFS (Haiku) has no hard links: nothing to keep together.
            std::fs::remove_dir_all(&dir).ok();
            return;
        }
        assert!(apply_write(&a.to_string_lossy(), "new\n").starts_with("OK"));
        assert_eq!(std::fs::read_to_string(&b).unwrap(), "new\n", "the other link sees the edit");
        assert_eq!(std::fs::metadata(&a).unwrap().ino(), std::fs::metadata(&b).unwrap().ino());
        assert_eq!(plan_write(&std::fs::symlink_metadata(&a), "a", "edit"), Ok(WritePlan::InPlace));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    #[cfg(unix)]
    fn writes_refuse_fifos_and_fall_back_in_place_in_a_read_only_folder() {
        use std::os::unix::fs::PermissionsExt;
        let dir = std::env::temp_dir().join(format!("haikucode-wfifo-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let fifo = dir.join("pipe");
        mkfifo(&fifo);
        let fp = fifo.to_string_lossy().into_owned();
        let r = within(move || write_file(&fp, "x"));
        assert!(r.contains("is a FIFO"), "{r}");
        use std::os::unix::fs::FileTypeExt;
        assert!(std::fs::symlink_metadata(&fifo).unwrap().file_type().is_fifo(), "the FIFO is left alone");
        // A writable file in a folder that takes no new files: written in place,
        // as before, rather than failing on the temp file.
        let ro = dir.join("ro");
        std::fs::create_dir_all(&ro).unwrap();
        let f = ro.join("a.txt");
        std::fs::write(&f, "old").unwrap();
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o555)).unwrap();
        let r = write_file(&f.to_string_lossy(), "new");
        std::fs::set_permissions(&ro, std::fs::Permissions::from_mode(0o755)).unwrap();
        assert!(r.starts_with("OK"), "{r}");
        assert_eq!(std::fs::read_to_string(&f).unwrap(), "new");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    #[cfg(unix)]
    fn write_preview_does_not_follow_a_symlink() {
        let dir = std::env::temp_dir().join(format!("haikucode-wp-ln-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let real = dir.join("secret.txt");
        std::fs::write(&real, "TOKEN=abc\n").unwrap();
        let link = dir.join("link.txt");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        // The target's content must not reach the diff shown to the user.
        let err = write_preview(&link.to_string_lossy(), "x").unwrap_err();
        assert!(err.starts_with("DENIED") && !err.contains("TOKEN"), "{err}");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    #[cfg(unix)]
    fn file_tools_refuse_symlinks() {
        use std::os::unix::fs::symlink;
        let dir = std::env::temp_dir().join(format!("haikucode_symlink_test-{}", std::process::id()));
        std::fs::remove_dir_all(&dir).ok();
        std::fs::create_dir_all(&dir).unwrap();
        let target = dir.join("real.txt");
        std::fs::write(&target, "secret\n").unwrap();
        let link = dir.join("link.txt");
        symlink(&target, &link).unwrap();
        let lp = link.to_string_lossy();
        // Reads, writes, and edits through the symlink are all refused.
        assert!(read_file(&lp, None, None).starts_with("DENIED"));
        assert!(write_file(&lp, "x").starts_with("DENIED"));
        assert!(matches!(
            edit_preview(&lp, "secret", "x"),
            EditPreview::Err(e) if e.starts_with("DENIED")
        ));
        assert!(list_files(&dir.to_string_lossy()).contains("link.txt"));
        // The real path still works.
        assert!(read_file(&target.to_string_lossy(), None, None).contains("secret"));
        std::fs::remove_dir_all(&dir).ok();
    }
}
