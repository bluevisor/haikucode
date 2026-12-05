//! bash: one-shot commands (in the sandbox) and background jobs.

use crate::api::{truncate, MAX_TOOL_OUTPUT};
use std::collections::HashMap;
use std::io::Read;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

// ----------------------------------------------------------------- bash -----

/// `sh -c command`, inside the OS sandbox when one is configured (see
/// `sandbox`). Returns the command, what must outlive its spawn, the active
/// sandbox (to explain failures), and a one-time "unavailable" warning.
fn shell(command: &str, cwd: &Path) -> (Command, Option<crate::sandbox::Guard>, Option<crate::sandbox::Sandbox>, Option<String>) {
    match crate::sandbox::Sandbox::current(cwd) {
        Some(sb) => {
            let (cmd, guard, warn) = sb.shell(command);
            (cmd, Some(guard), warn.is_none().then_some(sb), warn)
        }
        None => {
            let mut cmd = Command::new("sh");
            cmd.arg("-c").arg(command);
            (cmd, None, None, None)
        }
    }
}

/// Bytes of each of stdout and stderr a one-shot command keeps (head and
/// tail halves) while it runs; the tool result is cut far shorter anyway.
const BASH_OUT_CAP: usize = 1_000_000;

pub fn bash(command: &str, timeout: u64, cwd: &Path, cancel: &AtomicBool) -> String {
    // `_guard` keeps the Linux sandbox ruleset open until the child is spawned.
    let (mut cmd, _guard, sandbox, warning) = shell(command, cwd);
    cmd.current_dir(cwd);
    // Own process group (see `proc`), so a timeout or an Esc kills the whole
    // tree; polled so an Esc interrupts a long-running command at once.
    let deadline = Duration::from_secs(timeout.max(1));
    let output = match crate::proc::run_with(&mut cmd, deadline, BASH_OUT_CAP, None, Some(cancel)) {
        Ok(o) => o,
        Err(e) => return format!("ERROR: failed to spawn shell: {e}"),
    };
    let code = match output.end {
        crate::proc::End::Cancelled => return "ERROR: interrupted by user".to_string(),
        crate::proc::End::TimedOut => return format!("ERROR: command timed out after {timeout}s"),
        crate::proc::End::Exited(s) => s.code().unwrap_or(-1),
    };
    let mut out = output.stdout.text();
    let stderr = output.stderr.text();
    if !stderr.trim().is_empty() {
        if !out.is_empty() {
            out.push('\n');
        }
        out.push_str("[stderr]\n");
        out.push_str(&stderr);
    }
    out = out.trim_end().to_string();
    out.push_str(&format!("\n[exit {code}]"));
    if let Some(note) = sandbox.as_ref().and_then(|sb| sb.explain(&out, code)) {
        out.push('\n');
        out.push_str(&note);
    }
    if let Some(w) = &warning {
        out = format!("{w}\n{out}");
    }
    truncate(out.trim(), MAX_TOOL_OUTPUT)
}

// -------------------------------------------------------- background jobs ---

/// A shell command running detached from the agent loop. Output accumulates
/// in `buf`; `read_to` tracks how much bash_output has already returned.
struct Job {
    pid: u32,
    command: String,
    buf: Arc<Mutex<String>>,
    exit: Arc<Mutex<Option<i32>>>,
    read_to: usize,
}

const JOB_BUF_MAX: usize = 1_000_000;
/// Longest single line a job's output keeps; the rest of the line is dropped.
const JOB_LINE_MAX: usize = 64 * 1024;

/// Copy a job's output into `buf` until the pipe closes. Reads raw bytes:
/// `read_line` errors on output that isn't UTF-8, which stopped the reader,
/// let the pipe fill and blocked the job forever. Past `JOB_BUF_MAX` it keeps
/// reading (and discarding) for the same reason.
fn drain_job_output(pipe: impl Read, buf: &Mutex<String>) {
    let mut reader = std::io::BufReader::new(pipe);
    let mut line = Vec::new();
    while let Ok((n, cut)) = crate::proc::read_line_capped(&mut reader, &mut line, JOB_LINE_MAX) {
        if n == 0 {
            break;
        }
        let mut b = buf.lock().unwrap_or_else(|e| e.into_inner());
        if b.len() < JOB_BUF_MAX {
            b.push_str(&String::from_utf8_lossy(&line));
            if cut {
                b.push_str(&format!(" ... [line cut at {JOB_LINE_MAX} bytes]\n"));
            }
        }
    }
}

fn jobs() -> &'static Mutex<HashMap<u32, Job>> {
    static JOBS: OnceLock<Mutex<HashMap<u32, Job>>> = OnceLock::new();
    JOBS.get_or_init(|| Mutex::new(HashMap::new()))
}

const MAX_BG_JOBS: usize = 64;

pub fn bash_background(command: &str, cwd: &Path) -> String {
    static NEXT_ID: AtomicU32 = AtomicU32::new(1);
    // `_guard` keeps the Linux sandbox ruleset open until the child is spawned.
    let (mut cmd, _guard, sandbox, warning) = shell(command, cwd);
    cmd.current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    // Own process group, so bash_kill can take out the whole pipeline.
    crate::proc::own_group(&mut cmd);
    let mut child = match cmd.spawn() {
        Ok(c) => c,
        Err(e) => return format!("ERROR: failed to spawn shell: {e}"),
    };
    let pid = child.id();
    let buf = Arc::new(Mutex::new(String::new()));
    let exit = Arc::new(Mutex::new(None));
    let pipes: [Option<Box<dyn Read + Send>>; 2] = [
        child.stdout.take().map(|p| Box::new(p) as _),
        child.stderr.take().map(|p| Box::new(p) as _),
    ];
    for pipe in pipes.into_iter().flatten() {
        let buf = buf.clone();
        std::thread::spawn(move || drain_job_output(pipe, &buf));
    }
    {
        let exit = exit.clone();
        std::thread::spawn(move || {
            let code = child.wait().ok().and_then(|s| s.code()).unwrap_or(-1);
            *exit.lock().unwrap() = Some(code);
        });
    }
    let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
    let mut map = jobs().lock().unwrap();
    // Evict finished jobs when the table gets large, to avoid unbounded memory.
    if map.len() >= MAX_BG_JOBS {
        map.retain(|_, j| j.exit.lock().unwrap().is_none());
    }
    map.insert(
        id,
        Job { pid, command: command.to_string(), buf, exit, read_to: 0 },
    );
    drop(map);
    let mut msg = format!("Started background job {id} (pid {pid}). Poll with bash_output, stop with bash_kill.");
    if let Some(sb) = &sandbox {
        msg.push_str(&format!(" It runs in the {}.", sb.describe()));
    }
    if let Some(w) = warning {
        msg = format!("{w}\n{msg}");
    }
    msg
}

/// Output produced since the last bash_output call, plus run status.
pub fn bash_output(id: u64) -> String {
    if id > u32::MAX as u64 {
        return format!("ERROR: invalid job id {id} (max {})", u32::MAX);
    }
    let mut map = jobs().lock().unwrap();
    let Some(job) = map.get_mut(&(id as u32)) else {
        return format!("ERROR: no background job {id}");
    };
    let buf = job.buf.lock().unwrap();
    let new = buf[job.read_to..].to_string();
    job.read_to = buf.len();
    drop(buf);
    let status = match *job.exit.lock().unwrap() {
        Some(code) => format!("[exited {code}]"),
        None => "[running]".to_string(),
    };
    let header = format!("job {id}: {}", truncate(&job.command, 100));
    let body = if new.is_empty() { "(no new output)".to_string() } else { truncate(&new, MAX_TOOL_OUTPUT) };
    format!("{header}\n{body}\n{status}")
}

pub fn bash_kill(id: u64) -> String {
    if id > u32::MAX as u64 {
        return format!("ERROR: invalid job id {id} (max {})", u32::MAX);
    }
    let map = jobs().lock().unwrap();
    let Some(job) = map.get(&(id as u32)) else {
        return format!("ERROR: no background job {id}");
    };
    if job.exit.lock().unwrap().is_some() {
        return format!("job {id} has already exited");
    }
    let pid = job.pid;
    drop(map);
    crate::proc::kill_group(pid);
    format!("killed job {id} (process group {pid})")
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn background_job_lifecycle() {
        let cwd = std::env::temp_dir();
        let start = bash_background("echo hello; sleep 30", &cwd);
        assert!(start.contains("Started background job"), "got: {start}");
        let id: u64 = start
            .split_whitespace()
            .nth(3)
            .and_then(|s| s.parse().ok())
            .expect("job id in start message");
        std::thread::sleep(Duration::from_millis(300));
        let out = bash_output(id);
        assert!(out.contains("hello"), "got: {out}");
        assert!(out.contains("[running]"), "got: {out}");
        // Second poll returns only new output.
        let out2 = bash_output(id);
        assert!(out2.contains("(no new output)"), "got: {out2}");
        let killed = bash_kill(id);
        assert!(killed.contains("killed job"), "got: {killed}");
        std::thread::sleep(Duration::from_millis(300));
        assert!(bash_output(id).contains("[exited"), "job should be dead");
        assert!(bash_output(999).starts_with("ERROR"));
    }

    #[test]
    fn bash_cancel_interrupts_long_command() {
        // A long sleep must be killed within ~poll interval of the cancel flag
        // flipping (the Esc-interrupt path), not run to completion.
        let cwd = std::env::temp_dir();
        let cancel = Arc::new(AtomicBool::new(false));
        let c2 = cancel.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            c2.store(true, Ordering::Relaxed);
        });
        let start = Instant::now();
        let out = bash("sleep 30", 30, &cwd, &cancel);
        let elapsed = start.elapsed();
        assert!(out.contains("interrupted by user"), "got: {out}");
        assert!(elapsed < Duration::from_secs(3), "took too long: {elapsed:?}");
    }

    #[test]
    fn bash_runs_without_cancel() {
        let cwd = std::env::temp_dir();
        let cancel = Arc::new(AtomicBool::new(false));
        let out = bash("echo hi", 10, &cwd, &cancel);
        assert!(out.contains("hi"), "got: {out}");
        assert!(out.contains("[exit 0]"), "got: {out}");
    }

    /// Output that isn't UTF-8 used to stop the job's reader; the pipe then
    /// filled and the job blocked forever. It must keep flowing and finish.
    #[test]
    fn background_job_survives_binary_output_and_huge_lines() {
        let cwd = std::env::temp_dir();
        let start = bash_background("printf '\\377\\376 bin\\n'; head -c 300000 /dev/zero | tr '\\0' x; echo; seq 1 20000; echo done", &cwd);
        let id: u64 = start.split_whitespace().nth(3).and_then(|s| s.parse().ok()).expect("job id");
        let t = Instant::now();
        let mut all = String::new();
        loop {
            let out = bash_output(id);
            all.push_str(&out);
            if out.contains("[exited") || t.elapsed() > Duration::from_secs(10) {
                break;
            }
            std::thread::sleep(Duration::from_millis(100));
        }
        assert!(all.contains("[exited 0]"), "job should finish: {}", truncate(&all, 500));
        assert!(all.contains("bin"), "the bytes that aren't UTF-8 decode lossily");
        let buf = jobs().lock().unwrap().get(&(id as u32)).map(|j| j.buf.lock().unwrap().clone()).unwrap();
        assert!(buf.contains("[line cut at"), "the 300 KB line is capped");
        assert!(buf.contains("\ndone\n"), "output after the long line still arrives");
    }

    #[test]
    fn bash_keeps_the_head_of_a_flood_and_times_out() {
        let cwd = std::env::temp_dir();
        let cancel = AtomicBool::new(false);
        let out = bash("yes abc | head -c 5000000; echo; echo tail-marker; exit 4", 30, &cwd, &cancel);
        assert!(out.starts_with("abc\nabc\n"), "{}", &out[..40]);
        assert!(out.contains("[truncated"), "still cut to the tool-output limit");
        assert!(out.chars().count() <= MAX_TOOL_OUTPUT + 10);
        let timed = bash("sleep 5", 1, &cwd, &cancel);
        assert_eq!(timed, "ERROR: command timed out after 1s");
    }
}
