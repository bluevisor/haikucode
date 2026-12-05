//! Per-OS behavior as one table (pattern D). Every place that used to ask
//! `cfg!(target_os = …)` on its own — the banner's tagline, the shell rule in
//! the system prompt, the config dir, the browser opener, the clipboard tools,
//! the sandbox, the update asset — reads its row here instead, so a stale row
//! is visible next to its siblings and every row says why it exists.
//!
//! The table is plain data keyed by `Os`, so tests check every row on any
//! host. `#[cfg]` stays only where code wouldn't compile elsewhere (Landlock,
//! Haiku's `uname`/`get_system_info`).

/// The operating systems Haiku Code tells apart.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Os {
    Haiku,
    Mac,
    Linux,
    /// Not a release target; named so it isn't mistaken for Haiku.
    Windows,
    /// The BSDs and other Unix-likes: X11/Wayland desktops like Linux, but
    /// none of Linux's /proc, Landlock or release builds.
    OtherUnix,
    Other,
}

impl Os {
    #[cfg(test)]
    pub const ALL: [Os; 6] = [Os::Haiku, Os::Mac, Os::Linux, Os::Windows, Os::OtherUnix, Os::Other];
}

/// The OS this binary was built for.
pub const CURRENT: Os = if cfg!(target_os = "haiku") {
    Os::Haiku
} else if cfg!(target_os = "macos") {
    Os::Mac
} else if cfg!(target_os = "linux") {
    Os::Linux
} else if cfg!(target_os = "windows") {
    Os::Windows
} else if cfg!(unix) {
    Os::OtherUnix
} else {
    Os::Other
};

/// What the self-updater installs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum UpdateKind {
    /// A `.hpkg` dropped into `~/config/packages` (packagefs activates it).
    HaikuPackage,
    /// A tarball whose binary is renamed over the running one. Which tarball
    /// is `update::platform()`'s call: none unless a release builds one.
    Tarball,
}

/// Which OS sandbox confines shell commands.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SandboxBackend {
    /// `/usr/bin/sandbox-exec` with a generated SBPL profile.
    SandboxExec,
    /// Landlock rules applied in the child before exec.
    Landlock,
    /// Nothing to confine with: commands run unsandboxed, with a warning.
    None,
}

/// How the banner reads the Wi-Fi network.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Wifi {
    /// No CLI-readable Wi-Fi state (and a VM has no Wi-Fi at all).
    None,
    /// `ipconfig getsummary` / `wdutil`.
    Mac,
    /// nmcli, iwgetid, iw and /sys/class/net (fail soft where absent).
    Linux,
}

/// Where the human-readable OS release comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OsRelease {
    /// `uname`: "Haiku R1~beta6 (hrev…)".
    Uname,
    /// /System/Library/CoreServices/SystemVersion.plist.
    SystemVersionPlist,
    /// /etc/os-release's PRETTY_NAME, else "Linux".
    EtcRelease,
}

/// How an image is read off the system clipboard.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PasteVia {
    /// Each `clipboard_tools` row prints the PNG on stdout; the first tool
    /// that runs decides.
    Stdout,
    /// osascript writes the clipboard's PNGf data to a file the script names.
    AppleScript,
    /// `clipboard -s` saves the clipboard as a flattened BMessage, whose
    /// bitmap `translate` turns into a PNG.
    HaikuClipboard,
    /// No way to read it: drop the file in or type `@path`.
    Unsupported,
}

/// One OS's row of the table.
#[derive(Clone, Copy, Debug)]
pub struct PlatformCaps {
    /// The banner's subtitle, naming the OS it runs on.
    pub tagline: &'static str,
    /// Appended to the system prompt's rules: the model assumes GNU/Linux
    /// tools unless told otherwise.
    pub shell_rule: &'static str,
    /// The config dir under $HOME.
    pub config_subdir: &'static str,
    /// The program that opens a URL in the preferred browser.
    pub opener: Option<&'static str>,
    pub update: UpdateKind,
    /// Temp dirs every toolchain writes to, besides `std::env::temp_dir()`
    /// (the sandbox keeps them writable).
    pub temp_dirs: &'static [&'static str],
    pub sandbox: SandboxBackend,
    pub wifi: Wifi,
    pub os_release: OsRelease,
    /// No device tree names the machine, so the banner's hardware line names
    /// the OS release instead.
    pub hardware_names_os: bool,
    pub paste: PasteVia,
    /// Whether the Unicode logo may use `▀`/`▄` half blocks.
    pub half_blocks: bool,
}

/// Haiku is not Linux: without this the model reaches for `sudo`, `apt`, `which`
/// and /proc, and writes into the read-only /boot/system tree.
const HAIKU_SHELL_RULE: &str = "
- The OS is Haiku (BeOS lineage), not Linux. The shell is bash with GNU coreutils, but: there is \
no `sudo` (you already have full rights) and no `which` (use `command -v`); there is no /proc or \
/sys (use `ps`, `sysinfo`, `listdev`, `df`). HOME is /boot/home.
- /boot/system is packagefs and read-only. Install software with `pkgman install -y <pkg>` (search \
with `pkgman search`); put hand-built files in ~/config/non-packaged/{bin,lib,data} instead.
- Settings live in ~/config/settings, not ~/.config. `finddir B_USER_SETTINGS_DIRECTORY` etc. print \
the standard paths.
- Files carry BFS attributes (MIME type, icons): inspect with `listattr`/`catattr`, set with \
`addattr`. `open <file|url>` opens with the preferred app; GUI apps live in /boot/system/apps and \
can be scripted with `hey`.
- Native apps use the C++ Be API (`#include <Application.h>`, link `-lbe`); build with gcc/g++ \
or `cargo`.";

/// On a Mac the prompt used to say nothing, and the model ran GNU-only
/// `timeout` and `sed -i` without a suffix.
const MACOS_SHELL_RULE: &str = "\n- The shell is macOS (BSD userland): there is no GNU `timeout` (use the bash tool's \
`timeout` argument instead), `sed -i` needs an explicit '' suffix, `echo -n` prints a literal \
`-n` (use printf), and `readlink -f`/`date -d` differ from Linux.";

/// The row for `os`.
pub const fn caps(os: Os) -> PlatformCaps {
    // The XDG-style default; only Haiku keeps per-user settings elsewhere.
    const XDG: &str = ".config/haikucode";
    match os {
        Os::Haiku => PlatformCaps {
            tagline: "an agentic coding CLI for Haiku",
            shell_rule: HAIKU_SHELL_RULE,
            // B_USER_SETTINGS_DIRECTORY.
            config_subdir: "config/settings/haikucode",
            // Haiku's `open` hands a URL to the preferred browser, like macOS's.
            opener: Some("open"),
            update: UpdateKind::HaikuPackage,
            // /tmp is a link into /boot/system/cache/tmp.
            temp_dirs: &["/tmp"],
            sandbox: SandboxBackend::None,
            wifi: Wifi::None,
            os_release: OsRelease::Uname,
            hardware_names_os: true,
            paste: PasteVia::HaikuClipboard,
            // Haiku Terminal's default font has no block elements and its
            // fallback glyphs are wider than a cell, so the logo stays one
            // background-colored cell per pixel there.
            half_blocks: false,
        },
        Os::Mac => PlatformCaps {
            tagline: "an agentic coding CLI for macOS",
            shell_rule: MACOS_SHELL_RULE,
            config_subdir: XDG,
            opener: Some("open"),
            update: UpdateKind::Tarball,
            temp_dirs: &["/tmp"],
            sandbox: SandboxBackend::SandboxExec,
            wifi: Wifi::Mac,
            os_release: OsRelease::SystemVersionPlist,
            hardware_names_os: false,
            paste: PasteVia::AppleScript,
            half_blocks: true,
        },
        Os::Linux => PlatformCaps {
            tagline: "an agentic coding CLI for Linux",
            // GNU userland: the model's default assumption already holds.
            shell_rule: "",
            config_subdir: XDG,
            opener: Some("xdg-open"),
            update: UpdateKind::Tarball,
            // Package builds and compilers also write to /var/tmp, and
            // POSIX shared memory lives in /dev/shm.
            temp_dirs: &["/tmp", "/var/tmp", "/dev/shm"],
            sandbox: SandboxBackend::Landlock,
            wifi: Wifi::Linux,
            os_release: OsRelease::EtcRelease,
            hardware_names_os: false,
            paste: PasteVia::Stdout,
            half_blocks: true,
        },
        Os::Windows => PlatformCaps {
            tagline: "an agentic coding CLI for Windows",
            shell_rule: "",
            config_subdir: XDG,
            opener: Some("explorer"),
            // update::platform() names no Windows tarball, so updates say
            // "build from source" — the same as before this table.
            update: UpdateKind::Tarball,
            temp_dirs: &[],
            sandbox: SandboxBackend::None,
            wifi: Wifi::Linux,
            os_release: OsRelease::EtcRelease,
            hardware_names_os: false,
            paste: PasteVia::Unsupported,
            half_blocks: true,
        },
        Os::OtherUnix => PlatformCaps {
            tagline: "an agentic coding CLI for Unix",
            shell_rule: "",
            config_subdir: XDG,
            opener: Some("xdg-open"),
            update: UpdateKind::Tarball,
            temp_dirs: &["/tmp"],
            sandbox: SandboxBackend::None,
            wifi: Wifi::Linux,
            os_release: OsRelease::EtcRelease,
            hardware_names_os: false,
            // The same X11/Wayland desktops and clipboard tools as Linux.
            paste: PasteVia::Stdout,
            half_blocks: true,
        },
        Os::Other => PlatformCaps {
            tagline: "an agentic coding CLI",
            shell_rule: "",
            config_subdir: XDG,
            opener: None,
            update: UpdateKind::Tarball,
            temp_dirs: &[],
            sandbox: SandboxBackend::None,
            wifi: Wifi::None,
            os_release: OsRelease::EtcRelease,
            hardware_names_os: false,
            paste: PasteVia::Unsupported,
            half_blocks: true,
        },
    }
}

/// The row for the OS this binary runs on.
pub const fn current() -> PlatformCaps {
    caps(CURRENT)
}

/// A clipboard operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClipOp {
    /// Text in on stdin.
    Copy,
    /// An image out (see `PlatformCaps::paste` for how each row delivers it).
    PasteImage,
}

/// A clipboard helper: program and arguments.
pub type ClipTool = (&'static str, &'static [&'static str]);

/// The clipboard helpers to try for `op`, in order. `wayland` (a
/// `WAYLAND_DISPLAY` in the environment) puts the Wayland tool first for both
/// copy and paste — under XWayland the X11 tools still run but talk to a
/// different clipboard, so whichever matches the session must go first.
/// Copy falls back to OSC 52 when no row runs.
pub fn clipboard_tools(os: Os, wayland: bool, op: ClipOp) -> &'static [ClipTool] {
    // Wayland: wl-clipboard is the session's own clipboard.
    const WL_FIRST_COPY: &[ClipTool] = &[
        ("wl-copy", &[]),
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
    ];
    // X11: xclip/xsel; wl-copy last for a Wayland session that didn't export
    // WAYLAND_DISPLAY to this shell.
    const X_FIRST_COPY: &[ClipTool] = &[
        ("xclip", &["-selection", "clipboard"]),
        ("xsel", &["--clipboard", "--input"]),
        ("wl-copy", &[]),
    ];
    // xsel can't hand out a typed (image/png) target, so it has no paste row.
    const WL_FIRST_PASTE: &[ClipTool] = &[
        ("wl-paste", &["--no-newline", "--type", "image/png"]),
        ("xclip", &["-selection", "clipboard", "-t", "image/png", "-o"]),
    ];
    const X_FIRST_PASTE: &[ClipTool] = &[
        ("xclip", &["-selection", "clipboard", "-t", "image/png", "-o"]),
        ("wl-paste", &["--no-newline", "--type", "image/png"]),
    ];
    match (os, op) {
        (Os::Mac, ClipOp::Copy) => &[("pbcopy", &[])],
        // The caller adds the AppleScript (it names the output file).
        (Os::Mac, ClipOp::PasteImage) => &[("osascript", &[])],
        // Haiku's `clipboard -i` reads the text on stdin.
        (Os::Haiku, ClipOp::Copy) => &[("clipboard", &["-i"])],
        // `clipboard -s FILE` saves the whole clipboard; the caller adds FILE.
        (Os::Haiku, ClipOp::PasteImage) => &[("clipboard", &["-s"])],
        (Os::Linux | Os::OtherUnix, ClipOp::Copy) => if wayland { WL_FIRST_COPY } else { X_FIRST_COPY },
        (Os::Linux | Os::OtherUnix, ClipOp::PasteImage) => if wayland { WL_FIRST_PASTE } else { X_FIRST_PASTE },
        // No helper to call: copy goes by OSC 52 and paste is unsupported
        // (it used to try the Linux tools on copy only).
        (Os::Windows | Os::Other, _) => &[],
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn current_is_the_build_target() {
        let expect = match std::env::consts::OS {
            "haiku" => Os::Haiku,
            "macos" => Os::Mac,
            "linux" => Os::Linux,
            "windows" => Os::Windows,
            _ if cfg!(unix) => Os::OtherUnix,
            _ => Os::Other,
        };
        assert_eq!(CURRENT, expect);
    }

    /// Any OS that isn't macOS or Linux used to be called Haiku.
    #[test]
    fn every_tagline_names_its_own_os_or_none() {
        for os in Os::ALL {
            let t = caps(os).tagline;
            assert!(t.starts_with("an agentic coding CLI"), "{os:?}: {t}");
            assert_eq!(t.contains("Haiku"), os == Os::Haiku, "{os:?}: {t}");
        }
        assert!(caps(Os::Windows).tagline.ends_with("Windows"));
        assert!(caps(Os::Mac).tagline.ends_with("macOS"));
        assert!(caps(Os::Linux).tagline.ends_with("Linux"));
    }

    #[test]
    fn shell_rules_only_where_the_userland_isnt_gnu() {
        assert!(caps(Os::Haiku).shell_rule.contains("not Linux") && caps(Os::Haiku).shell_rule.contains("pkgman"));
        assert!(caps(Os::Mac).shell_rule.contains("no GNU `timeout`"));
        assert_eq!(caps(Os::Linux).shell_rule, "");
        for os in Os::ALL {
            let r = caps(os).shell_rule;
            assert!(r.is_empty() || r.starts_with('\n'), "{os:?}: a rule starts on its own line");
        }
    }

    #[test]
    fn only_haiku_keeps_settings_outside_dot_config() {
        for os in Os::ALL {
            let dir = caps(os).config_subdir;
            assert_eq!(dir == ".config/haikucode", os != Os::Haiku, "{os:?}: {dir}");
        }
        assert_eq!(caps(Os::Haiku).config_subdir, "config/settings/haikucode");
    }

    #[test]
    fn openers_and_updates() {
        assert_eq!(caps(Os::Haiku).opener, Some("open"));
        assert_eq!(caps(Os::Mac).opener, Some("open"));
        assert_eq!(caps(Os::Linux).opener, Some("xdg-open"));
        assert_eq!(caps(Os::Windows).opener, Some("explorer"));
        assert_eq!(caps(Os::Other).opener, None);
        for os in Os::ALL {
            assert_eq!(caps(os).update == UpdateKind::HaikuPackage, os == Os::Haiku, "{os:?}");
        }
    }

    #[test]
    fn sandbox_backends_and_temp_dirs() {
        assert_eq!(caps(Os::Mac).sandbox, SandboxBackend::SandboxExec);
        assert_eq!(caps(Os::Linux).sandbox, SandboxBackend::Landlock);
        for os in [Os::Haiku, Os::Windows, Os::OtherUnix, Os::Other] {
            assert_eq!(caps(os).sandbox, SandboxBackend::None, "{os:?}");
        }
        assert!(caps(Os::Linux).temp_dirs.contains(&"/dev/shm"));
        assert!(!caps(Os::Mac).temp_dirs.contains(&"/dev/shm"));
        assert!(caps(Os::Windows).temp_dirs.is_empty());
    }

    #[test]
    fn only_haiku_draws_the_logo_without_half_blocks() {
        for os in Os::ALL {
            assert_eq!(caps(os).half_blocks, os != Os::Haiku, "{os:?}");
        }
    }

    /// Copy and paste used to disagree: copy always tried wl-copy first,
    /// paste ordered by WAYLAND_DISPLAY.
    #[test]
    fn copy_and_paste_order_the_session_tool_first() {
        for os in [Os::Linux, Os::OtherUnix] {
            for op in [ClipOp::Copy, ClipOp::PasteImage] {
                let wl = clipboard_tools(os, true, op);
                let x = clipboard_tools(os, false, op);
                assert!(wl[0].0.starts_with("wl-"), "{os:?} {op:?}: {wl:?}");
                assert_eq!(x[0].0, "xclip", "{os:?} {op:?}: {x:?}");
                // The same tools either way, just reordered.
                let mut a: Vec<_> = wl.iter().map(|t| t.0).collect();
                let mut b: Vec<_> = x.iter().map(|t| t.0).collect();
                a.sort();
                b.sort();
                assert_eq!(a, b);
            }
        }
    }

    /// Non-unix copy used to try the Linux tools while paste said unsupported.
    #[test]
    fn every_os_has_consistent_clipboard_rows() {
        for os in Os::ALL {
            for wayland in [false, true] {
                let copy = clipboard_tools(os, wayland, ClipOp::Copy);
                let paste = clipboard_tools(os, wayland, ClipOp::PasteImage);
                assert_eq!(paste.is_empty(), caps(os).paste == PasteVia::Unsupported, "{os:?}");
                // A desktop without a paste tool has no copy tool either:
                // copy then goes by OSC 52.
                assert_eq!(copy.is_empty(), paste.is_empty(), "{os:?}");
                assert!(copy.iter().chain(paste).all(|(p, _)| !p.is_empty()));
            }
        }
        assert_eq!(clipboard_tools(Os::Mac, true, ClipOp::Copy), &[("pbcopy", &[] as &[&str])]);
        assert_eq!(clipboard_tools(Os::Haiku, false, ClipOp::Copy), &[("clipboard", &["-i"] as &[&str])]);
        assert!(clipboard_tools(Os::Windows, false, ClipOp::Copy).is_empty());
    }
}
