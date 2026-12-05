//! The one process boundary (pattern E): every short-lived subprocess the app
//! waits on goes through `run`, which gives it a deadline, its own process
//! group (so a timeout takes out the grandchildren too), and capped output.
//!
//! Capping happens while the output is collected, not after: a command that
//! prints gigabytes used to be buffered whole by `wait_with_output` before the
//! caller truncated it. The drain keeps reading past the cap — throwing the
//! middle away — so the child never blocks on a full pipe and still exits.

use std::collections::VecDeque;
use std::io::{BufRead, Read, Write};
use std::process::{Command, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{mpsc, Arc, Mutex};
use std::time::{Duration, Instant};

/// How a run ended. A run that was killed has no exit status worth reading,
/// so it gets its own variant instead of a fake code.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum End {
    Exited(ExitStatus),
    TimedOut,
    Cancelled,
}

/// One captured stream: the first and last halves of the cap, joined by a
/// marker when the middle was dropped.
#[derive(Debug, Default)]
pub struct Stream {
    pub bytes: Vec<u8>,
    /// Bytes thrown away between the kept head and tail (0 = complete).
    pub dropped: u64,
    /// Newlines in the whole stream, dropped part included, so a caller can
    /// count lines of output it didn't keep.
    pub lines: u64,
}

impl Stream {
    pub fn text(&self) -> String {
        String::from_utf8_lossy(&self.bytes).into_owned()
    }
}

#[derive(Debug)]
pub struct Output {
    pub end: End,
    pub stdout: Stream,
    pub stderr: Stream,
}

impl Output {
    /// The exit code, None when killed (by us or a signal).
    pub fn code(&self) -> Option<i32> {
        match self.end {
            End::Exited(s) => s.code(),
            _ => None,
        }
    }
}

/// Kill `pid`'s whole process group (the child and everything it started).
/// Routed through `sh -c` like the bash tool always did: a bare
/// `Command::new("kill")` mis-targets the group in some sandboxes.
pub fn kill_group(pid: u32) {
    #[cfg(unix)]
    {
        let _ = Command::new("sh")
            .arg("-c")
            .arg(format!("kill -KILL -{pid}"))
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
    #[cfg(not(unix))]
    {
        let _ = Command::new("taskkill")
            .args(["/F", "/T", "/PID", &pid.to_string()])
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status();
    }
}

/// Put `cmd` in a process group of its own, so `kill_group` reaches the
/// whole tree it starts.
pub fn own_group(cmd: &mut Command) -> &mut Command {
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        cmd.process_group(0);
    }
    cmd
}

/// Run `cmd` to completion or `deadline`, feeding it `stdin` (None: no
/// stdin), and keep at most `out_cap` bytes of each of stdout and stderr.
/// `out_cap == 0` sends both to /dev/null instead (for a helper that forks a
/// daemon holding its stdout, like `wl-copy`: a captured pipe would stay
/// open until the deadline). Err only when the command can't be started.
pub fn run(cmd: &mut Command, deadline: Duration, out_cap: usize, stdin: Option<&[u8]>) -> std::io::Result<Output> {
    run_with(cmd, deadline, out_cap, stdin, None)
}

/// `run`, also giving up (and killing the group) as soon as `cancel` is set.
pub fn run_with(
    cmd: &mut Command,
    deadline: Duration,
    out_cap: usize,
    stdin: Option<&[u8]>,
    cancel: Option<&AtomicBool>,
) -> std::io::Result<Output> {
    let pipe = || if out_cap > 0 { Stdio::piped() } else { Stdio::null() };
    cmd.stdin(if stdin.is_some() { Stdio::piped() } else { Stdio::null() })
        .stdout(pipe())
        .stderr(pipe());
    own_group(cmd);
    let mut child = cmd.spawn()?;
    let pid = child.id();

    enum Event {
        Exit(std::io::Result<ExitStatus>),
        Eof,
    }
    let (tx, rx) = mpsc::channel();
    if let (Some(data), Some(mut sink)) = (stdin, child.stdin.take()) {
        // Written on its own thread: a child that never reads its stdin must
        // not wedge us on a full pipe. Dropping `sink` sends EOF.
        let data = data.to_vec();
        std::thread::spawn(move || {
            let _ = sink.write_all(&data);
        });
    }
    let bufs = [Arc::new(Mutex::new(CapBuf::new(out_cap))), Arc::new(Mutex::new(CapBuf::new(out_cap)))];
    let pipes: [Option<Box<dyn Read + Send>>; 2] = [
        child.stdout.take().map(|p| Box::new(p) as _),
        child.stderr.take().map(|p| Box::new(p) as _),
    ];
    let mut open = 0;
    for (pipe, buf) in pipes.into_iter().zip(&bufs) {
        let Some(mut pipe) = pipe else { continue };
        open += 1;
        let (buf, tx) = (buf.clone(), tx.clone());
        std::thread::spawn(move || {
            let mut chunk = [0u8; 64 * 1024];
            loop {
                match pipe.read(&mut chunk) {
                    Ok(0) => break,
                    Ok(n) => lock(&buf).push(&chunk[..n]),
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(_) => break,
                }
            }
            let _ = tx.send(Event::Eof);
        });
    }
    std::thread::spawn(move || {
        let _ = tx.send(Event::Exit(child.wait()));
    });

    let until = Instant::now() + deadline;
    let mut status: Option<ExitStatus> = None;
    let wait = |status: &mut Option<ExitStatus>, open: &mut usize, timeout: Duration| -> std::io::Result<bool> {
        match rx.recv_timeout(timeout) {
            Ok(Event::Exit(r)) => *status = Some(r?),
            Ok(Event::Eof) => *open -= 1,
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            // Every sender is gone: the waiter and both drains have finished.
            Err(mpsc::RecvTimeoutError::Disconnected) => return Ok(false),
        }
        Ok(true)
    };
    // Like `wait_with_output`, the run is over when the child has exited
    // *and* its pipes are closed (a backgrounded grandchild can hold them).
    let end = loop {
        if let (Some(s), 0) = (status, open) {
            break End::Exited(s);
        }
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            break End::Cancelled;
        }
        let left = until.saturating_duration_since(Instant::now());
        if left.is_zero() {
            break End::TimedOut;
        }
        // Poll briefly only when there's a cancel flag to watch.
        let step = if cancel.is_some() { left.min(Duration::from_millis(50)) } else { left };
        if !wait(&mut status, &mut open, step)? {
            match status {
                Some(s) => break End::Exited(s),
                None => return Err(std::io::Error::other("lost track of the child process")),
            }
        }
    };
    if !matches!(end, End::Exited(_)) {
        kill_group(pid);
        // Give the waiter a moment to reap the child and the drains to
        // collect what was in flight.
        let grace = Instant::now() + Duration::from_millis(500);
        while status.is_none() || open > 0 {
            let left = grace.saturating_duration_since(Instant::now());
            if left.is_zero() || !wait(&mut status, &mut open, left).unwrap_or(false) {
                break;
            }
        }
    }
    let [out, err] = bufs.map(|b| std::mem::take(&mut *lock(&b)).finish());
    Ok(Output { end, stdout: out, stderr: err })
}

/// Start `cmd` without waiting for it, and reap it on a background thread
/// when it exits, so a launcher (`open`, `xdg-open`) never lingers as a
/// zombie. No deadline and no kill: what it starts (a browser) may rightly
/// outlive us.
pub fn spawn_reaped(cmd: &mut Command) -> std::io::Result<()> {
    let mut child = cmd.stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).spawn()?;
    std::thread::spawn(move || {
        let _ = child.wait();
    });
    Ok(())
}

/// Read one `\n`-terminated line into `buf` (newline kept), storing at most
/// `cap` bytes and discarding the rest of an overlong line, so one endless
/// line can't grow memory without bound. Returns (bytes consumed, whether
/// the line was cut); 0 consumed means end of stream. Bytes are kept raw, so
/// output that isn't UTF-8 doesn't stop the reader the way `read_line` does.
pub fn read_line_capped<R: BufRead + ?Sized>(r: &mut R, buf: &mut Vec<u8>, cap: usize) -> std::io::Result<(usize, bool)> {
    buf.clear();
    let (mut total, mut cut) = (0, false);
    loop {
        let avail = match r.fill_buf() {
            Ok(b) => b,
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        if avail.is_empty() {
            return Ok((total, cut));
        }
        let (n, done) = match avail.iter().position(|&b| b == b'\n') {
            Some(i) => (i + 1, true),
            None => (avail.len(), false),
        };
        let room = cap.saturating_sub(buf.len());
        cut |= n > room;
        buf.extend_from_slice(&avail[..n.min(room)]);
        r.consume(n);
        total += n;
        if done {
            return Ok((total, cut));
        }
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

/// Keeps the first and last halves of `cap` bytes of a stream and counts
/// what fell out of the middle.
#[derive(Default)]
struct CapBuf {
    head_cap: usize,
    tail_cap: usize,
    head: Vec<u8>,
    tail: VecDeque<u8>,
    dropped: u64,
    lines: u64,
}

impl CapBuf {
    fn new(cap: usize) -> CapBuf {
        CapBuf { head_cap: cap / 2, tail_cap: cap - cap / 2, ..Default::default() }
    }

    fn push(&mut self, data: &[u8]) {
        self.lines += data.iter().filter(|&&b| b == b'\n').count() as u64;
        let take = data.len().min(self.head_cap - self.head.len());
        self.head.extend_from_slice(&data[..take]);
        let rest = &data[take..];
        if rest.len() >= self.tail_cap {
            self.dropped += (self.tail.len() + rest.len() - self.tail_cap) as u64;
            self.tail.clear();
            self.tail.extend(&rest[rest.len() - self.tail_cap..]);
        } else {
            self.tail.extend(rest);
            let over = self.tail.len().saturating_sub(self.tail_cap);
            self.tail.drain(..over);
            self.dropped += over as u64;
        }
    }

    fn finish(self) -> Stream {
        let mut bytes = self.head;
        if self.dropped > 0 {
            bytes.extend_from_slice(format!("\n... [{} bytes dropped] ...\n", self.dropped).as_bytes());
        }
        bytes.extend(self.tail);
        Stream { bytes, dropped: self.dropped, lines: self.lines }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sh(script: &str) -> Command {
        let mut c = Command::new("sh");
        c.arg("-c").arg(script);
        c
    }

    #[test]
    fn cap_keeps_head_and_tail_and_counts_the_middle() {
        let mut b = CapBuf::new(8);
        for chunk in [&b"ab"[..], b"cdef", b"\n", b"ghijklmnop\nq"] {
            b.push(chunk);
        }
        let s = b.finish();
        // 4 head bytes + 4 tail bytes kept out of 19.
        assert_eq!(s.dropped, 11);
        assert_eq!(s.lines, 2);
        let text = s.text();
        assert!(text.starts_with("abcd\n... [11 bytes dropped] ...\n"), "{text:?}");
        assert!(text.ends_with("op\nq"), "{text:?}");
        let small = {
            let mut b = CapBuf::new(100);
            b.push(b"hello");
            b.finish()
        };
        assert_eq!((small.text().as_str(), small.dropped), ("hello", 0));
    }

    #[test]
    fn run_captures_both_streams_and_the_exit_code() {
        let out = run(&mut sh("echo out; echo err >&2; exit 3"), Duration::from_secs(10), 1024, None).unwrap();
        assert_eq!(out.code(), Some(3));
        assert_eq!((out.stdout.text().as_str(), out.stderr.text().as_str()), ("out\n", "err\n"));
    }

    #[test]
    fn run_feeds_stdin() {
        let out = run(&mut sh("cat"), Duration::from_secs(10), 1024, Some(b"piped")).unwrap();
        assert_eq!(out.code(), Some(0));
        assert_eq!(out.stdout.text(), "piped");
    }

    /// Several MB of output: memory stays at the cap, and the child isn't
    /// blocked on a full pipe (it exits, with its true exit code).
    #[test]
    fn run_caps_a_flood_during_collection() {
        let out = run(&mut sh("yes 0123456789 | head -c 5000000; echo; echo last"), Duration::from_secs(20), 4096, None)
            .unwrap();
        assert_eq!(out.code(), Some(0), "{:?}", out.end);
        assert!(out.stdout.bytes.len() < 4096 + 64);
        assert!(out.stdout.dropped > 4_000_000);
        assert!(out.stdout.text().ends_with("\nlast\n"));
        assert!(out.stdout.lines > 400_000, "line count covers the dropped middle");
    }

    #[test]
    fn deadline_kills_the_whole_group() {
        let t = Instant::now();
        // The backgrounded sleep holds the pipe open; only a group kill ends it.
        let out = run(&mut sh("sleep 30 & sleep 30"), Duration::from_millis(300), 1024, None).unwrap();
        assert_eq!(out.end, End::TimedOut);
        assert!(t.elapsed() < Duration::from_secs(5), "{:?}", t.elapsed());
    }

    #[test]
    fn cancel_stops_a_run() {
        let flag = Arc::new(AtomicBool::new(false));
        let f2 = flag.clone();
        std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(200));
            f2.store(true, Ordering::Relaxed);
        });
        let t = Instant::now();
        let out = run_with(&mut sh("sleep 30"), Duration::from_secs(30), 1024, None, Some(&flag)).unwrap();
        assert_eq!(out.end, End::Cancelled);
        assert!(t.elapsed() < Duration::from_secs(5));
    }

    #[test]
    fn no_capture_discards_output_and_spawn_failure_is_an_error() {
        let out = run(&mut sh("echo hi"), Duration::from_secs(10), 0, None).unwrap();
        assert!(out.code() == Some(0) && out.stdout.bytes.is_empty());
        assert!(run(&mut Command::new("/nonexistent/haikucode-test"), Duration::from_secs(1), 10, None).is_err());
    }

    #[test]
    fn capped_lines_cut_long_ones_and_keep_bytes_that_arent_utf8() {
        let data = b"short\n0123456789abcdef\n\xff\xfe bad\nlast".to_vec();
        let mut r = std::io::BufReader::with_capacity(4, std::io::Cursor::new(data));
        let mut line = Vec::new();
        let mut got = Vec::new();
        loop {
            let (n, cut) = read_line_capped(&mut r, &mut line, 8).unwrap();
            if n == 0 {
                break;
            }
            got.push((String::from_utf8_lossy(&line).into_owned(), n, cut));
        }
        assert_eq!(
            got,
            [
                ("short\n".to_string(), 6, false),
                ("01234567".to_string(), 17, true),
                ("\u{fffd}\u{fffd} bad\n".to_string(), 7, false),
                ("last".to_string(), 4, false),
            ]
        );
    }
}
