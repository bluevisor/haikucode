//! What every built-in tool is, in one table: its effect on the world, what a
//! permission rule's pattern matches, and whether it may run in parallel, be
//! repeated, or be offered to a sub-agent. The permission decision is one pure
//! function over that table (`gate`), so plan mode, approvals and rules can't
//! drift apart across the agent's per-tool code — each tool's arm keeps only
//! its own preview and prompt text.

use crate::policy::Decision;

/// A tool's effect, which decides whether it asks first and whether plan
/// mode lets it run.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Effect {
    /// Reads only: never asks, runs in plan mode.
    ReadOnly,
    /// Changes the user's files or runs arbitrary commands: asks first (unless
    /// an allow rule or YOLO says yes), refused in plan mode.
    Mutating,
    /// Changes only what the agent itself owns — its memory file, the
    /// background jobs it started. Never asks (nothing of the user's is at
    /// stake), but plan mode promises no changes at all, so it's refused there.
    AgentState,
    /// Waits for the user (ask_user): nothing to approve, not for sub-agents.
    Interactive,
    /// Spawns a sub-agent, whose own calls are gated one by one.
    SubAgent,
}

/// What a permission rule's pattern is matched against for a call.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    /// Tool-level rules only.
    None,
    /// A shell command, matched segment by segment with prefix rules.
    Command(&'static str),
    /// A file path (the first of these keys the call has), matched as a glob
    /// against every spelling of the path.
    Path(&'static [&'static str]),
    /// multi_edit: every path its edits touch.
    EditPaths,
    /// Anything else (a URL, a query): a plain wildcard match.
    Text(&'static str),
}

pub struct ToolSpec {
    pub name: &'static str,
    /// Other names a permission rule may use (Claude Code's `Bash`, `Edit`…),
    /// lowercase.
    pub aliases: &'static [&'static str],
    pub effect: Effect,
    pub target: Target,
    /// Reads nothing of the worker's state, so several calls from one
    /// response can run side by side.
    pub parallel: bool,
    /// Exempt from the repeat guard: the same call can legitimately return
    /// something new (polling a job, asking the user again).
    pub repeat_exempt: bool,
    /// The argument shown next to the tool name in the transcript.
    pub summary: &'static [&'static str],
}

impl ToolSpec {
    /// A sub-agent works on its own: it can't ask the user, and spawning
    /// another sub-agent would recurse.
    pub fn for_subagent(&self) -> bool {
        !matches!(self.effect, Effect::Interactive | Effect::SubAgent)
    }

    /// Path rules glob against every spelling of the path.
    pub fn path_tool(&self) -> bool {
        matches!(self.target, Target::Path(_) | Target::EditPaths)
    }
}

const PATH: &[&str] = &["path"];
/// edit_file and multi_edit also take Claude Code's spelling.
pub const EDIT_PATH: &[&str] = &["path", "file_path"];

const fn row(name: &'static str, effect: Effect, target: Target) -> ToolSpec {
    ToolSpec { name, aliases: &[], effect, target, parallel: false, repeat_exempt: false, summary: &[] }
}

pub static TOOLS: &[ToolSpec] = &[
    ToolSpec { aliases: &["shell", "sh"], summary: &["command"], ..row("bash", Effect::Mutating, Target::Command("command")) },
    ToolSpec { repeat_exempt: true, ..row("bash_output", Effect::ReadOnly, Target::None) },
    row("bash_kill", Effect::AgentState, Target::None),
    ToolSpec { aliases: &["read"], parallel: true, summary: PATH, ..row("read_file", Effect::ReadOnly, Target::Path(PATH)) },
    ToolSpec { aliases: &["write"], summary: PATH, ..row("write_file", Effect::Mutating, Target::Path(PATH)) },
    ToolSpec { aliases: &["edit"], summary: EDIT_PATH, ..row("edit_file", Effect::Mutating, Target::Path(EDIT_PATH)) },
    ToolSpec { aliases: &["multiedit"], summary: EDIT_PATH, ..row("multi_edit", Effect::Mutating, Target::EditPaths) },
    ToolSpec { aliases: &["list", "ls"], parallel: true, summary: PATH, ..row("list_files", Effect::ReadOnly, Target::Path(PATH)) },
    ToolSpec { parallel: true, summary: &["path", "pattern"], ..row("grep", Effect::ReadOnly, Target::Path(PATH)) },
    ToolSpec { parallel: true, summary: &["pattern"], ..row("glob", Effect::ReadOnly, Target::Path(&["pattern"])) },
    // Writes memory.md, which every later session reads: a change plan mode
    // must not make.
    ToolSpec { summary: &["note"], ..row("remember", Effect::AgentState, Target::None) },
    ToolSpec { parallel: true, summary: &["query"], ..row("recall", Effect::ReadOnly, Target::None) },
    ToolSpec { aliases: &["webfetch"], parallel: true, summary: &["url"], ..row("web_fetch", Effect::ReadOnly, Target::Text("url")) },
    ToolSpec { aliases: &["websearch"], parallel: true, summary: &["query"], ..row("web_search", Effect::ReadOnly, Target::Text("query")) },
    // Queues the image on the worker, so not parallel.
    ToolSpec { summary: PATH, ..row("view_image", Effect::ReadOnly, Target::Path(PATH)) },
    row("todo", Effect::ReadOnly, Target::None),
    ToolSpec { repeat_exempt: true, summary: &["question"], ..row("ask_user", Effect::Interactive, Target::None) },
    ToolSpec { aliases: &["agent"], summary: &["description"], ..row("task", Effect::SubAgent, Target::None) },
    // Only advertised when skills are installed.
    ToolSpec { parallel: true, summary: &["name"], ..row("skill", Effect::ReadOnly, Target::Text("name")) },
];

/// The row for a built-in tool; None for MCP and unknown tools.
pub fn find(name: &str) -> Option<&'static ToolSpec> {
    TOOLS.iter().find(|t| t.name == name)
}

/// The built-in name a rule's tool spelling stands for (`Bash` → `bash`,
/// `Edit` → `edit_file`), or None when it names no built-in.
pub fn canonical(name: &str) -> Option<&'static str> {
    let lower = name.to_ascii_lowercase();
    TOOLS.iter().find(|t| t.name == lower || t.aliases.contains(&lower.as_str())).map(|t| t.name)
}

/// Keys tried, in order, for the transcript summary of an MCP or unknown tool.
pub const GENERIC_SUMMARY: &[&str] =
    &["command", "path", "pattern", "note", "query", "url", "question", "description", "name"];

/// Whether a tool result counts as a success in the transcript. One rule for
/// every caller: an `ERROR` or a refusal (`DENIED`) is a failure.
pub fn succeeded(result: &str) -> bool {
    !result.starts_with("ERROR") && !result.starts_with("DENIED")
}

/// The permission mode, as the agent stores it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    Ask,
    Yolo,
    Plan,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Refusal {
    /// A deny rule matched; the rule is named so the model can see why.
    Rule(String),
    /// Plan mode promises no changes. `mcp` picks the explanation: an MCP
    /// tool may or may not change anything, we can't tell.
    PlanMode { mcp: bool },
}

impl Refusal {
    /// The result the model gets instead of the tool's output.
    pub fn message(&self) -> String {
        match self {
            Refusal::Rule(rule) => format!("DENIED by permission rule `{rule}` (see /permissions). Do not retry this call."),
            Refusal::PlanMode { mcp: false } => "[plan mode] Not executed. haikucode is in read-only plan mode — \
                 describe the change you'd make; the user will switch off plan mode to apply it."
                .into(),
            Refusal::PlanMode { mcp: true } => {
                "[plan mode] Not executed. haikucode is in read-only plan mode — MCP tools may have side effects.".into()
            }
        }
    }
}

/// What to do with a call before running it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gate {
    /// Go ahead without asking.
    Run,
    /// Show the preview and ask the user first.
    Ask,
    /// Don't run it; return the refusal as the result.
    Refuse(Refusal),
}

/// The run/ask/refuse decision for one call. `effect` is the built-in tool's;
/// for an MCP tool pass `mcp_read_only = Some(..)` (the effect is then taken
/// from the server's read-only hint). Deny rules win over everything, YOLO
/// included; plan mode refuses anything that changes state; an allow rule or
/// YOLO stands in for the user's "yes".
pub fn gate(mode: Mode, effect: Effect, mcp_read_only: Option<bool>, decision: &Decision) -> Gate {
    if let Decision::Deny(rule) = decision {
        return Gate::Refuse(Refusal::Rule(rule.clone()));
    }
    let effect = match mcp_read_only {
        Some(true) => Effect::ReadOnly,
        Some(false) => Effect::Mutating,
        None => effect,
    };
    let changes = matches!(effect, Effect::Mutating | Effect::AgentState);
    if mode == Mode::Plan && changes {
        return Gate::Refuse(Refusal::PlanMode { mcp: mcp_read_only.is_some() });
    }
    if effect != Effect::Mutating || matches!(decision, Decision::Allow(_)) || mode == Mode::Yolo {
        Gate::Run
    } else {
        Gate::Ask
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn every_mode() -> [Mode; 3] {
        [Mode::Ask, Mode::Yolo, Mode::Plan]
    }

    #[test]
    fn gate_table() {
        let allow = Decision::Allow("bash(ls:*)".into());
        let deny = Decision::Deny("bash(rm *)".into());
        for t in TOOLS {
            for mode in every_mode() {
                // Deny always wins, in every mode, for every tool.
                assert_eq!(gate(mode, t.effect, None, &deny), Gate::Refuse(Refusal::Rule("bash(rm *)".into())), "{}", t.name);
                let g = gate(mode, t.effect, None, &Decision::Ask);
                match (mode, t.effect) {
                    // Plan mode refuses everything that changes state…
                    (Mode::Plan, Effect::Mutating | Effect::AgentState) => {
                        assert_eq!(g, Gate::Refuse(Refusal::PlanMode { mcp: false }), "{}", t.name);
                        // …and an allow rule doesn't override it.
                        assert_eq!(gate(mode, t.effect, None, &allow), g, "{}", t.name);
                    }
                    // Only mutating tools ask, and only in ask mode.
                    (Mode::Ask, Effect::Mutating) => {
                        assert_eq!(g, Gate::Ask, "{}", t.name);
                        assert_eq!(gate(mode, t.effect, None, &allow), Gate::Run, "allow rule skips the prompt: {}", t.name);
                    }
                    _ => assert_eq!(g, Gate::Run, "{} in {mode:?}", t.name),
                }
            }
        }
    }

    #[test]
    fn plan_mode_refuses_every_tool_that_changes_state() {
        let refused: Vec<&str> = TOOLS
            .iter()
            .filter(|t| matches!(gate(Mode::Plan, t.effect, None, &Decision::Ask), Gate::Refuse(_)))
            .map(|t| t.name)
            .collect();
        // remember writes memory.md and used to slip through plan mode.
        assert_eq!(refused, ["bash", "bash_kill", "write_file", "edit_file", "multi_edit", "remember"]);
    }

    #[test]
    fn mcp_tools_follow_their_read_only_hint() {
        for mode in every_mode() {
            assert_eq!(gate(mode, Effect::Mutating, Some(true), &Decision::Ask), Gate::Run, "{mode:?}");
        }
        assert_eq!(gate(Mode::Ask, Effect::Mutating, Some(false), &Decision::Ask), Gate::Ask);
        assert_eq!(gate(Mode::Yolo, Effect::Mutating, Some(false), &Decision::Ask), Gate::Run);
        assert_eq!(gate(Mode::Plan, Effect::Mutating, Some(false), &Decision::Ask), Gate::Refuse(Refusal::PlanMode { mcp: true }));
        assert!(Refusal::PlanMode { mcp: true }.message().contains("MCP tools may have side effects"));
    }

    #[test]
    fn every_advertised_tool_has_a_row_and_every_row_is_advertised() {
        let spec = crate::api::tools_spec_with(&[]);
        let advertised: Vec<&str> = spec
            .as_array()
            .unwrap()
            .iter()
            .map(|t| t["function"]["name"].as_str().unwrap())
            .collect();
        for name in &advertised {
            assert!(find(name).is_some(), "{name} is advertised but has no row in TOOLS");
        }
        for t in TOOLS {
            // skill is added only when skills are installed (tools_spec_with).
            assert!(t.name == "skill" || advertised.contains(&t.name), "{} has a row but isn't advertised", t.name);
        }
    }

    #[test]
    fn aliases_and_derived_facts() {
        assert_eq!(canonical("Bash"), Some("bash"));
        assert_eq!(canonical("Edit"), Some("edit_file"));
        assert_eq!(canonical("MultiEdit"), Some("multi_edit"));
        assert_eq!(canonical("LS"), Some("list_files"));
        assert_eq!(canonical("WebFetch"), Some("web_fetch"));
        assert_eq!(canonical("Agent"), Some("task"));
        assert_eq!(canonical("mcp__fs__read"), None);
        let sub: Vec<&str> = TOOLS.iter().filter(|t| !t.for_subagent()).map(|t| t.name).collect();
        assert_eq!(sub, ["ask_user", "task"]);
        let exempt: Vec<&str> = TOOLS.iter().filter(|t| t.repeat_exempt).map(|t| t.name).collect();
        assert_eq!(exempt, ["bash_output", "ask_user"]);
        // Anything parallel must be read-only: a batch never asks or refuses
        // on plan mode.
        for t in TOOLS.iter().filter(|t| t.parallel) {
            assert_eq!(t.effect, Effect::ReadOnly, "{}", t.name);
        }
    }

    #[test]
    fn success_is_judged_one_way() {
        assert!(succeeded("OK wrote a.rs"));
        assert!(succeeded("[exit 1]"));
        assert!(!succeeded("ERROR: nope"));
        assert!(!succeeded("DENIED by user."));
    }
}
