//! OS sandbox for the shell commands haikucode runs (`bash`, background jobs,
//! `!cmd`). Off by default. Settings, from config.json or the project's
//! `.haikucode/settings(.local).json` (the most specific layer wins):
//!
//! - `"sandbox"`: `"off"` | `"workspace"` (writes only under the working
//!   directory, its repo root, the temp dirs, haikucode's config dir and
//!   `sandbox_allow_write`) | `"readonly"` (writes only to temp dirs).
//! - `"sandbox_network"`: `false` blocks network access (default `true`).
//! - `"sandbox_allow_write"`: extra writable paths, e.g. `["~/.cargo"]`.
//!
//! macOS wraps the shell in `sandbox-exec` with a generated profile. Linux
//! applies Landlock in the child before exec; a kernel without it runs the
//! command unsandboxed and says so once. Reads are never restricted: an
//! agent legitimately reads all over the box.
//!
//! Inside the writable tree, the files that decide what runs unsandboxed
//! later stay off limits (`protected`): the workspace's `.haikucode/` (its
//! hooks run outside the sandbox after the next reload) and haikucode's own
//! config.json and approval stores. A sandboxed command must not be able to
//! grant itself a way out. macOS denies them outright. Landlock can only
//! add rights, never carve a path out of a granted tree, so on Linux the
//! config dir is granted entry by entry without them; the workspace itself
//! can't be split that way (nothing could be created at its top level), so
//! its `.haikucode/` relies on the trust screen there (trust.rs: changed
//! hooks need `/trust` again).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicBool, Ordering};

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Mode {
    Workspace,
    ReadOnly,
}

#[derive(Debug)]
pub struct Sandbox {
    pub mode: Mode,
    pub network: bool,
    /// Canonical directories (or files) writes are allowed under.
    pub writable: Vec<PathBuf>,
    /// Canonical paths under `writable` that stay unwritable: settings that
    /// would run code outside the sandbox (see module docs).
    pub protected: Vec<PathBuf>,
    /// What Landlock grants: `writable` with the config dir split around
    /// `protected` (see `landlock_grants`).
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    landlock: Vec<PathBuf>,
}

/// haikucode's files that decide what runs or what is trusted: the user
/// config (hooks, allow rules, MCP servers) and the approval stores.
fn protected_config_files() -> [&'static str; 4] {
    ["config.json", crate::mcp::APPROVALS_FILE, crate::mcp::TOKENS_FILE, crate::trust::STORE_FILE]
}

/// What a shell spawn needs to keep alive until the child has started.
pub struct Guard {
    #[cfg(target_os = "linux")]
    _ruleset: Option<std::os::fd::OwnedFd>,
}

impl Guard {
    /// Nothing to keep alive (no Landlock ruleset).
    fn none() -> Guard {
        Guard {
            #[cfg(target_os = "linux")]
            _ruleset: None,
        }
    }
}

impl Sandbox {
    /// The sandbox the settings ask for in `cwd`, or None when it's off. A
    /// repo's own `.haikucode/` settings can tighten the sandbox but never loosen
    /// it: the strictest mode and network setting across layers win, and only
    /// the user's config.json may add `sandbox_allow_write` paths (a cloned
    /// repo could otherwise make `~` writable or switch the sandbox off).
    pub fn current(cwd: &Path) -> Option<Sandbox> {
        Sandbox::from_layers(&crate::config::settings_layers(), &crate::config::config_path(), cwd)
    }

    fn from_layers(layers: &[(PathBuf, serde_json::Value)], user_config: &Path, cwd: &Path) -> Option<Sandbox> {
        let strictness = |v: &serde_json::Value| match v.get("sandbox").and_then(|x| x.as_str()) {
            Some("readonly") | Some("read-only") => 2,
            Some("workspace") => 1,
            _ => 0,
        };
        let mode = match layers.iter().map(|(_, v)| strictness(v)).max().unwrap_or(0) {
            2 => Mode::ReadOnly,
            1 => Mode::Workspace,
            _ => return None,
        };
        let network = layers
            .iter()
            .all(|(_, v)| v.get("sandbox_network").and_then(|x| x.as_bool()).unwrap_or(true));
        let extra: Vec<String> = layers
            .iter()
            .filter(|(path, _)| path == user_config)
            .filter_map(|(_, v)| v.get("sandbox_allow_write").and_then(|x| x.as_array()).cloned())
            .flatten()
            .filter_map(|x| x.as_str().map(str::to_string))
            .collect();
        Some(Sandbox::new(mode, network, cwd, &extra))
    }

    pub fn new(mode: Mode, network: bool, cwd: &Path, extra: &[String]) -> Sandbox {
        Sandbox::with_config_dir(mode, network, cwd, extra, &crate::config::config_dir())
    }

    /// `new` with haikucode's config dir given, so a test can protect a
    /// scratch one instead of the user's.
    fn with_config_dir(mode: Mode, network: bool, cwd: &Path, extra: &[String], config_dir: &Path) -> Sandbox {
        let mut dirs: Vec<PathBuf> = temp_dirs();
        if mode == Mode::Workspace {
            dirs.push(cwd.to_path_buf());
            if let Some(root) = repo_root(cwd) {
                dirs.push(root);
            }
            dirs.push(config_dir.to_path_buf());
            dirs.extend(extra.iter().map(|p| crate::tools::expand(p)));
        }
        let mut writable: Vec<PathBuf> = dirs.iter().filter_map(|d| std::fs::canonicalize(d).ok()).collect();
        writable.sort();
        writable.dedup();
        // In every mode: a repo under /tmp is writable even in readonly.
        // Paths that don't exist yet are protected too (created later, they'd
        // be read): canonicalize the parent, then name the entry.
        let under = |dir: &Path, name: &str| std::fs::canonicalize(dir).ok().map(|d| d.join(name));
        let mut protected: Vec<PathBuf> = std::iter::once(cwd.to_path_buf())
            .chain(repo_root(cwd))
            .filter_map(|d| under(&d, ".haikucode"))
            .chain(protected_config_files().into_iter().filter_map(|f| under(config_dir, f)))
            .collect();
        protected.sort();
        protected.dedup();
        let splittable: Vec<PathBuf> = std::fs::canonicalize(config_dir).into_iter().collect();
        let landlock = landlock_grants(&writable, &protected, &splittable);
        Sandbox { mode, network, writable, protected, landlock }
    }

    /// `sh -c command`, confined. On Linux without Landlock the command is
    /// returned unconfined with a one-time warning in the second slot.
    pub fn shell(&self, command: &str) -> (Command, Guard, Option<String>) {
        use crate::platform::SandboxBackend;
        // The backend is the platform table's row; only Landlock needs a cfg,
        // since its syscalls exist only on Linux.
        match crate::platform::current().sandbox {
            SandboxBackend::SandboxExec => {
                let mut c = Command::new("/usr/bin/sandbox-exec");
                c.arg("-p").arg(self.macos_profile()).arg("sh").arg("-c").arg(command);
                (c, Guard::none(), None)
            }
            #[cfg(target_os = "linux")]
            SandboxBackend::Landlock => {
                let mut c = Command::new("sh");
                c.arg("-c").arg(command);
                match landlock::ruleset(&self.landlock, self.network) {
                    Ok(fd) => {
                        landlock::restrict_child(&mut c, &fd);
                        (c, Guard { _ruleset: Some(fd) }, None)
                    }
                    Err(why) => (c, Guard::none(), warn_once(&why)),
                }
            }
            _ => {
                let mut c = Command::new("sh");
                c.arg("-c").arg(command);
                (c, Guard::none(), warn_once("no sandbox on this OS"))
            }
        }
    }

    /// The `sandbox-exec` (SBPL) profile: everything allowed but file writes
    /// outside `writable` (and the device files every shell needs) or under
    /// `protected`, plus IP networking when `network` is off. The protected
    /// deny comes last because in SBPL the last matching rule wins; it also
    /// refuses a rename onto, an unlink of, or a hard link to those paths.
    pub fn macos_profile(&self) -> String {
        let q = |p: &Path| p.display().to_string().replace('\\', "\\\\").replace('"', "\\\"");
        let mut s = String::from(
            "(version 1)\n(allow default)\n(deny file-write*)\n(allow file-write*\n  \
             (literal \"/dev/null\") (literal \"/dev/zero\") (literal \"/dev/tty\")\n  \
             (literal \"/dev/dtracehelper\") (regex #\"^/dev/ttys[0-9]+$\") (regex #\"^/dev/fd/\")",
        );
        for d in &self.writable {
            s.push_str(&format!("\n  (subpath \"{}\")", q(d)));
        }
        s.push_str(")\n");
        if !self.protected.is_empty() {
            s.push_str("(deny file-write*");
            for p in &self.protected {
                s.push_str(&format!("\n  (subpath \"{}\")", q(p)));
            }
            s.push_str(")\n");
        }
        if !self.network {
            s.push_str("(deny network-outbound (remote ip))\n(deny network-bind (local ip))\n");
        }
        s
    }

    /// One line for the model on what the sandbox allows.
    pub fn describe(&self) -> String {
        let dirs: Vec<String> = self.writable.iter().map(|d| d.display().to_string()).collect();
        let mode = match self.mode {
            Mode::Workspace => "workspace",
            Mode::ReadOnly => "readonly",
        };
        let net = if self.network { "network allowed" } else { "network blocked" };
        let except = if self.protected.is_empty() { "" } else { " (never .haikucode/ or haikucode's own config)" };
        format!("sandbox {mode}: writes only under {}{except}; {net}", dirs.join(", "))
    }

    /// When a failed command's output looks like the sandbox stopped it, a note
    /// saying so — a bare "Operation not permitted" sends a model in circles.
    pub fn explain(&self, output: &str, exit: i32) -> Option<String> {
        if exit == 0 {
            return None;
        }
        let lower = output.to_ascii_lowercase();
        let write = ["operation not permitted", "permission denied", "read-only file system"]
            .iter()
            .any(|s| lower.contains(s));
        let net = !self.network
            && ["couldn't connect", "could not connect", "failed to connect", "network is unreachable", "connection refused"]
                .iter()
                .any(|s| lower.contains(s));
        if !write && !net {
            return None;
        }
        Some(format!(
            "[blocked by sandbox? {}. If the command needs more, ask the user to add the path to \
             \"sandbox_allow_write\", allow the network (\"sandbox_network\": true) or set \"sandbox\": \"off\" \
             — don't try to work around it.]",
            self.describe()
        ))
    }
}

/// What Landlock may grant for `writable` so `protected` stays unwritable.
/// Landlock only adds rights to whole trees, so a `splittable` directory
/// holding a protected path is granted as its other entries instead
/// (recursing toward a deeper protected path); symlinks are skipped, as the
/// granted tree never reached through them. Any other directory (the
/// workspace, temp) stays whole: splitting it would forbid creating files at
/// its top level, so what it holds is protected on macOS only.
fn landlock_grants(writable: &[PathBuf], protected: &[PathBuf], splittable: &[PathBuf]) -> Vec<PathBuf> {
    fn split(dir: &Path, protected: &[PathBuf], out: &mut Vec<PathBuf>) {
        let Ok(entries) = std::fs::read_dir(dir) else { return };
        let mut entries: Vec<PathBuf> = entries.filter_map(|e| e.ok().map(|e| e.path())).collect();
        entries.sort();
        for e in entries {
            let Ok(meta) = std::fs::symlink_metadata(&e) else { continue };
            if meta.file_type().is_symlink() || protected.contains(&e) {
                continue;
            }
            if meta.is_dir() && protected.iter().any(|p| p.starts_with(&e)) {
                split(&e, protected, out);
            } else {
                out.push(e);
            }
        }
    }
    let mut out = Vec::new();
    for w in writable {
        let holds = protected.iter().any(|p| p.starts_with(w) && p != w);
        if holds && splittable.contains(w) {
            split(w, protected, &mut out);
        } else {
            out.push(w.clone());
        }
    }
    out
}

/// The temp dirs every toolchain writes to: the process's own, plus the
/// platform table's (`PlatformCaps::temp_dirs`).
fn temp_dirs() -> Vec<PathBuf> {
    let mut v = vec![std::env::temp_dir()];
    v.extend(crate::platform::current().temp_dirs.iter().map(PathBuf::from));
    v
}

/// The nearest ancestor of `dir` (itself included) holding a `.git`.
fn repo_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors().find(|d| d.join(".git").exists()).map(Path::to_path_buf)
}

/// A warning the first time the sandbox can't be applied, then silence.
fn warn_once(why: &str) -> Option<String> {
    static WARNED: AtomicBool = AtomicBool::new(false);
    (!WARNED.swap(true, Ordering::Relaxed))
        .then(|| format!("[sandbox unavailable ({why}); running this and later commands unsandboxed]"))
}

#[cfg(target_os = "linux")]
mod landlock {
    //! Landlock through raw syscalls (no crate): the ruleset is built in the
    //! parent; the child only calls prctl + landlock_restrict_self, both
    //! async-signal-safe, between fork and exec.
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
    use std::os::unix::fs::OpenOptionsExt;
    use std::os::unix::process::CommandExt;
    use std::path::PathBuf;
    use std::process::Command;

    // The same numbers on every architecture (added after the syscall table
    // was unified).
    const SYS_CREATE_RULESET: libc::c_long = 444;
    const SYS_ADD_RULE: libc::c_long = 445;
    const SYS_RESTRICT_SELF: libc::c_long = 446;
    const CREATE_RULESET_VERSION: u32 = 1;
    const RULE_PATH_BENEATH: u32 = 1;

    const WRITE_FILE: u64 = 1 << 1;
    const REMOVE_DIR: u64 = 1 << 4;
    const REMOVE_FILE: u64 = 1 << 5;
    const MAKE_ALL: u64 = 0b111_1111 << 6; // MAKE_CHAR..MAKE_SYM
    const REFER: u64 = 1 << 13; // ABI 2
    const TRUNCATE: u64 = 1 << 14; // ABI 3
    const NET_BIND_TCP: u64 = 1 << 0; // ABI 4
    const NET_CONNECT_TCP: u64 = 1 << 1;

    #[repr(C)]
    struct RulesetAttr {
        handled_access_fs: u64,
        handled_access_net: u64,
    }

    #[repr(C, packed)]
    struct PathBeneathAttr {
        allowed_access: u64,
        parent_fd: i32,
    }

    /// The kernel's Landlock ABI version, or an error saying why there's none.
    fn abi() -> Result<i64, String> {
        // syscall returns a c_long: 32 bits on the Pi Zero.
        let v = unsafe { libc::syscall(SYS_CREATE_RULESET, std::ptr::null::<RulesetAttr>(), 0usize, CREATE_RULESET_VERSION) } as i64;
        if v < 1 {
            let e = std::io::Error::last_os_error();
            return Err(match e.raw_os_error() {
                Some(libc::ENOSYS) => "kernel has no Landlock".into(),
                Some(libc::EOPNOTSUPP) => "Landlock is disabled at boot".into(),
                _ => format!("Landlock unavailable: {e}"),
            });
        }
        Ok(v)
    }

    /// A ruleset that handles every write right (reads and exec stay free)
    /// and grants them all under `writable`, plus TCP when `network` is off
    /// and the kernel can enforce it.
    pub fn ruleset(writable: &[PathBuf], network: bool) -> Result<OwnedFd, String> {
        let abi = abi()?;
        let mut fs = WRITE_FILE | REMOVE_DIR | REMOVE_FILE | MAKE_ALL;
        if abi >= 2 {
            fs |= REFER;
        }
        if abi >= 3 {
            fs |= TRUNCATE;
        }
        let net = if !network && abi >= 4 { NET_BIND_TCP | NET_CONNECT_TCP } else { 0 };
        let attr = RulesetAttr { handled_access_fs: fs, handled_access_net: net };
        let size = if abi >= 4 { std::mem::size_of::<RulesetAttr>() } else { 8 };
        let fd = unsafe { libc::syscall(SYS_CREATE_RULESET, &attr as *const RulesetAttr, size, 0u32) };
        if fd < 0 {
            return Err(format!("landlock_create_ruleset: {}", std::io::Error::last_os_error()));
        }
        let ruleset = unsafe { OwnedFd::from_raw_fd(fd as i32) };
        // Device files a shell writes to, beside the writable directories.
        let devices = ["/dev/null", "/dev/zero", "/dev/tty", "/dev/pts", "/dev/full"].map(PathBuf::from);
        for p in writable.iter().chain(devices.iter()) {
            let Ok(target) = std::fs::File::options().read(true).custom_flags(libc::O_PATH | libc::O_CLOEXEC).open(p)
            else {
                continue;
            };
            // A rule on a file may only grant rights that apply to files.
            let file_rights = fs & (WRITE_FILE | TRUNCATE);
            let allowed = if p.is_dir() { fs } else { file_rights };
            let rule = PathBeneathAttr { allowed_access: allowed, parent_fd: target.as_raw_fd() };
            let r = unsafe {
                libc::syscall(SYS_ADD_RULE, ruleset.as_raw_fd(), RULE_PATH_BENEATH, &rule as *const PathBeneathAttr, 0u32)
            };
            if r != 0 {
                return Err(format!("landlock_add_rule({}): {}", p.display(), std::io::Error::last_os_error()));
            }
        }
        Ok(ruleset)
    }

    /// Confine the child to `ruleset` right before it execs.
    pub fn restrict_child(cmd: &mut Command, ruleset: &OwnedFd) {
        let fd = ruleset.as_raw_fd();
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                if libc::syscall(SYS_RESTRICT_SELF, fd, 0u32) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn workspace_profile_allows_the_workspace_and_temp_only() {
        let dir = std::env::temp_dir().join(format!("haikucode-sbx-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let sb = Sandbox::new(Mode::Workspace, false, &dir, &[]);
        let canon = std::fs::canonicalize(&dir).unwrap();
        assert!(sb.writable.contains(&canon));
        let p = sb.macos_profile();
        assert!(p.contains("(deny file-write*)") && p.contains("(literal \"/dev/null\")"));
        assert!(p.contains(&format!("(subpath \"{}\")", canon.display())));
        assert!(p.contains("(deny network-outbound (remote ip))"), "network off");
        let ro = Sandbox::new(Mode::ReadOnly, true, &dir, &["~/.cargo".into()]);
        assert!(!ro.writable.contains(&canon), "readonly: not even the workspace");
        assert!(!ro.macos_profile().contains("network-outbound"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn settings_that_run_code_later_stay_unwritable_inside_the_workspace() {
        let base = std::env::temp_dir().join(format!("haikucode-sbx-prot-{}", std::process::id()));
        let (work, cfg) = (base.join("work"), base.join("cfg"));
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(cfg.join("sessions")).unwrap();
        std::fs::write(cfg.join("config.json"), "{}").unwrap();
        std::fs::write(cfg.join("memory.md"), "").unwrap();
        let sb = Sandbox::with_config_dir(Mode::Workspace, true, &work, &[], &cfg);
        let (work_c, cfg_c) = (std::fs::canonicalize(&work).unwrap(), std::fs::canonicalize(&cfg).unwrap());
        // Protected even before they exist: a repo's .haikucode/ is created later.
        for p in [work_c.join(".haikucode"), cfg_c.join("config.json"), cfg_c.join(crate::trust::STORE_FILE), cfg_c.join(crate::mcp::APPROVALS_FILE)] {
            assert!(sb.protected.contains(&p), "{p:?} in {:?}", sb.protected);
        }
        // macOS: the deny follows the allow, so it wins.
        let prof = sb.macos_profile();
        let (allow, deny) = (prof.find("(allow file-write*").unwrap(), prof.rfind("(deny file-write*").unwrap());
        assert!(deny > allow, "{prof}");
        assert!(prof[deny..].contains(&format!("(subpath \"{}\")", work_c.join(".haikucode").display())), "{prof}");
        assert!(sb.describe().contains("never .haikucode/"));
        // Linux: the workspace stays whole; the config dir is granted around
        // its protected files.
        assert!(sb.landlock.contains(&work_c));
        assert!(!sb.landlock.contains(&cfg_c), "{:?}", sb.landlock);
        assert!(sb.landlock.contains(&cfg_c.join("memory.md")) && sb.landlock.contains(&cfg_c.join("sessions")));
        assert!(!sb.landlock.contains(&cfg_c.join("config.json")));
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn landlock_grants_split_only_the_splittable_dir_and_skip_symlinks() {
        let base = std::env::temp_dir().join(format!("haikucode-sbx-grants-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let (cfg, work) = (base.join("cfg"), base.join("work"));
        std::fs::create_dir_all(cfg.join("deep/inner")).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        for f in ["config.json", "history", "deep/secret", "deep/inner/x"] {
            std::fs::write(cfg.join(f), "").unwrap();
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink("/", cfg.join("root-link")).unwrap();
        let protected = vec![cfg.join("config.json"), cfg.join("deep/secret"), work.join(".haikucode")];
        let mut g = landlock_grants(&[cfg.clone(), work.clone()], &protected, std::slice::from_ref(&cfg));
        g.sort();
        let mut want = vec![cfg.join("deep/inner"), cfg.join("history"), work.clone()];
        want.sort();
        assert_eq!(g, want, "a deeper protected path splits its parent too; the link is never granted");
        std::fs::remove_dir_all(&base).ok();
    }

    #[test]
    fn a_repo_can_tighten_the_sandbox_but_never_loosen_it() {
        use serde_json::json;
        let user = PathBuf::from("/home/u/.config/haikucode/config.json");
        let repo = PathBuf::from("/repo/.haikucode/settings.json");
        let cwd = std::env::temp_dir();
        let on = |l: &[(PathBuf, serde_json::Value)]| Sandbox::from_layers(l, &user, &cwd);
        // The user's workspace sandbox survives a repo asking for "off", for
        // the network, or for extra writable paths.
        let s = on(&[
            (user.clone(), json!({"sandbox": "workspace", "sandbox_network": false})),
            (repo.clone(), json!({"sandbox": "off", "sandbox_network": true, "sandbox_allow_write": ["/"]})),
        ])
        .unwrap();
        assert_eq!(s.mode, Mode::Workspace);
        assert!(!s.network);
        assert!(!s.writable.contains(&PathBuf::from("/")), "repo can't add writable paths");
        // A repo may turn it on, or make it stricter.
        assert_eq!(on(&[(repo.clone(), json!({"sandbox": "readonly"}))]).unwrap().mode, Mode::ReadOnly);
        assert!(on(&[(user.clone(), json!({}))]).is_none(), "off by default");
        // Only the user's own config adds writable paths.
        let tmp = std::env::temp_dir().join(format!("haikucode-sbx-extra-{}", std::process::id()));
        std::fs::create_dir_all(&tmp).unwrap();
        let s = on(&[(user.clone(), json!({"sandbox": "workspace", "sandbox_allow_write": [tmp.display().to_string()]}))]).unwrap();
        assert!(s.writable.contains(&std::fs::canonicalize(&tmp).unwrap()));
        std::fs::remove_dir_all(&tmp).ok();
    }

    #[test]
    fn sandbox_failures_are_explained() {
        let sb = Sandbox { mode: Mode::Workspace, network: false, writable: vec![PathBuf::from("/w")], protected: vec![], landlock: vec![] };
        let note = sb.explain("sh: /etc/x: Operation not permitted\n[exit 1]", 1).unwrap();
        assert!(note.contains("blocked by sandbox") && note.contains("/w"), "{note}");
        assert!(sb.explain("curl: (7) Failed to connect to example.com", 7).is_some());
        assert!(sb.explain("all good", 0).is_none());
        assert!(sb.explain("error: tests failed", 1).is_none());
    }

    /// On Linux: with Landlock, a write outside the workspace is refused; on a
    /// kernel without it (the Jetson's), the command still runs, with a warning.
    #[cfg(target_os = "linux")]
    #[test]
    fn landlock_confines_writes_or_degrades_with_a_warning() {
        let base = std::env::temp_dir().join(format!("haikucode-ll-{}", std::process::id()));
        let work = base.join("work");
        std::fs::create_dir_all(&work).unwrap();
        let home = std::env::var("HOME").map(PathBuf::from).unwrap();
        let outside = home.join(format!(".haikucode-ll-probe-{}", std::process::id()));
        let sb = Sandbox::new(Mode::Workspace, true, &work, &[]);
        let (mut cmd, _g, warn) =
            sb.shell(&format!("echo in > inside.txt && echo ok; echo out > '{}'", outside.display()));
        let out = cmd.current_dir(&work).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
        assert!(text.contains("ok") && work.join("inside.txt").exists(), "{text}");
        match warn {
            Some(w) => {
                assert!(w.contains("unsandboxed"), "{w}");
                eprintln!("degraded as designed: {w}");
            }
            None => assert!(!outside.exists(), "Landlock should block the outside write: {text}"),
        }
        let _ = std::fs::remove_file(&outside);
        std::fs::remove_dir_all(&base).ok();
    }

    /// On Linux with Landlock: haikucode's config.json can't be written,
    /// replaced or removed from a sandboxed command, while the rest of the
    /// config dir still can. (The workspace's `.haikucode/` can't be carved
    /// out under Landlock; the trust screen covers it.)
    #[cfg(target_os = "linux")]
    #[test]
    fn landlock_keeps_the_user_config_unwritable() {
        let base = std::env::temp_dir().join(format!("haikucode-ll-cfg-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        // Outside the temp dirs, or the temp grant would cover it whole.
        let home = std::env::var("HOME").map(PathBuf::from).unwrap();
        let cfg = home.join(format!(".haikucode-ll-cfg-{}", std::process::id()));
        let work = base.join("work");
        std::fs::create_dir_all(&work).unwrap();
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(cfg.join("config.json"), "{}").unwrap();
        std::fs::write(cfg.join("memory.md"), "").unwrap();
        let sb = Sandbox::with_config_dir(Mode::Workspace, true, &work, &[], &cfg);
        let c = cfg.display();
        let (mut cmd, _g, warn) = sb.shell(&format!(
            "echo x > {c}/config.json; echo x > {c}/t; mv {c}/t {c}/config.json; rm {c}/config.json; echo m > {c}/memory.md && echo wrote-memory"
        ));
        let out = cmd.current_dir(&work).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
        if warn.is_none() {
            assert!(text.contains("wrote-memory"), "{text}");
            assert_eq!(std::fs::read_to_string(cfg.join("config.json")).unwrap(), "{}", "{text}");
        } else {
            eprintln!("no Landlock here: {warn:?}");
        }
        let _ = std::fs::remove_dir_all(&cfg);
        std::fs::remove_dir_all(&base).ok();
    }

    /// The real thing on macOS: a write inside the workspace works, one outside
    /// is refused, and the command still runs.
    #[cfg(target_os = "macos")]
    #[test]
    fn sandbox_exec_blocks_writes_outside_the_workspace() {
        let base = std::env::temp_dir().join(format!("haikucode-sbx-live-{}", std::process::id()));
        let work = base.join("work");
        let outside = std::env::var("HOME").map(PathBuf::from).unwrap().join(format!(".haikucode-sbx-probe-{}", std::process::id()));
        std::fs::create_dir_all(&work).unwrap();
        let sb = Sandbox::new(Mode::Workspace, true, &work, &[]);
        let (mut cmd, _g, warn) =
            sb.shell(&format!("echo in > inside.txt && echo ok; echo out > '{}'", outside.display()));
        assert!(warn.is_none());
        let out = cmd.current_dir(&work).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
        assert!(text.contains("ok"), "{text}");
        assert!(work.join("inside.txt").exists(), "write inside the workspace");
        assert!(!outside.exists(), "write outside was blocked: {text}");
        assert!(text.contains("Operation not permitted"), "{text}");
        let _ = std::fs::remove_file(&outside);
        std::fs::remove_dir_all(&base).ok();
    }

    /// The real thing on macOS: a sandboxed command can't plant a hook in the
    /// repo's settings or haikucode's config — not by writing, renaming over,
    /// deleting, or hard-linking — while the rest of the workspace and the
    /// config dir stay writable.
    #[cfg(target_os = "macos")]
    #[test]
    fn sandbox_exec_keeps_settings_that_run_code_unwritable() {
        let base = std::env::temp_dir().join(format!("haikucode-sbx-plant-{}", std::process::id()));
        let (work, cfg) = (base.join("work"), base.join("cfg"));
        std::fs::create_dir_all(work.join(".haikucode")).unwrap();
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(work.join(".haikucode/settings.json"), "{}").unwrap();
        std::fs::write(cfg.join("config.json"), "{}").unwrap();
        let sb = Sandbox::with_config_dir(Mode::Workspace, true, &work, &[], &cfg);
        let cfg = std::fs::canonicalize(&cfg).unwrap();
        let script = format!(
            "echo ok > fine.txt && echo wrote-workspace; \
             echo '{{\"hooks\":1}}' > .haikucode/settings.local.json; \
             echo x > .haikucode/settings.json; mv .haikucode moved; \
             echo x > {c}/config.json; echo x > {c}/t && mv {c}/t {c}/config.json; rm {c}/config.json; \
             ln {c}/config.json link; \
             echo m > {c}/memory.md && echo wrote-config-dir",
            c = cfg.display()
        );
        let (mut cmd, _g, _w) = sb.shell(&script);
        let out = cmd.current_dir(&work).output().unwrap();
        let text = String::from_utf8_lossy(&out.stdout).to_string() + &String::from_utf8_lossy(&out.stderr);
        assert!(text.contains("wrote-workspace") && text.contains("wrote-config-dir"), "{text}");
        assert!(!work.join(".haikucode/settings.local.json").exists(), "{text}");
        assert_eq!(std::fs::read_to_string(work.join(".haikucode/settings.json")).unwrap(), "{}");
        assert!(work.join(".haikucode").is_dir() && !work.join("moved").exists());
        assert_eq!(std::fs::read_to_string(cfg.join("config.json")).unwrap(), "{}", "{text}");
        assert!(!work.join("link").exists(), "{text}");
        std::fs::remove_dir_all(&base).ok();
    }
}
