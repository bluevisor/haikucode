//! sudo password support for the agent's bash tool.
//!
//! The agent runs bash commands with no usable terminal for input — the TUI owns
//! the tty in raw mode — so `sudo` can't prompt for a password the normal way
//! (on the framebuffer console it can't reach a tty at all). Instead we register
//! an askpass helper, which is haikucode itself re-invoked as
//! `haikucode --askpass <socket>`, plus a `sudo` shim on PATH that forces
//! `sudo -A`. When sudo needs a password it runs the helper; the helper connects
//! back to the running haikucode over a private Unix socket; haikucode pops a masked
//! in-TUI prompt and returns what the user types.
//!
//! The password is only ever held in memory and handed straight to the local
//! sudo process. It is never logged, echoed to the transcript, written to the
//! session/history file, or sent over the network.

use crate::agent::UiEvent;
use crate::config::config_dir;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Sender};
use std::time::Duration;

/// `haikucode --askpass <sock> [prompt...]`: the helper sudo executes. It connects
/// to the running haikucode, hands over the prompt sudo gave us, reads the password
/// back, and prints it on stdout for sudo. Returns the process exit code —
/// non-zero on any failure or user cancel, so sudo aborts rather than trying a
/// blank password.
pub fn run_helper(sock: &str, prompt: &str) -> i32 {
    let stream = match UnixStream::connect(sock) {
        Ok(s) => s,
        Err(_) => return 1,
    };
    // Forward sudo's prompt as a single line (collapse any newlines defensively).
    let one_line = prompt.replace(['\n', '\r'], " ");
    if writeln!(&stream, "{one_line}").is_err() {
        return 1;
    }
    let mut reader = BufReader::new(&stream);
    let mut pw = String::new();
    if reader.read_line(&mut pw).is_err() {
        return 1;
    }
    let pw = pw.strip_suffix('\n').unwrap_or(&pw);
    if pw.is_empty() {
        return 1; // cancelled (or empty) — don't attempt a blank password
    }
    println!("{pw}");
    0
}

/// Install the askpass helper + sudo shim and start the listener. Sets
/// `SUDO_ASKPASS` and prepends the shim dir to `PATH` in this process's
/// environment so the agent's bash children inherit both. No-op if sudo isn't
/// installed or any setup step fails. Must be called on the only live thread
/// (before the worker is spawned), since it mutates the process environment.
pub fn setup(ui: Sender<UiEvent>) {
    let Some(sudo) = find_sudo() else { return }; // no sudo here — nothing to do
    let Ok(exe) = std::env::current_exe() else { return };

    let dir = config_dir().join("run");
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let _ = std::fs::set_permissions(&dir, std::fs::Permissions::from_mode(0o700));

    // Per-process socket and helper: one shared `askpass.sock` meant a
    // second instance unlinked the first one's socket and took over its sudo
    // prompts. Leftovers of instances that died are cleared here instead.
    remove_stale(&dir, pid_alive);
    let pid = std::process::id();
    let sock = dir.join(format!("askpass-{pid}.sock"));
    let _ = std::fs::remove_file(&sock); // our own pid's, from a crashed run
    let listener = match UnixListener::bind(&sock) {
        Ok(l) => l,
        Err(_) => return,
    };
    let _ = std::fs::set_permissions(&sock, std::fs::Permissions::from_mode(0o600));

    // askpass helper: re-exec haikucode in --askpass mode, forwarding sudo's prompt.
    let askpass = dir.join(format!("askpass-{pid}.sh"));
    let script = format!(
        "#!/bin/sh\nexec '{}' --askpass '{}' \"$@\"\n",
        exe.display(),
        sock.display()
    );
    if !write_exec(&askpass, &script, 0o700) {
        return;
    }

    // sudo shim: force `sudo -A` so sudo always uses our askpass helper instead
    // of trying to read from the (raw-mode) terminal it can't actually use.
    let shim_dir = dir.join("bin");
    if std::fs::create_dir_all(&shim_dir).is_err() {
        return;
    }
    let shim = shim_dir.join("sudo");
    let shim_script = format!("#!/bin/sh\nexec '{}' -A \"$@\"\n", sudo.display());
    if !write_exec(&shim, &shim_script, 0o755) {
        return;
    }

    // Make the agent's bash children use both. Safe: no other thread is running.
    std::env::set_var("SUDO_ASKPASS", &askpass);
    match std::env::var_os("PATH") {
        Some(path) => {
            let mut paths = vec![shim_dir.clone()];
            paths.extend(std::env::split_paths(&path));
            if let Ok(joined) = std::env::join_paths(paths) {
                std::env::set_var("PATH", joined);
            }
        }
        None => std::env::set_var("PATH", &shim_dir),
    }

    // Listener: one masked prompt per connection (sudo retries open new ones).
    std::thread::spawn(move || {
        for conn in listener.incoming() {
            match conn {
                Ok(stream) => handle_conn(stream, &ui),
                // A signal or a client that hung up before accept: transient,
                // and ending this loop would leave every later sudo prompt
                // with no one listening.
                Err(e) if matches!(e.kind(), std::io::ErrorKind::Interrupted | std::io::ErrorKind::ConnectionAborted) => continue,
                Err(_) => break,
            }
        }
    });
}

/// Serve one askpass request: read the prompt sudo gave us, ask the UI thread
/// for the password, and write the answer back (empty line = user cancelled).
fn handle_conn(stream: UnixStream, ui: &Sender<UiEvent>) {
    // Connections are served one at a time, so a client that connects and
    // sends nothing must not hold up every later sudo prompt.
    let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
    let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
    let Some(prompt) = read_prompt(&stream) else { return };
    let (tx, rx) = mpsc::channel::<Option<String>>();
    if ui
        .send(UiEvent::PasswordRequest { prompt: prompt.trim().to_string(), reply: tx })
        .is_err()
    {
        return;
    }
    let pw = rx.recv().ok().flatten().unwrap_or_default();
    let _ = writeln!(&stream, "{pw}");
}

/// The prompt line a helper sends, capped at 4 KB. None on a timeout, an
/// error, or a connection that closed without a full line (nothing to ask).
fn read_prompt(stream: &UnixStream) -> Option<String> {
    let mut line = Vec::new();
    let (n, _) = crate::proc::read_line_capped(&mut BufReader::new(stream), &mut line, 4096).ok()?;
    (n > 0 && line.ends_with(b"\n")).then(|| String::from_utf8_lossy(&line).into_owned())
}

/// Delete the `askpass-<pid>.sock` / `.sh` files of instances that are gone.
fn remove_stale(dir: &Path, alive: impl Fn(u32) -> bool) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    for e in entries.flatten() {
        let name = e.file_name();
        let Some(pid) = name
            .to_str()
            .and_then(|n| n.strip_prefix("askpass-"))
            .and_then(|n| n.strip_suffix(".sock").or_else(|| n.strip_suffix(".sh")))
            .and_then(|p| p.parse::<u32>().ok())
        else {
            continue;
        };
        if pid != std::process::id() && !alive(pid) {
            let _ = std::fs::remove_file(e.path());
        }
    }
}

/// Whether process `pid` exists (signal 0 checks without sending anything;
/// EPERM means it exists but isn't ours).
fn pid_alive(pid: u32) -> bool {
    let Ok(pid) = i32::try_from(pid) else { return false };
    // SAFETY: kill with signal 0 only performs the existence/permission check.
    let sent = unsafe { libc::kill(pid, 0) } == 0;
    sent || std::io::Error::last_os_error().raw_os_error() == Some(libc::EPERM)
}

/// Write an executable script atomically: the sudo shim is shared by every
/// instance, and an in-place rewrite would let a concurrent `sudo` exec a
/// half-written file.
fn write_exec(path: &Path, contents: &str, mode: u32) -> bool {
    if crate::config::atomic_write(path, contents.as_bytes()).is_err() {
        return false;
    }
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).is_ok()
}

fn find_sudo() -> Option<PathBuf> {
    ["/usr/bin/sudo", "/bin/sudo", "/usr/local/bin/sudo", "/sbin/sudo"]
        .iter()
        .map(Path::new)
        .find(|p| p.exists())
        .map(Path::to_path_buf)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stale_files_of_dead_instances_are_removed_and_live_ones_kept() {
        let dir = std::env::temp_dir().join(format!("haikucode-askpass-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let me = std::process::id();
        for name in ["askpass-111.sock", "askpass-111.sh", "askpass-222.sock", &format!("askpass-{me}.sock"), "askpass.sock", "askpass-x.sh"] {
            std::fs::write(dir.join(name), "").unwrap();
        }
        remove_stale(&dir, |pid| pid == 222);
        let mut left: Vec<String> =
            std::fs::read_dir(&dir).unwrap().flatten().map(|e| e.file_name().to_string_lossy().into_owned()).collect();
        left.sort();
        let mut want = vec!["askpass-222.sock".to_string(), format!("askpass-{me}.sock"), "askpass-x.sh".into(), "askpass.sock".into()];
        want.sort();
        assert_eq!(left, want);
        assert!(pid_alive(me));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A client that connects and sends nothing (or hangs up) gets no prompt
    /// and doesn't hold the listener past the read deadline.
    #[test]
    fn prompt_needs_a_full_line() {
        let (a, b) = UnixStream::pair().unwrap();
        drop(b);
        assert_eq!(read_prompt(&a), None);
        let (a, mut b) = UnixStream::pair().unwrap();
        b.write_all(b"[sudo] password for me:\n").unwrap();
        assert_eq!(read_prompt(&a).as_deref(), Some("[sudo] password for me:\n"));
        let (a, _b) = UnixStream::pair().unwrap();
        a.set_read_timeout(Some(Duration::from_millis(100))).unwrap();
        let t = std::time::Instant::now();
        assert_eq!(read_prompt(&a), None);
        assert!(t.elapsed() < Duration::from_secs(2));
    }
}
