//! Context-window sizing, compaction and token estimation.

use super::{spend, TurnMark, UiEvent, Worker};
use crate::api::{self, Message};
use crate::config::Config;
use std::sync::atomic::Ordering;

impl Worker {
    /// What a detected window is keyed by.
    fn ctx_key(cfg: &Config) -> String {
        format!("{}\n{}\n{}", cfg.provider, cfg.base_url, cfg.model)
    }

    /// Set the context window for the current model. The built-in table is
    /// instant; a background call then refines it from the provider's
    /// `/models` metadata for providers that advertise one (see `ctx_limit`).
    /// A user-pinned window (per-model entry or `context_window`) is used as-is.
    pub(super) fn refresh_context_window(&mut self) {
        // Whatever was detected belonged to the previous provider/model.
        let gen = self.ctx_gen.fetch_add(1, Ordering::SeqCst) + 1;
        if let Ok(mut d) = self.ctx_detected.lock() {
            *d = None;
        }
        // The table's guess, or the user's pin (announced either way: the
        // previous model may have had another).
        let table = self.cfg.effective_context_window();
        let _ = self.ui.send(UiEvent::ContextLimit(table));
        if self.cfg.pinned_context_window().is_some() {
            return;
        }
        let ui = self.ui.clone();
        let cfg = self.cfg.clone();
        let detected = self.ctx_detected.clone();
        let current = self.ctx_gen.clone();
        std::thread::spawn(move || {
            let http = api::agent_http();
            if let Some(n) = api::context_window(&http, &cfg, &cfg.model) {
                // A switch since this lookup started: its answer is stale.
                if current.load(Ordering::SeqCst) != gen {
                    return;
                }
                if let Ok(mut d) = detected.lock() {
                    *d = Some((Self::ctx_key(&cfg), n));
                }
                if n != table {
                    let _ = ui.send(UiEvent::ContextLimit(n));
                }
            }
        });
    }

    /// A window already looked up for the current model (the one-shot does
    /// it before its first turn): use it, as a finished detection would.
    pub(super) fn seed_context_window(&mut self, n: u32) {
        self.ctx_gen.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut d) = self.ctx_detected.lock() {
            *d = Some((Self::ctx_key(&self.cfg), n));
        }
        let _ = self.ui.send(UiEvent::ContextLimit(self.ctx_limit()));
    }

    /// The context window auto-compaction sizes against: the user's pin,
    /// else what the provider advertised for this model, else the table
    /// (see `Config::effective_context_window_with`).
    pub(super) fn ctx_limit(&self) -> u32 {
        let detected = self
            .ctx_detected
            .lock()
            .ok()
            .and_then(|d| d.as_ref().filter(|(key, _)| *key == Self::ctx_key(&self.cfg)).map(|(_, n)| *n));
        self.cfg.effective_context_window_with(detected)
    }

    /// Auto-compact when the last prompt crossed the threshold (see
    /// `should_compact`). Does not save the session itself — the caller (User
    /// handler) saves after the turn, avoiding a double-write when compaction
    /// runs right before a new turn.
    pub(super) fn maybe_auto_compact(&mut self) {
        let limit = self.ctx_limit().max(1);
        if should_compact(self.last_prompt, limit) {
            let pct = (self.last_prompt as f64 / limit as f64 * 100.0).round() as u32;
            let _ = self
                .ui
                .send(UiEvent::Notice(format!("context {pct}% full — compacting automatically…")));
            self.compact(None);
        }
    }

    /// Replace older turns with a model-written summary. Keeps the system
    /// prefix (prompt, memory, project context) and the most recent user
    /// exchange verbatim; everything in between is summarized with a plain
    /// (tool-less) completion. Returns true when messages were compacted (the
    /// caller should save the session) and false when there was nothing to do.
    pub(super) fn compact(&mut self, focus: Option<&str>) -> bool {
        let n = self.messages.len();
        let Some(CompactPlan { tail_start, rendered }) =
            plan_compaction(&self.messages, self.system_len, self.ctx_limit())
        else {
            let _ = self.ui.send(UiEvent::Notice("nothing to compact yet.".into()));
            return false;
        };
        let _ = self.ui.send(UiEvent::Notice("compacting context…".into()));
        let req = vec![
            Message::system(
                "You compress coding-agent conversations. Write a dense summary that lets the \
                 agent continue seamlessly. Preserve: the user's goals and constraints, decisions \
                 made, files/paths touched and how, key file contents or APIs discovered, command \
                 results that matter, and any unresolved problems or next steps. Use terse \
                 bullet points. No preamble.",
            ),
            Message::user(match focus {
                Some(f) if !f.trim().is_empty() => format!(
                    "Summarize this conversation so far. Pay special attention to, and preserve in \
                     detail: {}\n\n{rendered}",
                    f.trim()
                ),
                _ => format!("Summarize this conversation so far:\n\n{rendered}"),
            }),
        ];
        let res = api::chat_plain(&self.http, &self.cfg, &req, &self.cancel);
        if let Ok((_, Some(u))) = &res {
            let _ = self.ui.send(spend(u));
        }
        match res.map(|(text, _)| text) {
            Ok(summary) if !summary.trim().is_empty() => {
                let (messages, turns) =
                    apply_summary(&self.messages, self.system_len, &self.turns, tail_start, &summary);
                self.messages = messages;
                self.turns = turns;
                // Rough size estimate so the UI's ctx bar drops right away.
                let est = estimate_tokens(&self.messages);
                self.last_prompt = est;
                let _ = self.ui.send(UiEvent::Context(est));
                let _ = self.ui.send(UiEvent::Notice(format!(
                    "context compacted: {n} → {} messages.",
                    self.messages.len()
                )));
                true
            }
            Ok(_) => {
                let _ = self.ui.send(UiEvent::Error("compaction failed: empty summary.".into()));
                false
            }
            Err(e) => {
                let _ = self.ui.send(UiEvent::Error(format!("compaction failed: {e}")));
                false
            }
        }
    }
}

/// Auto-compaction starts once a prompt fills this share of the context
/// window: late enough to keep detail, early enough that the next reply and
/// the tool results it triggers still fit.
const COMPACT_AT: f64 = 0.8;

/// Whether a prompt of `used` tokens is close enough to a `limit`-token
/// window to compact first. A zero limit (unknown) counts as one token, so it
/// always compacts rather than dividing by nothing.
pub(super) fn should_compact(used: u32, limit: u32) -> bool {
    used as f64 >= COMPACT_AT * limit.max(1) as f64
}

/// What a compaction will do, decided before anything is sent: messages
/// `system_len..tail_start` are summarized (`rendered` is the summarizer's
/// input) and `tail_start..` are kept verbatim.
#[derive(Debug)]
pub(super) struct CompactPlan {
    pub tail_start: usize,
    pub rendered: String,
}

/// Plan a compaction of `msgs` for a `limit`-token window, or None when
/// there is nothing worth summarizing yet.
pub(super) fn plan_compaction(msgs: &[Message], system_len: usize, limit: u32) -> Option<CompactPlan> {
    let n = msgs.len();
    if n <= system_len + 2 {
        return None;
    }
    // Keep the latest exchange (from the last user message on) verbatim —
    // unless it IS the whole conversation, then summarize everything.
    let mut tail_start = msgs[system_len..]
        .iter()
        .rposition(|m| m.role == "user")
        .map(|i| i + system_len)
        .filter(|&i| i > system_len)
        .unwrap_or(n);
    // When the latest exchange is itself what blew the window (one turn
    // with hundreds of tool calls), keeping it verbatim compacts nothing
    // and the next request still fails — summarize it too.
    let limit = limit.max(1) as usize;
    if tail_start < n && estimate_tokens(&msgs[tail_start..]) as usize > limit / 2 {
        tail_start = n;
    }
    let rendered = render_for_summary(&msgs[system_len..tail_start]);
    // The summary request must itself fit the model: ~4 chars per token,
    // leave room for the reply.
    let rendered = api::truncate(&rendered, (limit * 4).saturating_sub(8_000).max(20_000));
    if rendered.trim().is_empty() {
        return None;
    }
    Some(CompactPlan { tail_start, rendered })
}

/// The history after compaction: the system prefix, the summary as a user
/// message with the assistant's acknowledgement, then the kept tail — plus
/// the `/rewind` marks re-indexed to match.
pub(super) fn apply_summary(
    msgs: &[Message],
    system_len: usize,
    turns: &[TurnMark],
    tail_start: usize,
    summary: &str,
) -> (Vec<Message>, Vec<TurnMark>) {
    let mut new = msgs[..system_len].to_vec();
    new.push(Message::user(format!(
        "[Earlier conversation was compacted. Summary:]\n{}",
        summary.trim()
    )));
    new.push(Message {
        role: "assistant".into(),
        content: "Understood — continuing from that summary.".into(),
        images: Vec::new(),
        tool_calls: None,
        tool_call_id: None,
        native: None,
    });
    // Prompts inside the summary can't be rewound to any more; the kept tail
    // moves up behind the summary.
    let kept_from = new.len();
    let turns = turns
        .iter()
        .filter(|t| t.at >= tail_start)
        .map(|t| TurnMark { at: t.at - tail_start + kept_from, ..t.clone() })
        .collect();
    new.extend_from_slice(&msgs[tail_start..]);
    // A client-side summary rewrites the history that signed thinking was
    // bound to: replay the kept turns without it. (Plain chat reasoning
    // stays — DeepSeek wants it back.)
    for m in &mut new {
        if m.native.as_ref().is_some_and(api::native_is_history_bound) {
            m.native = None;
        }
    }
    (new, turns)
}

/// Render messages as role-tagged plain text for the summarizer. Tool results
/// are clipped hard — the summary only needs their gist, and this keeps the
/// compaction request itself small.
fn render_for_summary(messages: &[Message]) -> String {
    let mut out = String::new();
    for m in messages {
        match m.role.as_str() {
            "tool" => {
                out.push_str(&format!("[tool result] {}\n", api::truncate(&m.content, 500)));
            }
            role => {
                if !m.content.trim().is_empty() {
                    out.push_str(&format!("[{role}] {}\n", api::truncate(&m.content, 4000)));
                }
                // Preserve image context: note how many images were attached so the
                // summarizer knows visual context existed (even if it can't see them).
                if !m.images.is_empty() {
                    let count = m.images.len();
                    out.push_str(&format!(
                        "[{} image{} attached: {}]\n",
                        count,
                        if count > 1 { "s" } else { "" },
                        m.images.iter().map(|i| {
                            i.rsplit('/').next().unwrap_or(i).to_string()
                        }).collect::<Vec<_>>().join(", ")
                    ));
                }
                if let Some(calls) = &m.tool_calls {
                    for c in calls {
                        out.push_str(&format!(
                            "[tool call] {}({})\n",
                            c.function.name,
                            api::truncate(&c.function.arguments, 300)
                        ));
                    }
                }
            }
        }
    }
    // Belt and braces: the request must fit in the context window itself.
    api::truncate(&out, 300_000)
}

/// Crude size estimate (~4 chars/token, ~1000 tokens per image) for the
/// post-compaction context bar.
pub(super) fn estimate_tokens(messages: &[Message]) -> u32 {
    let chars: usize = messages
        .iter()
        .map(|m| {
            m.content.len()
                + m.images.len() * 4000
                + m.tool_calls
                    .as_ref()
                    .map(|cs| cs.iter().map(|c| c.function.arguments.len() + 20).sum())
                    .unwrap_or(0)
        })
        .sum();
    (chars / 4) as u32
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assistant(text: &str) -> Message {
        Message { role: "assistant".into(), ..Message::user(text) }
    }

    fn mark(at: usize, prompt: &str) -> TurnMark {
        TurnMark { at, head: None, prompt: prompt.into() }
    }

    #[test]
    fn the_threshold_is_eighty_percent_of_the_window() {
        assert!(!should_compact(79, 100));
        assert!(should_compact(80, 100));
        assert!(should_compact(81, 100));
        assert!(!should_compact(0, 128_000));
        // An unknown (zero) window counts as one token: anything compacts.
        assert!(should_compact(1, 0));
        assert!(!should_compact(0, 0));
    }

    #[test]
    fn nothing_to_compact_in_a_short_conversation() {
        let short = [Message::system("s"), Message::user("hi"), assistant("hello")];
        assert!(plan_compaction(&short, 1, 100_000).is_none());
    }

    #[test]
    fn the_latest_exchange_is_kept_verbatim() {
        let msgs = [
            Message::system("s"),
            Message::user("first"),
            assistant("one"),
            Message::user("second"),
            assistant("two"),
        ];
        let plan = plan_compaction(&msgs, 1, 100_000).unwrap();
        assert_eq!(plan.tail_start, 3);
        assert!(plan.rendered.contains("[user] first") && plan.rendered.contains("[assistant] one"));
        assert!(!plan.rendered.contains("second"), "the kept tail is not summarized");
    }

    #[test]
    fn a_single_exchange_is_summarized_whole() {
        // The only user message is the first one: nothing earlier to drop, so
        // the summary covers everything.
        let msgs = [Message::system("s"), Message::user("only"), assistant("a"), assistant("b")];
        assert_eq!(plan_compaction(&msgs, 1, 100_000).unwrap().tail_start, msgs.len());
    }

    #[test]
    fn a_huge_latest_turn_is_summarized_too() {
        let big = "x".repeat(400_000); // ~100k tokens
        let msgs = vec![
            Message::system("s"),
            Message::user("earlier"),
            assistant("ok"),
            Message::user("read everything"),
            Message::tool("c1".into(), big),
        ];
        // Half of a 100k window is 50k tokens: the tail alone is over it.
        assert_eq!(plan_compaction(&msgs, 1, 100_000).unwrap().tail_start, msgs.len());
        // A roomy window keeps it.
        assert_eq!(plan_compaction(&msgs, 1, 1_000_000).unwrap().tail_start, 3);
    }

    #[test]
    fn rewind_marks_still_point_at_their_prompts_after_compaction() {
        let msgs = vec![
            Message::system("s"),
            Message::user("p1"),
            assistant("a1"),
            Message::user("p2"),
            assistant("a2"),
            Message::user("p3"),
            assistant("a3"),
        ];
        let turns = [mark(1, "p1"), mark(3, "p2"), mark(5, "p3")];
        let (new, kept) = apply_summary(&msgs, 1, &turns, 5, "  the gist  ");
        assert_eq!(new.len(), 5);
        assert_eq!(new[1].content, "[Earlier conversation was compacted. Summary:]\nthe gist");
        assert_eq!(new[2].role, "assistant");
        // Prompts inside the summary are gone; the kept one moved up.
        assert_eq!(kept.len(), 1);
        assert_eq!(kept[0].prompt, "p3");
        assert_eq!(new[kept[0].at].content, "p3");
    }

    #[test]
    fn signed_thinking_is_dropped_and_chat_reasoning_kept() {
        let mut signed = assistant("a");
        signed.native = Some(serde_json::json!({"api": "messages", "parts": []}));
        let mut chat = assistant("b");
        chat.native = Some(serde_json::json!({"api": "chat", "reasoning": "r"}));
        let msgs = vec![Message::system("s"), Message::user("p1"), assistant("x"), Message::user("p2"), signed, chat];
        let (new, _) = apply_summary(&msgs, 1, &[], 3, "sum");
        assert!(new[4].native.is_none(), "signed thinking was bound to the old history");
        assert!(new[5].native.is_some(), "DeepSeek wants its reasoning back");
    }
}
