//! Streaming completions: SSE parsing, chat/completions deltas, usage and
//! sampling-loop detection.

use super::payload::{cache_key, chat_native, messages_payload, reasoning_fields};
use super::{post_json, takes_images, AccumCall, Message, Streamed, Usage};
use crate::config::{ApiKind, Config};
use anyhow::{anyhow, Result};
use serde::Deserialize;
use std::io::{BufRead, BufReader, Read};
use std::sync::atomic::{AtomicBool, Ordering};

/// The model's stream turned into the same block of text over and over (a
/// sampling loop): it would never end by itself, so the response is cut off.
#[derive(Debug)]
pub struct OutputLoop;

impl std::fmt::Display for OutputLoop {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "the model got stuck repeating itself, so haikucode stopped the response. Try again or \
             rephrase; a local reasoning model may need its reasoning switched off."
        )
    }
}

impl std::error::Error for OutputLoop {}

/// Whether `text` ends in one block repeated back to back: 8+ times, the block
/// 40+ bytes with 10+ distinct bytes (so a long `=====` rule or a run of
/// spaces isn't a loop).
fn is_looping(text: &[u8]) -> bool {
    const MIN_BLOCK: usize = 40;
    const MAX_BLOCK: usize = 1200;
    const REPEATS: usize = 8;
    let n = text.len();
    (MIN_BLOCK..=MAX_BLOCK.min(n / REPEATS)).any(|p| {
        let span = &text[n - p * REPEATS..];
        span[..span.len() - p] == span[p..] && {
            let mut seen = [false; 256];
            span[..p].iter().for_each(|&b| seen[b as usize] = true);
            seen.iter().filter(|&&s| s).count() >= 10
        }
    })
}

/// chat/completions usage: OpenAI reports cache hits in
/// `prompt_tokens_details.cached_tokens`, DeepSeek in `prompt_cache_hit_tokens`.
#[derive(Default, Deserialize)]
struct ChatUsage {
    #[serde(default)]
    prompt_tokens: u32,
    #[serde(default)]
    completion_tokens: Option<u32>,
    #[serde(default)]
    total_tokens: u32,
    #[serde(default)]
    prompt_tokens_details: Option<serde_json::Value>,
    #[serde(default)]
    prompt_cache_hit_tokens: Option<u32>,
}

impl ChatUsage {
    fn normalize(&self) -> Usage {
        let cached = self.prompt_cache_hit_tokens.unwrap_or_else(|| {
            self.prompt_tokens_details
                .as_ref()
                .and_then(|d| d.get("cached_tokens"))
                .and_then(|x| x.as_u64())
                .unwrap_or(0) as u32
        });
        Usage {
            prompt_tokens: self.prompt_tokens,
            completion_tokens: self
                .completion_tokens
                .unwrap_or(self.total_tokens.saturating_sub(self.prompt_tokens)),
            cached_tokens: cached.min(self.prompt_tokens),
            cache_write_tokens: 0,
        }
    }
}

#[derive(Deserialize)]
struct StreamChunk {
    #[serde(default)]
    choices: Vec<StreamChoice>,
    #[serde(default)]
    usage: Option<ChatUsage>,
}
#[derive(Deserialize)]
struct StreamChoice {
    #[serde(default)]
    delta: Delta,
    /// Set on a choice's last chunk ("stop", "tool_calls", "length"…).
    #[serde(default)]
    finish_reason: Option<String>,
}
#[derive(Default, Deserialize)]
struct Delta {
    content: Option<String>,
    reasoning_content: Option<String>,
    /// OpenRouter and Vercel's AI Gateway stream thinking under this name.
    reasoning: Option<String>,
    tool_calls: Option<Vec<DeltaToolCall>>,
}
#[derive(Deserialize)]
struct DeltaToolCall {
    #[serde(default)]
    index: u64,
    id: Option<String>,
    function: Option<DeltaFn>,
    extra_content: Option<serde_json::Value>,
}
#[derive(Deserialize)]
struct DeltaFn {
    name: Option<String>,
    arguments: Option<String>,
}

/// Sampling-loop detection over the last stretch of streamed text (reasoning
/// and reply), checked every 512 bytes.
#[derive(Default)]
pub(crate) struct LoopGuard {
    recent: Vec<u8>,
    unchecked: usize,
}

impl LoopGuard {
    /// Add streamed text; Err once the stream has turned into a loop.
    pub(crate) fn feed(&mut self, t: &str) -> Result<()> {
        self.recent.extend_from_slice(t.as_bytes());
        if self.recent.len() > 16_384 {
            self.recent.drain(..self.recent.len() - 12_288);
        }
        self.unchecked += t.len();
        if self.unchecked >= 512 {
            self.unchecked = 0;
            if is_looping(&self.recent) {
                return Err(OutputLoop.into());
            }
        }
        Ok(())
    }
}

/// The longest SSE line accepted. Real events stay far below it — the largest
/// are finished Responses items carrying a whole file body or encrypted
/// reasoning — while a server that never sends a newline would otherwise grow
/// one line until the process runs out of memory.
const MAX_SSE_LINE: usize = 16 << 20;

/// Feed each SSE `data:` payload of `resp` to `f` until it returns true, the
/// stream ends, or the turn is cancelled.
pub(crate) fn for_each_sse(
    resp: ureq::Response,
    cancel: &AtomicBool,
    f: impl FnMut(&str) -> Result<bool>,
) -> Result<()> {
    sse_lines(resp.into_reader(), MAX_SSE_LINE, cancel, f)
}

/// `for_each_sse` over any reader, with lines capped at `max_line` bytes. An
/// over-long line is a stream error (retried like a dropped connection).
fn sse_lines(
    reader: impl Read,
    max_line: usize,
    cancel: &AtomicBool,
    mut f: impl FnMut(&str) -> Result<bool>,
) -> Result<()> {
    let mut reader = BufReader::new(reader);
    let mut buf = Vec::new();
    loop {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        buf.clear();
        let n = (&mut reader)
            .take(max_line as u64 + 1)
            .read_until(b'\n', &mut buf)
            .map_err(|e| anyhow!("stream read error: {e}"))?;
        if n == 0 {
            break;
        }
        if buf.len() > max_line {
            return Err(anyhow!("stream read error: an event line over {max_line} bytes"));
        }
        let line = std::str::from_utf8(&buf).map_err(|e| anyhow!("stream read error: {e}"))?;
        let Some(data) = line.trim().strip_prefix("data:") else { continue };
        if f(data.trim())? {
            break;
        }
    }
    Ok(())
}

/// One streaming completion over the configured protocol. Calls
/// `on_content`/`on_reasoning` as deltas arrive. `tools` None omits the tool
/// schema (internal calls like context compaction).
pub(super) fn chat_stream(
    http: &ureq::Agent,
    cfg: &Config,
    messages: &[Message],
    tools: Option<&serde_json::Value>,
    cancel: &AtomicBool,
    on_content: impl FnMut(&str),
    on_reasoning: impl FnMut(&str),
) -> Result<Streamed> {
    let stripped: Vec<Message>;
    let messages = if !takes_images(cfg) && messages.iter().any(|m| !m.images.is_empty()) {
        stripped = messages.iter().cloned().map(|mut m| { m.images.clear(); m }).collect();
        &stripped[..]
    } else {
        messages
    };
    match cfg.api_kind() {
        ApiKind::Chat => chat_completions(http, cfg, messages, tools, cancel, on_content, on_reasoning),
        ApiKind::Messages => crate::native::anthropic_stream(http, cfg, messages, tools, cancel, on_content, on_reasoning),
        ApiKind::Responses => crate::native::responses_stream(http, cfg, messages, tools, cancel, on_content, on_reasoning),
    }
}

/// OpenAI chat/completions, streamed.
fn chat_completions(
    http: &ureq::Agent,
    cfg: &Config,
    messages: &[Message],
    tools: Option<&serde_json::Value>,
    cancel: &AtomicBool,
    mut on_content: impl FnMut(&str),
    mut on_reasoning: impl FnMut(&str),
) -> Result<Streamed> {
    let url = format!("{}/chat/completions", cfg.endpoint_base().trim_end_matches('/'));
    let body = chat_body(cfg, messages, tools);
    let resp = post_json(http, cfg, &url, &body)?;
    let mut acc = ChatAcc::default();
    for_each_sse(resp, cancel, |data| acc.on_data(data, &mut on_content, &mut on_reasoning))?;
    // Like the native parsers: a stream cut off mid-reply (no `[DONE]` and no
    // finish_reason) is an error the retry loop re-requests, not a reply.
    if !acc.complete() && !cancel.load(Ordering::Relaxed) {
        return Err(anyhow!("network error: the response stream ended before it completed"));
    }
    Ok(acc.finish(cfg))
}

/// The chat/completions request body, with the provider's quirks from its
/// spec row: default temperature, reasoning dialect, prompt cache key.
fn chat_body(cfg: &Config, messages: &[Message], tools: Option<&serde_json::Value>) -> serde_json::Value {
    let mut body = serde_json::json!({
        "model": cfg.model,
        "messages": messages_payload(messages, cfg.supports_images(), &cfg.model),
        "stream": true,
        "stream_options": {"include_usage": true},
    });
    if let Some(t) = cfg.temperature() {
        body["temperature"] = serde_json::json!(t);
    }
    if let Some(t) = tools {
        body["tools"] = t.clone();
        body["tool_choice"] = serde_json::json!("auto");
    }
    for (k, v) in reasoning_fields(cfg) {
        body[k] = v;
    }
    if crate::config::spec(&cfg.provider).cache_key {
        body["prompt_cache_key"] = serde_json::json!(cache_key(messages));
    }
    body
}

/// Folds a chat/completions chunk stream into the reply, its tool calls and
/// usage.
#[derive(Default)]
struct ChatAcc {
    content: String,
    reasoning: String,
    calls: crate::native::ByIndex<AccumCall>,
    usage: Option<Usage>,
    guard: LoopGuard,
    /// `[DONE]` arrived.
    done: bool,
    /// A choice reported its finish_reason. Usage still follows it (with
    /// `include_usage`), so this doesn't end the stream; it does mark the
    /// reply whole for a server that never sends `[DONE]`.
    finished: bool,
}

impl ChatAcc {
    /// Apply one SSE payload. Ok(true) at `[DONE]`.
    fn on_data(&mut self, data: &str, on_content: &mut dyn FnMut(&str), on_reasoning: &mut dyn FnMut(&str)) -> Result<bool> {
        if data == "[DONE]" {
            self.done = true;
            return Ok(true);
        }
        let Ok(chunk) = serde_json::from_str::<StreamChunk>(data) else { return Ok(false) };
        if let Some(u) = chunk.usage {
            self.usage = Some(u.normalize());
        }
        let Some(choice) = chunk.choices.into_iter().next() else { return Ok(false) };
        if choice.finish_reason.as_deref().is_some_and(|r| !r.is_empty()) {
            self.finished = true;
        }
        let delta = choice.delta;
        if let Some(r) = delta.reasoning_content.or(delta.reasoning).filter(|r| !r.is_empty()) {
            on_reasoning(&r);
            self.guard.feed(&r)?;
            self.reasoning.push_str(&r);
        }
        if let Some(c) = delta.content.filter(|c| !c.is_empty()) {
            on_content(&c);
            self.content.push_str(&c);
            self.guard.feed(&c)?;
        }
        for tc in delta.tool_calls.unwrap_or_default() {
            let slot = self.calls.at(tc.index);
            if let Some(id) = tc.id.filter(|id| !id.is_empty()) {
                slot.id = id;
            }
            if tc.extra_content.is_some() {
                slot.extra = tc.extra_content;
            }
            if let Some(f) = tc.function {
                if let Some(n) = f.name.filter(|n| !n.is_empty()) {
                    slot.name = n;
                }
                if let Some(a) = f.arguments {
                    slot.args.push_str(&a);
                }
            }
        }
        Ok(false)
    }

    /// Whether the stream ended the way a whole reply does.
    fn complete(&self) -> bool {
        self.done || self.finished
    }

    fn finish(self, cfg: &Config) -> Streamed {
        let calls: Vec<AccumCall> = self.calls.into_sorted().into_iter().filter(|c| !c.name.is_empty()).collect();
        let signed = calls.iter().any(|c| c.extra.is_some());
        (self.content, calls, self.usage, chat_native(cfg, self.reasoning, signed))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn feed(acc: &mut ChatAcc, payloads: &[&str]) -> String {
        let mut text = String::new();
        for p in payloads {
            if acc.on_data(p, &mut |t| text.push_str(t), &mut |_| {}).unwrap() {
                break;
            }
        }
        text
    }

    #[test]
    fn a_huge_tool_call_index_is_stored_by_key() {
        // A Vec resized to this index would abort the process.
        let mut acc = ChatAcc::default();
        feed(
            &mut acc,
            &[
                r#"{"choices":[{"delta":{"tool_calls":[{"index":4000000000,"id":"call_b","function":{"name":"read_file","arguments":"{}"}}]}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"id":"call_a","function":{"name":"bash","arguments":"{\"cmd\":"}}]}}]}"#,
                r#"{"choices":[{"delta":{"tool_calls":[{"index":0,"function":{"arguments":"\"ls\"}"}}]}}]}"#,
                r#"{"choices":[{"delta":{},"finish_reason":"tool_calls"}]}"#,
                "[DONE]",
            ],
        );
        let (_, calls, _, _) = acc.finish(&Config::default());
        let got: Vec<(&str, &str)> = calls.iter().map(|c| (c.id.as_str(), c.args.as_str())).collect();
        assert_eq!(got, [("call_a", r#"{"cmd":"ls"}"#), ("call_b", "{}")], "index order, gaps dropped");
    }

    #[test]
    fn a_stream_without_done_or_finish_reason_is_incomplete() {
        let mut cut = ChatAcc::default();
        assert_eq!(feed(&mut cut, &[r#"{"choices":[{"delta":{"content":"Half a"}}]}"#]), "Half a");
        assert!(!cut.complete(), "cut off mid-reply");
        // [DONE] ends it, even when no finish_reason came.
        let mut done = ChatAcc::default();
        feed(&mut done, &[r#"{"choices":[{"delta":{"content":"Hi"}}]}"#, "[DONE]"]);
        assert!(done.complete());
        // A server that never sends [DONE] still finishes with a finish_reason;
        // usage after it is still read. A null or empty one is not a finish.
        let mut no_done = ChatAcc::default();
        feed(
            &mut no_done,
            &[
                r#"{"choices":[{"delta":{"content":"Hi"},"finish_reason":null}]}"#,
                r#"{"choices":[{"delta":{},"finish_reason":""}]}"#,
            ],
        );
        assert!(!no_done.complete());
        feed(
            &mut no_done,
            &[
                r#"{"choices":[{"delta":{},"finish_reason":"stop"}]}"#,
                r#"{"choices":[],"usage":{"prompt_tokens":10,"completion_tokens":2,"total_tokens":12}}"#,
            ],
        );
        assert!(no_done.complete());
        assert_eq!(no_done.finish(&Config::default()).2.unwrap().prompt_tokens, 10);
    }

    #[test]
    fn sse_lines_reads_data_payloads_and_caps_line_length() {
        let cancel = AtomicBool::new(false);
        let stream = "event: x\ndata: one\r\n\n: comment\ndata:two\ndata: three";
        let mut got = Vec::new();
        sse_lines(stream.as_bytes(), 64, &cancel, |d| {
            got.push(d.to_string());
            Ok(false)
        })
        .unwrap();
        assert_eq!(got, ["one", "two", "three"]);
        // Stops when the callback says so.
        let mut n = 0;
        sse_lines(stream.as_bytes(), 64, &cancel, |_| {
            n += 1;
            Ok(true)
        })
        .unwrap();
        assert_eq!(n, 1);
        // A line longer than the cap is an error, not an ever-growing buffer.
        let long = format!("data: {}\ndata: after\n", "x".repeat(100));
        let err = sse_lines(long.as_bytes(), 64, &cancel, |_| Ok(false)).unwrap_err();
        assert!(err.to_string().contains("over 64 bytes"), "{err}");
        // Exactly at the cap (newline included) is fine.
        let edge = format!("data: {}\n", "y".repeat(57));
        assert_eq!(edge.len(), 64);
        assert!(sse_lines(edge.as_bytes(), 64, &cancel, |_| Ok(false)).is_ok());
        // A cancelled turn reads nothing.
        let cancelled = AtomicBool::new(true);
        sse_lines(stream.as_bytes(), 64, &cancelled, |_| panic!("read after cancel")).unwrap();
    }

    /// Each preset's chat/completions quirks, as its spec row declares them:
    /// only DeepSeek gets a default temperature, only OpenAI a cache key.
    #[test]
    fn chat_body_follows_each_providers_row() {
        let convo = [Message::system("sys"), Message::user("hi")];
        let body = |provider: &str| {
            let c = Config { provider: provider.into(), model: "m".into(), ..Config::default() };
            chat_body(&c, &convo, None)
        };
        for s in crate::config::SPECS.iter().map(|s| s.name).chain(["splash"]) {
            let b = body(s);
            assert_eq!(b.get("temperature").is_some(), s == "deepseek", "{s}: {b}");
            assert_eq!(b.get("prompt_cache_key").is_some(), s == "openai", "{s}: {b}");
            assert!(b.get("tools").is_none() && b.get("reasoning_effort").is_none(), "{s}: auto, no tools: {b}");
            assert_eq!(b["stream_options"]["include_usage"], true);
        }
        assert_eq!(body("deepseek")["temperature"], 0.2);
        // A configured temperature wins everywhere, DeepSeek included.
        let c = Config { temperature: Some(0.7), ..Config::default() };
        assert_eq!(chat_body(&c, &convo, None)["temperature"], 0.7);
        let tools = serde_json::json!([]);
        let c = Config { provider: "splash".into(), reasoning: "off".into(), ..Config::default() };
        let b = chat_body(&c, &convo, Some(&tools));
        assert_eq!(b["tool_choice"], "auto");
        assert_eq!(b["chat_template_kwargs"]["enable_thinking"], false);
    }

    #[test]
    fn chat_usage_reads_cache_hits_from_openai_and_deepseek() {
        let u = |v: serde_json::Value| serde_json::from_value::<ChatUsage>(v).unwrap().normalize();
        let openai = u(serde_json::json!({"prompt_tokens": 1000, "completion_tokens": 20, "total_tokens": 1020, "prompt_tokens_details": {"cached_tokens": 768}}));
        assert_eq!(openai, Usage { prompt_tokens: 1000, completion_tokens: 20, cached_tokens: 768, cache_write_tokens: 0 });
        let deepseek = u(serde_json::json!({"prompt_tokens": 500, "total_tokens": 530, "prompt_cache_hit_tokens": 448, "prompt_cache_miss_tokens": 52}));
        assert_eq!(deepseek, Usage { prompt_tokens: 500, completion_tokens: 30, cached_tokens: 448, cache_write_tokens: 0 });
    }

    #[test]
    fn a_paragraph_repeated_back_to_back_is_a_loop() {
        // The paragraph a local Qwen got stuck on (2026-10-06).
        let para = "The 3D Mandelbrot set is usually rendered by evaluating the DE in c-space: \
                    z = c; iterate z = z^2 + c. The classic 3D Mandelbrot shape (the \"Mandelbrot\" \
                    with the antenna) is obtained with c = (0,0,0.7885)? No, that's not right either.\n\n";
        let mut text = String::from("Let me think about the shader first.\n\n");
        for _ in 0..7 {
            text.push_str(para);
        }
        assert!(!is_looping(text.as_bytes()), "7 repeats is still under the bar");
        text.push_str(para);
        assert!(is_looping(text.as_bytes()), "8 repeats is a loop");
        // Mid-block: the tail still repeats, just phase-shifted.
        text.push_str(&para[..90]);
        assert!(is_looping(text.as_bytes()));
    }

    #[test]
    fn ordinary_output_is_not_a_loop() {
        let rule = "=".repeat(2000);
        assert!(!is_looping(rule.as_bytes()), "a long rule has too few distinct bytes");
        assert!(!is_looping(" ".repeat(5000).as_bytes()));
        let prose: String = (0..300).map(|i| format!("Step {i}: update the uniform and redraw. ")).collect();
        assert!(!is_looping(prose.as_bytes()), "similar lines that differ aren't a loop");
        assert!(!is_looping(b"short"));
    }
}
