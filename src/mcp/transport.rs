//! MCP transports: stdio (newline JSON-RPC) and Streamable HTTP, and one connected server.

use super::{transport_of, Fail, Transport, INIT_TIMEOUT, MAX_PAGES, PROTOCOL_VERSION, SUPPORTED};
use crate::config::McpServerConfig;
use serde_json::{json, Value};
use std::io::{BufRead, BufReader, Read, Write};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver};
use std::time::{Duration, Instant};

// ---------------------------------------------------------------------------
// stdio transport
// ---------------------------------------------------------------------------

/// Largest single message (a stdio line, an SSE event, a JSON body) read
/// from a server. Generous — a resource can carry a base64 image — but a
/// server that never sends a newline can no longer grow memory without bound.
const MAX_MESSAGE: usize = 64 * 1024 * 1024;

/// What the stdout reader hands over: a line, or notice that one was too
/// long to keep (its JSON would be cut, so it couldn't be parsed anyway).
enum Incoming {
    Line(String),
    TooLong,
}

struct StdioConn {
    child: Child,
    /// Lines for the writer thread, which owns the server's stdin: a server
    /// that stops reading fills the pipe and blocks that thread, not us — the
    /// call then times out and the server is restarted.
    stdin: mpsc::Sender<Vec<u8>>,
    rx: Receiver<Incoming>,
}

impl StdioConn {
    fn spawn(cfg: &McpServerConfig) -> Result<StdioConn, Fail> {
        let mut cmd = Command::new(&cfg.command);
        cmd.args(&cfg.args).envs(&cfg.env).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::null());
        // Its own process group, so `close` also stops what an `npx` or
        // `uvx` launcher started (killing only the launcher orphaned them).
        crate::proc::own_group(&mut cmd);
        let mut child = cmd.spawn().map_err(|e| Fail::Transport(format!("spawn failed: {e}")))?;
        let mut stdin = child.stdin.take().ok_or(Fail::Transport("no stdin".into()))?;
        let stdout = child.stdout.take().ok_or(Fail::Transport("no stdout".into()))?;
        let (in_tx, in_rx) = mpsc::channel::<Vec<u8>>();
        std::thread::spawn(move || {
            for line in in_rx {
                if stdin.write_all(&line).and_then(|_| stdin.flush()).is_err() {
                    break;
                }
            }
        });
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let mut reader = BufReader::new(stdout);
            let mut line = Vec::new();
            while let Ok((n, cut)) = crate::proc::read_line_capped(&mut reader, &mut line, MAX_MESSAGE) {
                if n == 0 {
                    break;
                }
                let msg = if cut {
                    Incoming::TooLong
                } else {
                    Incoming::Line(String::from_utf8_lossy(&line).trim_end().to_string())
                };
                if tx.send(msg).is_err() {
                    break;
                }
            }
        });
        Ok(StdioConn { child, stdin: in_tx, rx })
    }

    fn send(&mut self, msg: &Value) -> Result<(), Fail> {
        let mut line = msg.to_string().into_bytes();
        line.push(b'\n');
        self.stdin.send(line).map_err(|_| Fail::Transport("write failed: the server stopped reading".into()))
    }

    /// Wait for the response to `id`, skipping notifications and anything
    /// else. Polls `cancel` so Esc can abort a slow call.
    fn wait(&mut self, id: i64, method: &str, timeout: Duration, cancel: Option<&AtomicBool>) -> Result<Value, Fail> {
        let deadline = Instant::now() + timeout;
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err(Fail::Interrupted);
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(Fail::Timeout(format!("timed out waiting for {method}")));
            }
            let line = match self.rx.recv_timeout(left.min(Duration::from_millis(250))) {
                Ok(Incoming::Line(l)) => l,
                // Most likely our reply (notifications are small); an error,
                // not a transport failure, so the call isn't re-run.
                Ok(Incoming::TooLong) => {
                    return Err(Fail::Rpc(format!("the server sent a message over {} MB", MAX_MESSAGE >> 20)))
                }
                Err(mpsc::RecvTimeoutError::Timeout) => continue,
                Err(_) => return Err(Fail::Transport("server closed the connection".into())),
            };
            let Ok(msg) = serde_json::from_str::<Value>(&line) else { continue };
            if let Some(r) = pick(&msg, id) {
                return r;
            }
        }
    }

    /// Stop the server and everything it started, and reap it.
    fn close(&mut self) {
        crate::proc::kill_group(self.child.id());
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The outcome carried by `msg` if it is the response to our request `id`.
/// A server→client request can reuse the same number (separate id spaces),
/// so anything with a `method` is never a response.
fn pick(msg: &Value, id: i64) -> Option<Result<Value, Fail>> {
    if msg.get("id").and_then(Value::as_i64) != Some(id) || msg.get("method").is_some() {
        return None;
    }
    if let Some(err) = msg.get("error") {
        let m = err.get("message").and_then(Value::as_str).unwrap_or("unknown error");
        return Some(Err(Fail::Rpc(m.to_string())));
    }
    Some(Ok(msg.get("result").cloned().unwrap_or(Value::Null)))
}

// ---------------------------------------------------------------------------
// Streamable HTTP transport
// ---------------------------------------------------------------------------

/// The `data` payload of each event in a `text/event-stream`. Lines and
/// events are capped at `cap` bytes; `oversize` records that something was
/// cut, so a missing reply can be blamed on its size.
struct SseEvents<R> {
    body: R,
    cap: usize,
    line: Vec<u8>,
    oversize: bool,
}

impl<R: BufRead> SseEvents<R> {
    fn new(body: R, cap: usize) -> SseEvents<R> {
        SseEvents { body, cap, line: Vec::new(), oversize: false }
    }
}

impl<R: BufRead> Iterator for SseEvents<R> {
    type Item = String;
    fn next(&mut self) -> Option<String> {
        let mut data: Option<String> = None;
        loop {
            let Ok((n, cut)) = crate::proc::read_line_capped(&mut self.body, &mut self.line, self.cap) else {
                return data; // a broken stream ends like a closed one
            };
            if n == 0 {
                return data; // end of stream: flush what's pending
            }
            self.oversize |= cut;
            let raw = String::from_utf8_lossy(&self.line);
            let line = raw.strip_suffix('\n').unwrap_or(&raw);
            let line = line.strip_suffix('\r').unwrap_or(line);
            if line.is_empty() {
                if data.is_some() {
                    return data;
                }
                continue;
            }
            // `event:`, `id:`, `retry:` and `:` comments carry nothing we need.
            if let Some(rest) = line.strip_prefix("data:") {
                let rest = rest.strip_prefix(' ').unwrap_or(rest);
                match &mut data {
                    Some(d) if d.len() + rest.len() >= self.cap => self.oversize = true,
                    Some(d) => {
                        d.push('\n');
                        d.push_str(rest);
                    }
                    None => data = Some(rest.to_string()),
                }
            }
        }
    }
}

/// The messages in one JSON-RPC payload (a single message or a batch).
fn batch(msg: &Value) -> Vec<&Value> {
    match msg.as_array() {
        Some(a) => a.iter().collect(),
        None => vec![msg],
    }
}

/// The response to request `id` from an HTTP reply body: JSON (one message or
/// a batch), or an SSE stream that may carry notifications and server
/// requests before it.
fn read_response(content_type: &str, body: impl BufRead, id: i64, cap: usize) -> Result<Value, Fail> {
    let too_big = || Fail::Transport(format!("the reply was over {} MB", cap >> 20));
    if content_type.starts_with("text/event-stream") {
        let mut events = SseEvents::new(body, cap);
        for data in events.by_ref() {
            let Ok(msg) = serde_json::from_str::<Value>(&data) else { continue };
            if let Some(r) = batch(&msg).into_iter().find_map(|m| pick(m, id)) {
                return r;
            }
        }
        if events.oversize {
            return Err(too_big());
        }
        return Err(Fail::Transport("the event stream ended before the response".into()));
    }
    let mut bytes = Vec::new();
    body.take(cap as u64 + 1).read_to_end(&mut bytes).map_err(|e| Fail::Transport(format!("read failed: {e}")))?;
    if bytes.len() > cap {
        return Err(too_big());
    }
    let msg: Value = serde_json::from_slice(&bytes).map_err(|_| {
        let text = String::from_utf8_lossy(&bytes);
        Fail::Transport(format!("the reply isn't JSON: {}", crate::api::truncate(text.trim(), 200)))
    })?;
    batch(&msg)
        .into_iter()
        .find_map(|m| pick(m, id))
        .unwrap_or_else(|| Err(Fail::Transport("the reply held no response to the request".into())))
}

/// One POST of a JSON-RPC message. Returns the session id the server set (if
/// any) and, for a request (`id`), its response.
pub(super) fn http_post(
    agent: &ureq::Agent,
    url: &str,
    headers: &[(String, String)],
    body: &str,
    id: Option<i64>,
) -> Result<(Option<String>, Value), Fail> {
    let mut req = agent
        .post(url)
        .set("Content-Type", "application/json")
        .set("Accept", "application/json, text/event-stream");
    for (k, v) in headers {
        req = req.set(k, v);
    }
    match req.send_string(body) {
        Ok(resp) => {
            let sid = resp.header("mcp-session-id").map(str::to_string);
            let Some(id) = id else { return Ok((sid, Value::Null)) };
            if resp.status() == 202 {
                return Err(Fail::Transport("the server accepted the request but sent no response".into()));
            }
            let ct = resp.content_type().to_ascii_lowercase();
            let v = read_response(&ct, BufReader::new(resp.into_reader()), id, MAX_MESSAGE)?;
            Ok((sid, v))
        }
        Err(ureq::Error::Status(401, r)) => Err(Fail::Auth(r.header("www-authenticate").map(str::to_string))),
        Err(ureq::Error::Status(404, _)) => Err(Fail::Expired),
        Err(ureq::Error::Status(code, r)) => {
            let detail = r.into_string().unwrap_or_default();
            Err(Fail::Transport(format!("HTTP {code}: {}", crate::api::truncate(detail.trim(), 300))))
        }
        Err(e) => Err(Fail::Transport(e.to_string())),
    }
}

/// Wait for a worker thread's result, giving up on timeout or cancel.
fn wait_on<T>(rx: &Receiver<T>, timeout: Duration, cancel: Option<&AtomicBool>, what: &str) -> Result<T, Fail> {
    let deadline = Instant::now() + timeout;
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err(Fail::Interrupted);
        }
        let left = deadline.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return Err(Fail::Timeout(format!("timed out waiting for {what}")));
        }
        match rx.recv_timeout(left.min(Duration::from_millis(250))) {
            Ok(v) => return Ok(v),
            Err(mpsc::RecvTimeoutError::Timeout) => continue,
            Err(_) => return Err(Fail::Transport("the connection closed".into())),
        }
    }
}

struct HttpConn {
    agent: ureq::Agent,
    url: String,
    /// Static headers from the config (already env-expanded).
    headers: Vec<(String, String)>,
    /// OAuth access token, sent as a bearer unless a static header sets
    /// `Authorization` itself.
    token: Option<String>,
    session: Option<String>,
    /// The negotiated protocol version, sent on every request after initialize.
    version: Option<String>,
}

impl HttpConn {
    fn new(cfg: &McpServerConfig, token: Option<String>) -> HttpConn {
        HttpConn {
            agent: crate::api::agent_http(),
            url: cfg.url.clone(),
            headers: cfg.headers.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
            token,
            session: None,
            version: None,
        }
    }

    fn request_headers(&self) -> Vec<(String, String)> {
        let mut h = self.headers.clone();
        if let Some(t) = &self.token {
            if !h.iter().any(|(k, _)| k.eq_ignore_ascii_case("authorization")) {
                h.push(("Authorization".into(), format!("Bearer {t}")));
            }
        }
        if let Some(s) = &self.session {
            h.push(("Mcp-Session-Id".into(), s.clone()));
        }
        if let Some(v) = &self.version {
            h.push(("MCP-Protocol-Version".into(), v.clone()));
        }
        h
    }

    /// POST `msg` on a worker thread (so Esc and the timeout work) and return
    /// the response to `id`. Keeps the session id the server hands out.
    fn post(&mut self, msg: &Value, id: Option<i64>, timeout: Duration, cancel: Option<&AtomicBool>) -> Result<Value, Fail> {
        let (agent, url, headers, body) = (self.agent.clone(), self.url.clone(), self.request_headers(), msg.to_string());
        let had_session = self.session.is_some();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(http_post(&agent, &url, &headers, &body, id));
        });
        match wait_on(&rx, timeout, cancel, "the MCP server")? {
            Ok((sid, v)) => {
                if sid.is_some() {
                    self.session = sid;
                }
                Ok(v)
            }
            Err(Fail::Expired) if !had_session => Err(Fail::Transport("HTTP 404: no MCP endpoint at this URL".into())),
            Err(Fail::Expired) => {
                self.session = None;
                Err(Fail::Expired)
            }
            Err(e) => Err(e),
        }
    }

    /// End the session (best-effort, briefly: this runs at exit).
    fn close(&mut self) {
        if let Some(sid) = self.session.take() {
            let mut req = self.agent.delete(&self.url).timeout(Duration::from_secs(2)).set("Mcp-Session-Id", &sid);
            for (k, v) in self.request_headers() {
                req = req.set(&k, &v);
            }
            let _ = req.call();
        }
    }
}

// ---------------------------------------------------------------------------
// One connected server
// ---------------------------------------------------------------------------

enum Conn {
    Stdio(StdioConn),
    Http(HttpConn),
}

pub(super) struct Server {
    conn: Conn,
    next_id: i64,
    pub(super) has_tools: bool,
    pub(super) has_resources: bool,
    pub(super) has_prompts: bool,
}

impl Server {
    pub(super) fn connect(cfg: &McpServerConfig, token: Option<String>) -> Result<Server, Fail> {
        let conn = match transport_of(cfg).map_err(Fail::Transport)? {
            Transport::Stdio => Conn::Stdio(StdioConn::spawn(cfg)?),
            Transport::Http => Conn::Http(HttpConn::new(cfg, token)),
        };
        let mut s = Server { conn, next_id: 1, has_tools: false, has_resources: false, has_prompts: false };
        if let Err(e) = s.initialize() {
            s.close();
            return Err(e);
        }
        Ok(s)
    }

    pub(super) fn is_http(&self) -> bool {
        matches!(self.conn, Conn::Http(_))
    }

    fn send(&mut self, method: &str, params: Value, timeout: Duration, cancel: Option<&AtomicBool>) -> Result<Value, Fail> {
        let id = self.next_id;
        self.next_id += 1;
        let msg = json!({"jsonrpc": "2.0", "id": id, "method": method, "params": params});
        match &mut self.conn {
            Conn::Stdio(c) => {
                c.send(&msg)?;
                c.wait(id, method, timeout, cancel)
            }
            Conn::Http(c) => c.post(&msg, Some(id), timeout, cancel),
        }
    }

    /// A request, re-initializing once if the HTTP session expired under it.
    pub(super) fn request(&mut self, method: &str, params: Value, timeout: Duration, cancel: Option<&AtomicBool>) -> Result<Value, Fail> {
        match self.send(method, params.clone(), timeout, cancel) {
            Err(Fail::Expired) => {
                self.initialize()?;
                self.send(method, params, timeout, cancel)
            }
            r => r,
        }
    }

    fn notify(&mut self, method: &str, params: Value) {
        let msg = json!({"jsonrpc": "2.0", "method": method, "params": params});
        match &mut self.conn {
            Conn::Stdio(c) => {
                let _ = c.send(&msg);
            }
            Conn::Http(c) => {
                let _ = c.post(&msg, None, INIT_TIMEOUT, None);
            }
        }
    }

    /// The handshake: offer our protocol version, accept any we support, note
    /// what the server can do.
    fn initialize(&mut self) -> Result<(), Fail> {
        if let Conn::Http(c) = &mut self.conn {
            c.session = None;
            c.version = None;
        }
        let r = self.send(
            "initialize",
            json!({
                "protocolVersion": PROTOCOL_VERSION,
                "capabilities": {},
                "clientInfo": {"name": "haikucode", "version": env!("CARGO_PKG_VERSION")}
            }),
            INIT_TIMEOUT,
            None,
        )?;
        let version = r.get("protocolVersion").and_then(Value::as_str).unwrap_or_default();
        if !SUPPORTED.contains(&version) {
            return Err(Fail::Transport(format!("the server speaks MCP {version:?}, which haikucode doesn't support")));
        }
        if let Conn::Http(c) = &mut self.conn {
            c.version = Some(version.to_string());
        }
        let caps = r.get("capabilities");
        let has = |k: &str| caps.and_then(|c| c.get(k)).is_some();
        (self.has_tools, self.has_resources, self.has_prompts) = (has("tools"), has("resources"), has("prompts"));
        self.notify("notifications/initialized", json!({}));
        Ok(())
    }

    /// Every item of a paginated list (`tools/list` → `tools`, …).
    pub(super) fn list_all(&mut self, method: &str, key: &str) -> Result<Vec<Value>, Fail> {
        let mut out = Vec::new();
        let mut cursor: Option<String> = None;
        for _ in 0..MAX_PAGES {
            let params = match &cursor {
                Some(c) => json!({"cursor": c}),
                None => json!({}),
            };
            let page = self.request(method, params, INIT_TIMEOUT, None)?;
            if let Some(items) = page.get(key).and_then(Value::as_array) {
                out.extend(items.iter().cloned());
            }
            match page.get("nextCursor").and_then(Value::as_str) {
                Some(c) if !c.is_empty() => cursor = Some(c.to_string()),
                _ => break,
            }
        }
        Ok(out)
    }

    pub(super) fn set_token(&mut self, token: Option<String>) {
        if let Conn::Http(c) = &mut self.conn {
            c.token = token;
        }
    }

    pub(super) fn close(&mut self) {
        match &mut self.conn {
            Conn::Stdio(c) => c.close(),
            Conn::Http(c) => c.close(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sse_events_skip_comments_and_join_multiline_data() {
        let stream = ": keepalive\nevent: message\ndata: {\"a\":\ndata: 1}\n\nid: 7\ndata: second\r\n\r\ndata: tail";
        let events: Vec<String> = SseEvents::new(std::io::Cursor::new(stream), 1024).collect();
        assert_eq!(events, ["{\"a\":\n1}", "second", "tail"]);
    }

    /// Bytes that aren't UTF-8 no longer end the stream, and a reply past the
    /// cap is reported as too big rather than as a missing response.
    #[test]
    fn sse_survives_bad_bytes_and_caps_size() {
        let mut stream = b"data: \xff junk\n\n".to_vec();
        stream.extend_from_slice(b"data: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":2}\n\n");
        assert_eq!(read_response("text/event-stream", std::io::Cursor::new(stream), 1, 1024), Ok(json!(2)));
        let big = format!("data: {{\"jsonrpc\":\"2.0\",\"id\":1,\"result\":\"{}\"}}\n\n", "x".repeat(4000));
        let r = read_response("text/event-stream", std::io::Cursor::new(big.clone()), 1, 1024);
        assert!(matches!(&r, Err(Fail::Transport(m)) if m.contains("over")), "{r:?}");
        let json = big.trim_start_matches("data: ").trim_end().to_string();
        let r = read_response("application/json", std::io::Cursor::new(json), 1, 1024);
        assert!(matches!(&r, Err(Fail::Transport(m)) if m.contains("over")), "{r:?}");
    }

    #[test]
    fn responses_come_from_json_batches_and_event_streams() {
        let body = |s: &str| std::io::Cursor::new(s.to_string());
        let ok = r#"{"jsonrpc":"2.0","id":3,"result":{"x":1}}"#;
        assert_eq!(read_response("application/json", body(ok), 3, 1024), Ok(json!({"x": 1})));
        let batch = r#"[{"jsonrpc":"2.0","method":"notifications/message"},{"jsonrpc":"2.0","id":3,"result":7}]"#;
        assert_eq!(read_response("application/json", body(batch), 3, 1024), Ok(json!(7)));
        let err = r#"{"jsonrpc":"2.0","id":3,"error":{"code":-1,"message":"boom"}}"#;
        assert_eq!(read_response("application/json", body(err), 3, 1024), Err(Fail::Rpc("boom".into())));
        // A progress notification and a server request reusing our id come first.
        let sse = "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\",\"params\":{}}\n\n\
                   data: {\"jsonrpc\":\"2.0\",\"id\":3,\"method\":\"ping\"}\n\n\
                   data: {\"jsonrpc\":\"2.0\",\"id\":3,\"result\":\"done\"}\n\n";
        assert_eq!(read_response("text/event-stream", body(sse), 3, 1024), Ok(json!("done")));
        let cut = "data: {\"jsonrpc\":\"2.0\",\"method\":\"notifications/progress\"}\n\n";
        assert!(matches!(read_response("text/event-stream", body(cut), 3, 1024), Err(Fail::Transport(_))));
    }
}
