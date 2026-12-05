//! Where things live: the config dir (and picoder adoption), atomic writes,
//! settings layers, history and session paths.

use super::*;

/// Haiku keeps per-user settings in `~/config/settings` (B_USER_SETTINGS_DIRECTORY);
/// other hosts (the dev Mac, CI) use the XDG-style `~/.config`.
#[cfg(target_os = "haiku")]
const CONFIG_SUBDIR: &str = "config/settings/haikucode";
#[cfg(not(target_os = "haiku"))]
const CONFIG_SUBDIR: &str = ".config/haikucode";

pub fn config_dir() -> PathBuf {
    let home = std::env::var("HOME").unwrap_or_else(|_| ".".into());
    PathBuf::from(home).join(CONFIG_SUBDIR)
}

/// On first run on a host that had picoder (which Haiku Code replaces), copy
/// its settings, memory, history, sessions, skills and commands from
/// `~/.config/picoder` so nothing has to be set up again. Leaves picoder's
/// directory as it was; does nothing once `config_dir()` exists. Returns a
/// line saying what happened.
pub fn adopt_picoder() -> Option<String> {
    if cfg!(target_os = "haiku") || cfg!(test) {
        return None;
    }
    let home = PathBuf::from(std::env::var("HOME").ok()?);
    adopt_picoder_from(&home.join(".config/picoder"), &config_dir())
}

pub(super) fn adopt_picoder_from(old: &Path, new: &Path) -> Option<String> {
    if new.exists() || !old.join("config.json").is_file() {
        return None;
    }
    fn copy_tree(from: &Path, to: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(to)?;
        for e in std::fs::read_dir(from)? {
            let e = e?;
            let (src, dst) = (e.path(), to.join(e.file_name()));
            let ty = e.file_type()?;
            if ty.is_dir() {
                // `run/` holds a live picoder's sockets and locks.
                if e.file_name() != "run" {
                    copy_tree(&src, &dst)?;
                }
            } else if ty.is_file() {
                std::fs::copy(&src, &dst)?;
            }
        }
        Ok(())
    }
    match copy_tree(old, new) {
        Ok(()) => Some(format!("imported your picoder settings, memory and sessions from {}", old.display())),
        Err(e) => {
            // Half a copy would hide the rest next launch: start clean instead.
            let _ = std::fs::remove_dir_all(new);
            Some(format!("couldn't import picoder's settings from {} ({e})", old.display()))
        }
    }
}

/// `config_dir()` as shown to people and the model, e.g. `~/config/settings/haikucode/`.
pub fn config_dir_label() -> String {
    format!("~/{CONFIG_SUBDIR}/")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}

pub fn memory_path() -> PathBuf {
    config_dir().join("memory.md")
}

/// Run `f` holding a cross-process lock on `target` (the lockfile is
/// `<target>.lock`, taken with `create_new`, which only one process can win).
/// Use it around every read-modify-write of a file more than one haikucode
/// instance writes: memory.md, config.json, the OAuth token stores, sessions.
/// Waits up to `max_wait` with exponential backoff, then returns the last
/// error. A lock older than 30 s is stale (a killed process, a power cut) and
/// is broken, so one crash can't wedge a file forever. The lock is released
/// when `f` returns or panics.
pub fn with_lock<T>(target: &Path, max_wait: std::time::Duration, f: impl FnOnce() -> T) -> std::io::Result<T> {
    struct Held(PathBuf);
    impl Drop for Held {
        fn drop(&mut self) {
            let _ = std::fs::remove_file(&self.0);
        }
    }
    let mut lock = target.as_os_str().to_owned();
    lock.push(".lock");
    let lock = PathBuf::from(lock);
    let started = std::time::Instant::now();
    let mut delay = std::time::Duration::from_millis(10);
    let held = loop {
        match std::fs::OpenOptions::new().create_new(true).write(true).open(&lock) {
            Ok(_) => break Held(lock),
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => {
                let stale = std::fs::metadata(&lock)
                    .and_then(|m| m.modified())
                    .ok()
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age > std::time::Duration::from_secs(30));
                if stale {
                    let _ = std::fs::remove_file(&lock);
                    continue;
                }
                if started.elapsed() + delay > max_wait {
                    return Err(e);
                }
                std::thread::sleep(delay);
                delay = (delay * 2).min(std::time::Duration::from_millis(500));
            }
            Err(e) => return Err(e),
        }
    };
    let out = f();
    drop(held);
    Ok(out)
}

/// Write `data` to `path` atomically: write a sibling temp file, fsync it, then
/// rename over the target. A power loss mid-write (common on a Pi running off an
/// SD card) then leaves either the intact old file or the complete new one —
/// never the truncated mix a bare `fs::write` can produce. The temp name is
/// per-process and per-call so two writers (two haikucode instances, or two
/// threads of one) never share a temp file.
///
/// The temp file is created owner-only (0600) and exclusively, refusing to
/// follow a symlink: config.json and the token stores hold secrets, and a temp
/// created with the default 0644 would leave a first-ever write briefly
/// world-readable. An existing target keeps its own mode across the rename.
pub fn atomic_write(path: &Path, data: &[u8]) -> std::io::Result<()> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(format!(".tmp.{}.{n}", std::process::id()));
    let tmp = PathBuf::from(tmp);
    let result = (|| {
        let mut f = open_private_new(&tmp)?;
        if let Ok(meta) = std::fs::metadata(path) {
            f.set_permissions(meta.permissions())?;
        }
        f.write_all(data)?;
        f.sync_all()?;
        drop(f);
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result
}

/// Create `path` for writing: exclusively (an existing file or symlink there
/// is an error, never followed or truncated) and owner-only on unix.
fn open_private_new(path: &Path) -> std::io::Result<std::fs::File> {
    let mut o = std::fs::OpenOptions::new();
    o.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        o.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    o.open(path)
}

/// Create `dir` (and missing parents) owner-only on unix: the config dir
/// holds keys, sessions and memory. An existing directory keeps its mode.
pub fn create_private_dir(dir: &Path) -> std::io::Result<()> {
    let mut b = std::fs::DirBuilder::new();
    b.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        b.mode(0o700);
    }
    b.create(dir)
}

/// Every settings document that can carry `permissions` / `hooks`, lowest
/// priority first: the user's config.json, then the project's
/// `.haikucode/settings.json` and `.haikucode/settings.local.json` (the latter is
/// where "don't ask again" rules land, and belongs in .gitignore), as they
/// are on disk. Missing or malformed files are skipped. Each entry is (path,
/// parsed JSON object). Only for rewriting those files and deciding trust:
/// anything that *acts* on settings reads `settings_layers`.
pub fn settings_files() -> Vec<(PathBuf, serde_json::Value)> {
    let cwd = std::env::current_dir().unwrap_or_else(|_| PathBuf::from("."));
    let paths = [
        config_path(),
        cwd.join(".haikucode").join("settings.json"),
        cwd.join(".haikucode").join("settings.local.json"),
    ];
    paths
        .into_iter()
        .filter_map(|p| {
            let text = std::fs::read_to_string(&p).ok()?;
            let v: serde_json::Value = serde_json::from_str(&text).ok()?;
            v.is_object().then_some((p, v))
        })
        .collect()
}

/// `settings_files` as they may act: a repo file's hooks, allow rules and web
/// search settings are dropped until the user has approved them with `/trust`
/// (see trust.rs). Screened here, where settings enter, so no reader can
/// forget to.
pub fn settings_layers() -> Vec<(PathBuf, serde_json::Value)> {
    crate::trust::screen_current(settings_files()).0
}

/// The value of `key` in the most specific settings layer that sets it
/// (project local > project > config.json), after the trust screen.
pub fn setting(key: &str) -> Option<serde_json::Value> {
    settings_layers().into_iter().rev().find_map(|(_, v)| v.get(key).cloned())
}

pub fn history_path() -> PathBuf {
    config_dir().join("history")
}

pub fn sessions_dir() -> PathBuf {
    config_dir().join("sessions")
}
