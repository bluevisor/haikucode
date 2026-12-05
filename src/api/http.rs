//! HTTP helpers and retries: the agent, auth headers, typed error statuses,
//! backoff, the text-only-model and no-tools-model fallbacks, and the retrying
//! chat calls.

use super::stream::{chat_stream, OutputLoop};
use super::{truncate, Message, Streamed, Usage};
use crate::config::{ApiKind, Config};
use anyhow::{anyhow, Result};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

/// An HTTP error status from the provider, kept typed (not just a message)
/// so the retry loop can tell a rate limit from a request that can't succeed.
#[derive(Debug)]
pub struct HttpStatus {
    pub code: u16,
    /// Seconds from a `Retry-After` header, when the server sent one.
    pub retry_after: Option<u64>,
    pub detail: String,
}

impl std::fmt::Display for HttpStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "HTTP {}: {}", self.code, self.detail)
    }
}

impl std::error::Error for HttpStatus {}

/// How long to wait before retrying after `err` on attempt `attempt` (1-based),
/// or None when a retry can't help: any 4xx but timeout/conflict/rate-limit
/// would fail the same way again. Exponential backoff (1s, 2s, 4s…, capped at
/// 32s) plus up to half again of `jitter`; a server's `Retry-After` wins,
/// capped at a minute.
fn retry_delay(err: &anyhow::Error, attempt: u32, jitter: u64) -> Option<Duration> {
    if err.downcast_ref::<OutputLoop>().is_some() {
        return None;
    }
    if let Some(s) = err.downcast_ref::<HttpStatus>() {
        if !matches!(s.code, 408 | 409 | 425 | 429 | 500..=599) {
            return None;
        }
        if let Some(secs) = s.retry_after {
            return Some(Duration::from_secs(secs.min(60)));
        }
    }
    let base = Duration::from_millis(1000u64 << attempt.saturating_sub(1).min(5));
    Some(base + Duration::from_millis(jitter % (base.as_millis() as u64 / 2 + 1)))
}

/// Jitter for `retry_delay`. No RNG crate on purpose (binary size): the
/// clock's sub-second nanos are plenty to keep several clients from retrying
/// in lockstep.
fn clock_jitter() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.subsec_nanos() as u64)
        .unwrap_or(0)
}

/// A part of the request a model refused outright. A static list can't know
/// every gateway model (Vercel routes to hundreds; Gemini serves preview
/// models with function calling or system prompts switched off), so the
/// provider's own 4xx is the source of truth.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Refusal {
    Images,
    Tools,
    System,
}

impl Refusal {
    /// What the user is told as the request goes out again without it.
    fn note(self, model: &str) -> String {
        match self {
            Refusal::Images => format!("{model} doesn't take images — resending without them"),
            Refusal::Tools => format!(
                "{model} can't call tools — continuing as plain chat: it can't run commands or read and edit files (/model to switch)"
            ),
            Refusal::System => {
                format!("{model} takes no system prompt — resending with the instructions in the first message")
            }
        }
    }
}

/// What each model has refused this run, keyed by `model_key`. Passed to the
/// pure decisions below so tests run on their own map; the app keeps one
/// process-wide map in `LEARNED`.
#[derive(Default)]
struct Learned(Vec<(String, Refusal)>);

impl Learned {
    const fn new() -> Self {
        Learned(Vec::new())
    }

    fn has(&self, key: &str, r: Refusal) -> bool {
        self.0.iter().any(|(k, x)| k == key && *x == r)
    }

    fn learn(&mut self, key: &str, r: Refusal) {
        if !self.has(key, r) {
            self.0.push((key.to_string(), r));
        }
    }
}

static LEARNED: std::sync::Mutex<Learned> = std::sync::Mutex::new(Learned::new());

/// Read the process-wide refusals. A poisoned lock still holds a valid list
/// (nothing panics mid-push), so it is used rather than forgotten.
fn with_learned<T>(f: impl FnOnce(&mut Learned) -> T) -> T {
    f(&mut LEARNED.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
}

/// What refusals are keyed by: the same model name can mean different
/// models (and capabilities) at different providers.
fn model_key(cfg: &Config) -> String {
    format!("{}/{}", cfg.provider, cfg.model)
}

/// What the active model takes this run: its static caps (`Config::caps`)
/// with what it has refused folded in. Every request decides from this once,
/// in `prepare`, so the payload and the retry policy can't disagree.
#[derive(Clone, Copy, Debug, PartialEq)]
struct Effective {
    images: bool,
    tools: bool,
    system: bool,
}

fn effective(cfg: &Config, learned: &Learned) -> Effective {
    let key = model_key(cfg);
    Effective {
        images: cfg.caps().images && !learned.has(&key, Refusal::Images),
        tools: !learned.has(&key, Refusal::Tools),
        system: !learned.has(&key, Refusal::System),
    }
}

/// Can the active model see images? False for the models a provider row
/// knows are text-only and for any model that has rejected an image this run.
pub fn takes_images(cfg: &Config) -> bool {
    with_learned(|l| effective(cfg, l).images)
}

/// A 4xx that blames the images in the request (e.g. Vercel's "This API
/// supports text input only. This conversation contains an image.").
fn rejects_images(err: &anyhow::Error) -> bool {
    let Some(s) = err.downcast_ref::<HttpStatus>() else { return false };
    let d = s.detail.to_ascii_lowercase();
    matches!(s.code, 400 | 415 | 422)
        && ["image", "vision", "multimodal", "text input only"].iter().any(|w| d.contains(w))
}

/// A 4xx saying the model can't call tools at all (Gemini's "Function calling
/// is not enabled for models/…", Ollama's "… does not support tools",
/// OpenRouter's 404 "No endpoints found that support tool use"). Phrases, not
/// the bare word "tool": a bad tool schema is a real error, not this.
fn rejects_tools(err: &anyhow::Error) -> bool {
    let Some(s) = err.downcast_ref::<HttpStatus>() else { return false };
    let d = s.detail.to_ascii_lowercase();
    matches!(s.code, 400 | 404 | 422)
        && [
            "function calling is not enabled",
            "function calling is not supported",
            "does not support function calling",
            "does not support tool",
            "tool calling is not supported",
            "tools are not supported",
            "support tool use",
        ]
        .iter()
        .any(|w| d.contains(w))
}

/// A 4xx saying the model takes no system (or "developer") message (Gemini:
/// "Developer instruction is not enabled for models/…").
fn rejects_system(err: &anyhow::Error) -> bool {
    let Some(s) = err.downcast_ref::<HttpStatus>() else { return false };
    let d = s.detail.to_ascii_lowercase();
    matches!(s.code, 400 | 422)
        && [
            "developer instruction is not enabled",
            "system instruction is not enabled",
            "developer instruction is not supported",
            "system instruction is not supported",
            "does not support system",
            "does not support developer",
            "system role is not supported",
            "system messages are not supported",
        ]
        .iter()
        .any(|w| d.contains(w))
}

/// What the model is told when it has no tools, so it says it can't act
/// instead of inventing the output of tools its system prompt describes.
const NO_TOOLS_NOTE: &str = "\n\nTools are unavailable with this model: you cannot run commands, read or edit files, or call any tool in this session. Never pretend to; say what you can't do and answer from the conversation alone.";

/// `messages` for a model without tools: the note above appended to the system
/// prompt (not a new message: every protocol already carries that one).
fn without_tools(messages: &[Message]) -> Vec<Message> {
    let mut out = messages.to_vec();
    match out.iter_mut().find(|m| m.role == "system") {
        Some(m) => m.content.push_str(NO_TOOLS_NOTE),
        None => out.insert(0, Message::system(NO_TOOLS_NOTE.trim_start())),
    }
    out
}

/// `messages` for a model without a system role: every system message's text
/// moves to the front of the first user message, marked off as instructions.
fn without_system(messages: &[Message]) -> Vec<Message> {
    let (system, mut rest): (Vec<Message>, Vec<Message>) = messages.iter().cloned().partition(|m| m.role == "system");
    let text = system.iter().map(|m| m.content.as_str()).collect::<Vec<_>>().join("\n\n");
    if text.is_empty() {
        return rest;
    }
    let head = format!("<instructions>\n{text}\n</instructions>");
    match rest.iter_mut().find(|m| m.role == "user") {
        Some(m) => m.content = format!("{head}\n\n{}", m.content),
        None => rest.insert(0, Message::user(head)),
    }
    rest
}

/// What one attempt's request actually carries, after reshaping: only what
/// was sent can be refused, so a part dropped once can't be dropped again.
#[derive(Clone, Copy, Debug, PartialEq)]
struct ReqShape {
    images: bool,
    system: bool,
    tools: bool,
}

/// One attempt's request for the active model: `messages` reshaped for what
/// it can't take (None when it takes them as they are), and the shape of
/// what goes out. `with_tools` says whether the caller offers tools. The
/// only place images are dropped: every protocol sends what this returns.
fn prepare(learned: &Learned, cfg: &Config, messages: &[Message], with_tools: bool) -> (Option<Vec<Message>>, ReqShape) {
    let caps = effective(cfg, learned);
    let no_tools = with_tools && !caps.tools;
    let no_system = !caps.system;
    // Drop the payload, not just the multimodal form: serializing a message
    // as-is would ship the base64 blobs in an `images` field.
    let no_images = !caps.images && messages.iter().any(|m| !m.images.is_empty());
    let reshaped = (no_tools || no_system || no_images).then(|| {
        let mut out = if no_tools { without_tools(messages) } else { messages.to_vec() };
        if no_system {
            out = without_system(&out);
        }
        if no_images {
            out.iter_mut().for_each(|m| m.images.clear());
        }
        out
    });
    let sent = reshaped.as_deref().unwrap_or(messages);
    let shape = ReqShape {
        images: sent.iter().any(|m| !m.images.is_empty()),
        system: sent.iter().any(|m| m.role == "system"),
        tools: with_tools && !no_tools,
    };
    (reshaped, shape)
}

/// A caller's attempt budget: `tries` attempts in all (a reshaped resend
/// spends one too), and the first `retries` of them may back off and retry a
/// transient error.
#[derive(Clone, Copy, Debug)]
struct Budget {
    tries: u32,
    retries: u32,
}

/// The agent loop: three transient retries.
const RESILIENT: Budget = Budget { tries: 4, retries: 3 };
/// Internal calls (compaction, suggestions): one transient retry, plus one
/// more try for the resend after a model's first refusal.
const PLAIN: Budget = Budget { tries: 3, retries: 1 };

/// What to do after attempt `attempt` failed with `err`.
#[derive(Debug, PartialEq)]
enum Step {
    /// The model refused this part of the request: learn that and resend
    /// at once without it.
    Reshape(Refusal),
    /// A transient failure: wait this long, then try again.
    Backoff(Duration),
    /// Give up and return `err`.
    Fail,
}

/// The retry policy, pure: refusals first (images, then tools, then the
/// system prompt — only what `shape` says was sent), then a transient
/// backoff within the budget, else fail. The last attempt always fails, so
/// the caller returns the real error rather than announcing a resend that
/// never goes out.
fn next_step(err: &anyhow::Error, attempt: u32, budget: Budget, shape: ReqShape, jitter: u64) -> Step {
    if attempt >= budget.tries {
        return Step::Fail;
    }
    let refused = [
        (shape.images && rejects_images(err), Refusal::Images),
        (shape.tools && rejects_tools(err), Refusal::Tools),
        (shape.system && rejects_system(err), Refusal::System),
    ];
    if let Some((_, r)) = refused.into_iter().find(|(hit, _)| *hit) {
        return Step::Reshape(r);
    }
    match retry_delay(err, attempt, jitter) {
        Some(wait) if attempt <= budget.retries => Step::Backoff(wait),
        _ => Step::Fail,
    }
}

/// Sleep for `d`, waking early on cancel. Returns false when cancelled.
fn sleep_unless_cancelled(d: Duration, cancel: &AtomicBool) -> bool {
    let deadline = std::time::Instant::now() + d;
    while std::time::Instant::now() < deadline {
        if cancel.load(Ordering::Relaxed) {
            return false;
        }
        std::thread::sleep(Duration::from_millis(100));
    }
    !cancel.load(Ordering::Relaxed)
}

pub fn agent_http() -> ureq::Agent {
    // A write deadline too: a big request body (a long conversation, an
    // image) to a server that stopped reading would otherwise block forever.
    ureq::AgentBuilder::new()
        .timeout_connect(std::time::Duration::from_secs(20))
        .timeout_read(std::time::Duration::from_secs(60))
        .timeout_write(std::time::Duration::from_secs(60))
        .user_agent("haikucode/0.1")
        .build()
}

/// `req` with the provider's credentials: Anthropic takes `x-api-key` plus a
/// version header, everyone else a Bearer token.
pub(crate) fn authed(req: ureq::Request, cfg: &Config) -> ureq::Request {
    if cfg.chatgpt_sub() {
        // A ChatGPT sign-in: the Codex backend wants the account it bills.
        let account = cfg.oauth_token().map(|t| t.account_id.as_str()).unwrap_or("");
        let req = req
            .set("Authorization", &format!("Bearer {}", cfg.bearer()))
            .set("OpenAI-Beta", "responses=experimental")
            .set("originator", "codex_cli_rs");
        return if account.is_empty() { req } else { req.set("chatgpt-account-id", account) };
    }
    if cfg.auth() == crate::config::AuthMethod::None && cfg.api_key.is_empty() {
        return req; // a keyless server: no empty "Bearer " header
    }
    match cfg.api_kind() {
        ApiKind::Messages => req.set("x-api-key", cfg.bearer()).set("anthropic-version", "2023-06-01"),
        _ => req.set("Authorization", &format!("Bearer {}", cfg.bearer())),
    }
}

/// POST a JSON body; an error status becomes a typed `HttpStatus` (so the
/// retry loop can tell a rate limit from a bad request).
pub(crate) fn post_json(http: &ureq::Agent, cfg: &Config, url: &str, body: &serde_json::Value) -> Result<ureq::Response> {
    match authed(http.post(url), cfg).set("Content-Type", "application/json").send_string(&body.to_string()) {
        Ok(r) => Ok(r),
        Err(ureq::Error::Status(code, r)) => {
            let retry_after = r.header("retry-after").and_then(|v| v.trim().parse::<u64>().ok());
            let detail = truncate(&r.into_string().unwrap_or_default(), 800);
            Err(HttpStatus { code, retry_after, detail }.into())
        }
        Err(e) => Err(anyhow!("network error: {e}")),
    }
}

/// chat_stream with retry: a dropped SSE chunk can corrupt streamed tool-call
/// JSON, so we re-request a clean response. What to do after a failure is
/// `next_step`'s call (with the `RESILIENT` budget); this loop only applies it.
#[allow(clippy::too_many_arguments)]
pub fn chat_resilient(
    http: &ureq::Agent,
    cfg: &Config,
    messages: &[Message],
    tools: &serde_json::Value,
    cancel: &AtomicBool,
    mut on_content: impl FnMut(&str),
    mut on_reasoning: impl FnMut(&str),
    mut on_retry: impl FnMut(&str),
) -> Result<Streamed> {
    let budget = RESILIENT;
    let mut last: Option<Streamed> = None;
    for attempt in 1..=budget.tries {
        if cancel.load(Ordering::Relaxed) {
            break;
        }
        let (reshaped, shape) = with_learned(|l| prepare(l, cfg, messages, true));
        let sent = reshaped.as_deref().unwrap_or(messages);
        let tools = shape.tools.then_some(tools);
        match chat_stream(http, cfg, sent, tools, cancel, &mut on_content, &mut on_reasoning) {
            Err(e) => match next_step(&e, attempt, budget, shape, clock_jitter()) {
                Step::Reshape(r) => {
                    with_learned(|l| l.learn(&model_key(cfg), r));
                    on_retry(&r.note(&cfg.model));
                }
                Step::Backoff(wait) => {
                    on_retry(&format!(
                        "{e} — retry {attempt}/{} in {:.1}s",
                        budget.retries,
                        wait.as_secs_f32()
                    ));
                    if !sleep_unless_cancelled(wait, cancel) {
                        break;
                    }
                }
                Step::Fail => return Err(e),
            },
            Ok((content, calls, usage, native)) => {
                let ok = calls.iter().all(|c| c.args_ok());
                if calls.is_empty() || ok {
                    return Ok((content, calls, usage, native));
                }
                last = Some((content, calls, usage, native));
                if attempt < budget.tries {
                    on_retry(&format!("malformed tool args — retry {attempt}/{}", budget.tries - 1));
                }
            }
        }
    }
    last.ok_or_else(|| anyhow!("no response"))
}

/// A plain (no tools) completion, under the same `next_step` policy with the
/// smaller `PLAIN` budget. Used for internal calls like summarizing the
/// conversation during compaction. Returns the token usage too, so these
/// background calls still count toward cost.
pub fn chat_plain(
    http: &ureq::Agent,
    cfg: &Config,
    messages: &[Message],
    cancel: &AtomicBool,
) -> Result<(String, Option<Usage>)> {
    let budget = PLAIN;
    for attempt in 1..=budget.tries {
        if cancel.load(Ordering::Relaxed) {
            return Err(anyhow!("cancelled"));
        }
        let (reshaped, shape) = with_learned(|l| prepare(l, cfg, messages, false));
        let sent = reshaped.as_deref().unwrap_or(messages);
        match chat_stream(http, cfg, sent, None, cancel, |_| {}, |_| {}) {
            Ok((content, _, usage, _)) => {
                if cancel.load(Ordering::Relaxed) {
                    return Err(anyhow!("cancelled"));
                }
                return Ok((content, usage));
            }
            Err(e) => match next_step(&e, attempt, budget, shape, clock_jitter()) {
                Step::Reshape(r) => with_learned(|l| l.learn(&model_key(cfg), r)),
                Step::Backoff(wait) => {
                    if !sleep_unless_cancelled(wait, cancel) {
                        return Err(anyhow!("cancelled"));
                    }
                }
                Step::Fail => return Err(e),
            },
        }
    }
    Err(anyhow!("no response"))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn err(code: u16, detail: &str) -> anyhow::Error {
        anyhow::Error::from(HttpStatus { code, retry_after: None, detail: detail.into() })
    }

    const ALL: ReqShape = ReqShape { images: true, system: true, tools: true };
    const VERCEL: &str = r#"{"error":{"message":"This API supports text input only. This conversation contains an image."}}"#;
    const GEMINI_TOOLS: &str = r#"[{"error":{"code":400,"message":"Function calling is not enabled for models/antigravity-preview-test","status":"INVALID_ARGUMENT"}}]"#;
    const GEMINI_SYSTEM: &str = r#"[{"error":{"code":400,"message":"Developer instruction is not enabled for models/antigravity-nosystem-test","status":"INVALID_ARGUMENT"}}]"#;

    /// A model its provider row knows is text-only never gets images, with
    /// nothing learned: the payload, the shape and `takes_images` agree.
    #[test]
    fn a_known_text_only_model_is_sent_no_images() {
        let learned = Learned::default();
        let with_img = [Message::system("sys"), Message::user_with_images("look", vec!["data:image/png;base64,AAAA".into()])];
        for (provider, model) in [("deepseek", "deepseek-v4-pro"), ("zai", "glm-5.2")] {
            let cfg = Config { provider: provider.into(), model: model.into(), ..Config::default() };
            let (sent, shape) = prepare(&learned, &cfg, &with_img, true);
            let sent = sent.expect("reshaped");
            assert!(!shape.images && sent.iter().all(|m| m.images.is_empty()), "{model}");
            assert_eq!(sent[1].content, "look", "the text stays");
            let wire = super::super::payload::messages_payload(&sent, model);
            assert!(wire[1].get("images").is_none() && wire[1]["content"] == "look", "{model}: {}", wire[1]);
            assert!(!effective(&cfg, &learned).images);
        }
        let flash = Config::default();
        let (sent, shape) = prepare(&learned, &flash, &with_img, true);
        assert!(sent.is_none() && shape.images, "DeepSeek Flash sees images as they are");
    }

    #[test]
    fn a_text_only_rejection_drops_the_images_once() {
        let cfg = Config { provider: "vercel".into(), model: "reflection/beam-free".into(), ..Config::default() };
        let with_img = [Message::user_with_images("look", vec!["data:image/png;base64,AAAA".into()])];
        let mut learned = Learned::default();
        let (_, shape) = prepare(&learned, &cfg, &with_img, true);
        assert!(shape.images);
        // Unrelated 400s and image-free requests aren't an image refusal.
        assert_eq!(next_step(&err(400, "bad tool schema"), 1, RESILIENT, shape, 0), Step::Fail);
        let (_, text_only) = prepare(&learned, &cfg, &[Message::user("hi")], true);
        assert_eq!(next_step(&err(400, VERCEL), 1, RESILIENT, text_only, 0), Step::Fail);
        assert!(matches!(next_step(&err(500, VERCEL), 1, RESILIENT, shape, 0), Step::Backoff(_)));
        assert_eq!(next_step(&err(400, VERCEL), 1, RESILIENT, shape, 0), Step::Reshape(Refusal::Images));
        // Only once per model: once learned, the images aren't sent, so a
        // second rejection is a real failure, not another resend.
        learned.learn(&model_key(&cfg), Refusal::Images);
        let (_, shape) = prepare(&learned, &cfg, &with_img, true);
        assert!(!shape.images);
        let (sent, _) = prepare(&learned, &cfg, &with_img, true);
        assert!(sent.unwrap().iter().all(|m| m.images.is_empty()), "the request itself carries none");
        assert!(!effective(&cfg, &learned).images);
        assert_eq!(next_step(&err(400, VERCEL), 2, RESILIENT, shape, 0), Step::Fail);
        let other = Config { model: "anthropic/claude-sonnet-5.5".into(), ..cfg.clone() };
        assert!(prepare(&learned, &other, &with_img, true).1.images, "other models keep images");
        assert!(Refusal::Images.note(&cfg.model).contains("reflection/beam-free"));
    }

    #[test]
    fn a_no_tools_rejection_drops_the_schema_and_tells_the_model() {
        let cfg = Config { provider: "gemini".into(), model: "antigravity-preview-test".into(), ..Config::default() };
        let convo = [Message::system("You are Haiku Code."), Message::user("do a self check")];
        let mut learned = Learned::default();
        let (reshaped, shape) = prepare(&learned, &cfg, &convo, true);
        assert!(reshaped.is_none() && shape.tools, "untouched until the model refuses");
        // A broken schema or a server error is not "this model has no tools".
        assert_eq!(next_step(&err(400, "tools[3].function.parameters: unsupported keyword"), 1, RESILIENT, shape, 0), Step::Fail);
        assert!(matches!(next_step(&err(500, GEMINI_TOOLS), 1, RESILIENT, shape, 0), Step::Backoff(_)));
        assert_eq!(next_step(&err(400, GEMINI_TOOLS), 1, RESILIENT, shape, 0), Step::Reshape(Refusal::Tools));
        let note = Refusal::Tools.note(&cfg.model);
        assert!(note.contains("antigravity-preview-test") && note.contains("/model"));
        learned.learn(&model_key(&cfg), Refusal::Tools);
        let (reshaped, shape) = prepare(&learned, &cfg, &convo, true);
        assert!(!shape.tools, "the schema isn't sent again");
        assert_eq!(next_step(&err(400, GEMINI_TOOLS), 2, RESILIENT, shape, 0), Step::Fail, "only once");
        // The model is told, in the system prompt it already gets.
        let sent = reshaped.unwrap();
        assert_eq!(sent.len(), 2);
        assert!(sent[0].content.starts_with("You are Haiku Code.") && sent[0].content.contains("Tools are unavailable"));
        assert_eq!(without_tools(&[Message::user("hi")])[0].role, "system");
        // A tool-less caller never sends a schema, so never learns this.
        assert!(!prepare(&Learned::default(), &cfg, &convo, false).1.tools);
        let other = Config { model: "gemini-3-pro".into(), ..cfg.clone() };
        assert!(prepare(&learned, &other, &convo, true).1.tools, "other models keep tools");
        for detail in [
            "registry.ollama.ai/library/gemma3:4b does not support tools",
            "No endpoints found that support tool use.",
            "This model does not support function calling",
        ] {
            assert!(rejects_tools(&err(if detail.starts_with("No") { 404 } else { 400 }, detail)), "{detail}");
        }
    }

    #[test]
    fn a_system_prompt_rejection_folds_the_instructions_into_the_first_message() {
        let cfg = Config { provider: "gemini".into(), model: "antigravity-nosystem-test".into(), ..Config::default() };
        let convo = [Message::system("You are Haiku Code."), Message::user("hi"), Message::user("again")];
        let mut learned = Learned::default();
        let (_, shape) = prepare(&learned, &cfg, &convo, true);
        assert_eq!(next_step(&err(400, "bad tool schema"), 1, RESILIENT, shape, 0), Step::Fail);
        let (_, no_system) = prepare(&learned, &cfg, &convo[1..], true);
        assert_eq!(next_step(&err(400, GEMINI_SYSTEM), 1, RESILIENT, no_system, 0), Step::Fail, "no system message to drop");
        assert_eq!(next_step(&err(400, GEMINI_SYSTEM), 1, RESILIENT, shape, 0), Step::Reshape(Refusal::System));
        learned.learn(&model_key(&cfg), Refusal::System);
        let (reshaped, shape) = prepare(&learned, &cfg, &convo, true);
        assert_eq!(next_step(&err(400, GEMINI_SYSTEM), 2, RESILIENT, shape, 0), Step::Fail, "only once");
        let sent = reshaped.unwrap();
        assert!(sent.iter().all(|m| m.role != "system"));
        assert_eq!(sent[0].content, "<instructions>\nYou are Haiku Code.\n</instructions>\n\nhi");
        assert_eq!(sent[1].content, "again");
        // Internal no-tools calls (compaction) are reshaped the same way.
        assert_eq!(prepare(&learned, &cfg, &convo, false).0.unwrap().len(), 2);
        assert_eq!(without_system(&[Message::system("s")])[0].role, "user");
    }

    #[test]
    fn refusals_are_dropped_images_then_tools_then_system() {
        let cfg = Config { provider: "gateway".into(), model: "refuses-everything".into(), ..Config::default() };
        let convo = [Message::system("s"), Message::user_with_images("look", vec!["data:image/png;base64,AAAA".into()])];
        // One error that blames all three: each resend drops the next part.
        let all = err(400, "text input only; does not support tools; system instruction is not enabled");
        let mut learned = Learned::default();
        let mut order = Vec::new();
        for attempt in 1..RESILIENT.tries {
            let (_, shape) = prepare(&learned, &cfg, &convo, true);
            let Step::Reshape(r) = next_step(&all, attempt, RESILIENT, shape, 0) else { break };
            learned.learn(&model_key(&cfg), r);
            order.push(r);
        }
        assert_eq!(order, [Refusal::Images, Refusal::Tools, Refusal::System]);
        let (_, shape) = prepare(&learned, &cfg, &convo, true);
        assert_eq!(shape, ReqShape { images: false, system: false, tools: false });
    }

    #[test]
    fn each_caller_keeps_its_try_budget() {
        let busy = err(503, "");
        // The agent loop backs off on attempts 1-3 and gives up on the 4th.
        for attempt in 1..=3 {
            assert!(matches!(next_step(&busy, attempt, RESILIENT, ALL, 0), Step::Backoff(_)), "attempt {attempt}");
        }
        assert_eq!(next_step(&busy, 4, RESILIENT, ALL, 0), Step::Fail);
        // Internal calls retry a transient error once; the spare try is for a
        // refusal's resend.
        assert!(matches!(next_step(&busy, 1, PLAIN, ALL, 0), Step::Backoff(_)));
        assert_eq!(next_step(&busy, 2, PLAIN, ALL, 0), Step::Fail);
        assert_eq!(next_step(&err(400, GEMINI_SYSTEM), 2, PLAIN, ALL, 0), Step::Reshape(Refusal::System));
        // The last attempt fails with the real error instead of announcing a
        // resend that never goes out.
        assert_eq!(next_step(&err(400, GEMINI_SYSTEM), 3, PLAIN, ALL, 0), Step::Fail);
        assert_eq!(next_step(&err(400, VERCEL), 4, RESILIENT, ALL, 0), Step::Fail);
    }

    #[test]
    fn backoff_is_deterministic_given_the_jitter() {
        let status = |code, retry_after| anyhow::Error::from(HttpStatus { code, retry_after, detail: String::new() });
        let ms = Duration::from_millis;
        // Doubling from 1s, capped at 32s.
        assert_eq!(retry_delay(&status(429, None), 1, 0), Some(ms(1000)));
        assert_eq!(retry_delay(&status(503, None), 2, 0), Some(ms(2000)));
        assert_eq!(retry_delay(&status(503, None), 3, 0), Some(ms(4000)));
        assert_eq!(retry_delay(&status(503, None), 9, 0), Some(ms(32_000)));
        // Jitter adds up to half the base again.
        assert_eq!(retry_delay(&status(429, None), 1, 500), Some(ms(1500)));
        assert_eq!(retry_delay(&status(429, None), 1, 501), Some(ms(1000)));
        assert_eq!(retry_delay(&status(429, None), 2, 250), Some(ms(2250)));
        assert_eq!(next_step(&status(429, None), 1, RESILIENT, ALL, 7), Step::Backoff(ms(1007)));
    }

    #[test]
    fn retries_only_what_a_retry_can_fix() {
        let status = |code, retry_after| anyhow::Error::from(HttpStatus { code, retry_after, detail: String::new() });
        // A bad request, bad key or missing model fails the same way again.
        for code in [400, 401, 403, 404, 413, 422] {
            assert!(retry_delay(&status(code, None), 1, 0).is_none(), "HTTP {code} must not retry");
        }
        // The server's Retry-After wins, capped at a minute.
        assert_eq!(retry_delay(&status(429, Some(7)), 1, 999), Some(Duration::from_secs(7)));
        assert_eq!(retry_delay(&status(503, Some(3600)), 1, 0), Some(Duration::from_secs(60)));
        // Network failures are transient; a sampling loop is not.
        assert!(retry_delay(&anyhow!("network error: connection reset"), 1, 0).is_some());
        assert!(retry_delay(&OutputLoop.into(), 1, 0).is_none());
    }
}
