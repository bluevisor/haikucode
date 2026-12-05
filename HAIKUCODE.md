# Haiku Code (haikucode)

A full-screen agentic coding CLI written in Rust, running **on Haiku** (the
BeOS-lineage OS; developed against Haiku R1~beta6 hrev60290 arm64 in a UTM VM)
and on macOS and Linux, where it replaces picoder.
It talks to any OpenAI-compatible chat API (default: DeepSeek) and drives a
Codex/Claude-Code-style tool loop with a ratatui terminal UI. It is a port of
picoder (the Raspberry Pi Zero W agent); the `picoder` git remote is upstream.

This is haikucode's own source. It builds natively on Haiku, macOS and Linux
with `cargo build --release` — see "Building" below.

## Layout

```
Cargo.toml            deps + release profile; Haiku-only crossterm use-dev-tty feature
haiku/package.sh      on Haiku: build + wrap dist/haikucode-<ver>-<rev>-<arch>.hpkg
haiku/mkicon.py       assets/icon.svg → haiku/haikucode.hvif (Haiku vector icon; package.sh
                      sets it as BEOS:ICON on the launcher and the binary)
haiku/hvifpng.cpp     on Haiku: renders an HVIF, or a file's BEOS:ICON, to a PNG the way
                      Tracker does — the check that the icon is valid
haiku/deploy.sh       on the Mac: sync source to $HAIKU_HOST, build + package there, activate
haiku/launcher.sh     "apps/Haiku Code": Deskbar entry that opens haikucode in Terminal
haiku/PackageInfo.in  .PackageInfo template (version/revision/arch filled in)
haiku/release.sh      publish v<version> with the three Haiku packages
.github/workflows/release.yml  on publish: attach macOS + Linux (musl) tarballs
install.sh            curl | sh installer for macOS/Linux (→ ~/.local/bin)
macos/dmg.sh          macOS disk images per arch: sign, volume icon, notarize, staple
assets/icon.svg       the app icon: a prompt chevron in Haiku's leaf colors and a
                      peach cursor on the dark desktop blue. assets/render.py renders
                      the PNGs and haikucode.icns from it (macos/dmg.sh gives a DMG
                      that as its volume icon); icon-mono.svg (-mono-64.png) is the
                      mark alone in one color, for tinting — Temino's pane banner
                      draws it
src/
  main.rs             CLI args, system prompt, first-run setup, dispatch to one-shot / TUI / subcommands
  startup.rs          session start/resume/fork, startup context (instruction files, git), banner
                      status lines, panic hook, run_tui, input history
  oneshot.rs          one-shot mode (+ --output, --json/--stream-json), piped stdin
  subcommands.rs      `haikucode sessions` and `haikucode model`
  config.rs           ~/config/settings/haikucode/config.json (incl. mcp_servers): Config and its types
  config/providers.rs one ProviderSpec row per provider (preset, prices, keys, sign-in, protocol,
                      reasoning dialect, cache key, images) + model_caps(): every model-name check
  config/paths.rs     config dir (+ picoder adoption), atomic_write (0600 temp), with_lock (the one
                      cross-process lockfile), settings layers, session paths
  config/disk.rs      load (lenient, + env overrides) / save (minimal on-disk JSON), persist helpers
  config/models.rs    per-model settings and prices, wire protocol, provider choices, context window
  config/credentials.rs  keys, sign-ins, endpoint: the credential a request carries
  config/patch.rs     ConfigPatch: every settings change, applied by the UI and the worker alike and
                      persisted under the lock; effects() says what each one triggers
  config/setup.rs     interactive first-run setup wizard
  config/tests_*.rs   config tests: disk round trips (tests_disk), providers/models/prices (tests_models)
  api.rs              OpenAI-compatible streaming SSE, tool schema, multimodal parts, retry, list_models
  api/http.rs         HTTP agent, auth headers, typed error status; next_step(): the one pure
                      retry/reshape policy (backoff, no-images/no-tools/no-system fallbacks)
  api/stream.rs       chat/completions SSE streaming and delta parsing, usage, sampling-loop guard
  api/payload.rs      request bodies: messages on the wire, replayed reasoning, reasoning fields
  api/tools_spec.rs   the tool schema advertised to the model (+ MCP tools, sub-agent subset)
  api/models.rs       /models listing and context window, account balance, exchange rates
  tools.rs            tool impls: path expansion + symlink guard; re-exports the submodules
  tools/spec.rs       one row per tool (effect, rule target, parallel, sub-agent) + gate(): the pure
                      run / ask / refuse decision for every call
  tools/shell.rs      bash (sandboxed sh -c) and background jobs: bash_output, bash_kill
  tools/files.rs      read_file, list_files, write_file, edit/multi_edit + their previews;
                      open_regular (no FIFOs/devices, size cap) and temp-and-rename writes
  tools/git.rs        auto-checkpoint commits, Cargo version bump, git context/status, rewind
  tools/search.rs     grep and glob, honoring .gitignore inside a repo
  tools/images.rs     view_image / @image: path detection, base64 data URIs
  tools/web.rs        web_fetch (HTML → text) and web_search (DuckDuckGo/SearXNG/Brave/Tavily/DeepSeek)
  tools/memory.rs     todo checklist, remember/recall memory notes
  agent.rs            worker thread: owns the conversation, runs the model/tool loop, sub-agents,
                      hooks + permission-rule enforcement, thrashing guard, `!cmd` shell runs
  agent/worker.rs     `spawn`: worker startup and the `WorkerCmd` dispatch loop, follow-up suggestions
  agent/turn.rs       one turn: the model/tool loop, Stop hooks, `!cmd` runs, /rewind
  agent/tool_calls.rs tool dispatch, parallel read-only batches, hooks, permission rules, approvals
  agent/compact.rs    compaction: should_compact / plan_compaction / apply_summary (pure), tokens
  agent/session.rs    session save/label, /resume /rename /fork /export /sessions, orphan repair
  agent/subagent.rs   sub-agents for the `task` tool
  agent/provider.rs   account balance refresh, subscription sign-in and token refresh
  policy.rs           permission rules: allow/deny patterns, bash segment splitting, rule persistence;
                      check() takes the cwd/home it matches against (no process state)
  trust.rs            repo settings that widen (hooks, allow, web_search*) wait for /trust, hash-pinned
  proc.rs             every short-lived subprocess: deadline, own process group, capped output
  hooks.rs            lifecycle hooks (PreToolUse/PostToolUse/UserPromptSubmit/Stop/SessionStart)
  commands.rs         custom slash commands from .haikucode/commands/*.md and skills/*/SKILL.md
  mcp.rs              MCP client: shared types (McpTool, ServerStatus, Fail), transport choice
  mcp/transport.rs    stdio + Streamable HTTP transports (JSON-RPC, SSE), one server's handshake
  mcp/config.rs       global + project .mcp.json servers, ${VAR} expansion, approvals store
  mcp/oauth.rs        MCP authorization: metadata discovery, auth plan, client registration
  mcp/client.rs       Mcp: every configured server, tools/resources/prompts calls, login
  mcp/render.rs       tool/prompt list parsing, name sanitizing, prompt args, result text
  money.rs            Currency/Balance: keeps the cost and balance readouts in the
                      right units (DeepSeek bills CNY accounts in CNY, prices are USD)
  ui.rs               ratatui full-screen TUI: App state, transcript pushes, event loop, terminal setup
  ui/events.rs        handle_event: applies the worker's UiEvents to the App
  ui/keys.rs          key_action(): the pure key → action map for every mode; the loop applies it
  ui/composer.rs      composer editing: paste, wrap layout, readline motions, history, completion
  ui/mouse.rs         mouse: wheel scroll, drag selection, copy, flash notes, transcript scrolling
  ui/commands.rs      parse_command() (pure) and the built-in slash commands, /diff, /undo, cost, /help
  ui/provider.rs      /provider wizard, sign-in picker, provider switching
  ui/settings.rs      /config panel, generic select picker, theme and status-line pickers
  ui/render.rs        frame layout, transcript/output rendering, display cache, banner
  ui/draw.rs          composer box, input line and the two status rows
  ui/tests/           UI unit tests: shared helpers in mod.rs, themed files beside it
  ui/markdown.rs      renders the model's Markdown: lists, quotes, code, tables, inline styles
  ui/activity.rs      the composer prompt's marker, following what the agent is doing
  diff.rs             unified diff for edit/write previews
  platform.rs         the OS table: tagline, shell rule, config dir, opener, sandbox, clipboard tools
  askpass.rs          sudo password support: askpass helper + in-TUI masked prompt
  sysinfo.rs          /proc & /sys probes: board model, WiFi SSID, IP, RAM, cores
```

## Architecture

A long-lived **worker thread** (`agent.rs`) owns the message history and runs the
blocking HTTP + tool loop. The **UI thread** (`ui.rs`) renders with ratatui and
sends user input / approvals over mpsc channels; the worker streams back tokens,
tool events, diffs, and approval requests. This keeps the UI responsive and lets
`Esc` interrupt a turn.

## Design patterns

Five patterns the bug history converged on — each one paid for in commits, and
each would have prevented its category's fixes at the root. Start new work here.

**A. Derive, don't sync (single source of truth).** Mirrored state drifts.
Pricing was a top-level `price_in/out` field every path had to re-sync
(provider switch, currency cycle, load, save) and each forgot once; ~34 commits
moved the source of truth into one place — `Config::price_list()` over
`prices[active]` + the built-in `PRICES` table (`e30fcf0`, `4adb358`, `3044a5f`,
with the legacy fold-in migration `f5bfe6d`). That left the old top-level
`price_*` fields as mirrors on `Config` and on the UI, re-copied by two
`sync_prices()` functions on load, provider switch and model switch; the
design-patterns refactor removed them, so every reader now derives from
`Config::effective_price_list()`, and each usage report is priced when it
arrives (no "bank the old price first" rule). The UI's copy of the settings
follows the same rule: every change is one `ConfigPatch` that the UI and the
worker both apply, instead of hand-set fields. Same root
for selection: `current_buffer_mut()` read the frame ratatui was about to swap,
so the copy sometimes read stale cells; `capture_frame()` (`a2e627e`) made the
copy derive from the frame actually drawn, and the composer shares the
renderer's wrap/scroll layout model instead of keeping a second one
(`a767caf`). Rule: if two places hold the same fact, one derives from the
other — a `sync_*()` call is the smell.

**B. Pure mappers: policy separate from effect.** The mouse work repeatedly
extracted testable pure functions before fixing anything: `on_mouse()` mapping
events to a `MouseAction` enum (`7e226a8`, with the loop delegating to it in
`176f0be`, arms tested in `26d8651`), `want_mouse_capture()` as one policy
function, `selected_text(buf, area, a, b)` as a pure cell→text mapping. Every
fix in the selection category (CJK doubling, border leak, stale buffer) landed
in a *mapping*, never in I/O — because mappings are pure and tested; the
end-to-end TestBackend test `710b1c7` then proves highlight and clipboard agree.
Rule: the event loop stays thin; every decision is a pure function with tests.

**C. Make the unknown explicit.** Implicit "blank/guess" states became typed
ones: `session_cost() -> Option<f64>` (`f3fbb7b`), `/cost` and the status
segment omit the cost when unknown (`ae5dbdf`, `e671c1b`), one-shot JSON says
`cost: null` (`2622f29`) instead of guessing a price for a custom server.
Transient UI state got explicit objects too — `current_activity` +
`awaiting_response` (`9c537c4`), `GenerationStats` (`9e3066d`). AUDIT.md's
critical tier is the same pattern: a discarded event, a poisoned worker state,
a per-process-randomized hash — all implicit, all bugs once made explicit.
Rule: `Option`/an enum member, never a magic empty value.

**D. Capabilities as one policy table, not if-scatter.** The clipboard copy
backend (pbcopy / Haiku `clipboard` / wl-copy / xclip / xsel, OSC 52 fallback)
is negotiated in one place (`43694dd`); mouse capture is one
`want_mouse_capture()` call. A table also makes a stale row visible: the Warp
bug was an exception *inside* that one function — skip capture on Warp, so
Warp's own click-drag selection kept working. Once the app managed its own
selection, the row had no reason left, and keeping it let Warp turn wheel
events into Up/Down keys that paged through input history (`9c537c4`). Rule:
per-platform behavior is a table consulted once, not branches sprinkled at
call sites — and each row says why it exists, so it can be dropped when the
reason goes.

**E. Validate and lock at the boundary.** Trust nothing crossing a boundary:
every subprocess and stream gets a deadline (AUDIT #5–#10: process-group kill,
`BufReader::take(1MB)`, SSE read timeout), writes check `symlink_metadata`
first (#23), text is NFC-normalized before matching (#21), concurrent instances
take a lockfile on `memory.md` (#20), and state files are written atomically
(`config::atomic_write`). Rule: the boundary is where deadlines, caps,
normalization and locks live — never inside.

Where each pattern lives now (the `dev/design-patterns` refactor): **A** —
`effective_price_list()`, `ConfigPatch` for every settings change, `TermCaps`
and `View` in place of UI flags; **B** — `key_action()`, `parse_command()`,
`tools::spec::gate()`, `api::http::next_step()`, `plan_compaction()`,
`ConfigPatch::effects()`; **C** — `PermMode`, `Reasoning`, `context_window:
Option<NonZeroU32>`, `max_tool_calls: Option`, `OAuthToken.expires_at: Option`,
`ConfigPatch::ClearKey`; **D** — `config::providers::ProviderSpec` +
`model_caps()`, `platform::caps()` + `clipboard_tools()`, `tools/spec.rs`;
**E** — `proc::run` (deadline, process group, capped output), `open_regular`,
temp-and-rename writes, `config::with_lock`, the 0600 `atomic_write`, capped
stream indexes and lines, `trust.rs`.

One more category in the history — clippy-style idiom cleanups (`3113583`,
`2fdb025`, `1b3da45`) — is the one a *tool* solves: `cargo clippy -D warnings`
is a hard CI gate on a pinned Rust (see CI below).

The commit ids above are Haiku Code's own per-edit checkpoints, kept on the
`ui-fixes-right-key` branch; `main` carries their squashed PRs.

## Features

- Tools: bash (timeout, or `background` jobs + bash_output/bash_kill),
  read/write/edit/list, multi_edit (batch edits across files), grep (regex),
  glob, web_fetch (URL → readable text), web_search (DuckDuckGo, or SearXNG / Brave / Tavily / DeepSeek), todo (visible
  plan), ask_user, task (sub-agent), view_image, remember/recall — plus any MCP tools.
- Git auto-checkpoint: every successful edit is committed to the working-dir
  repo (`auto_commit`, on by default; no-op outside a repo). Recent git history
  is loaded into context at startup so the agent can use `git log`/`show`/`diff`
  as a clue and `git revert` to undo a bad edit.
- Sub-agents: the `task` tool delegates a self-contained job to a fresh agent
  with its own context and the same tools; only its final report returns.
- MCP: stdio servers from `mcp_servers` in config.json are launched at start
  and their tools advertised as `mcp__<server>__<tool>` (`/mcp` lists them).
- Images: `@image.png` attaches as a base64 data URI, and `view_image` loads
  one from disk — both sent as OpenAI multimodal content parts.
- Streaming with a Claude-style composer (`›`, reverse-block cursor, placeholder).
- Context compaction: `/compact` summarizes older turns (keeping the system
  prefix and latest exchange); auto-triggers at 80% of the context window.
- `Ctrl+C` clears a draft line and quits on a second press inside the
  double-press window (a non-empty composer used to swallow it entirely);
  `Esc` clears the line too.
- Queued input: the composer stays live while the agent works — Enter queues
  messages that send in order as turns finish (Esc interrupts and restores them).
- One-shot `--output FILE` writes the final reply to disk after the run.
- Status bar: model · session tokens + cost · context-window bar · account
  balance. The cost counter follows the active provider (each preset has its
  own price list; user-set lists are stored per provider as `prices` in
  config.json) — a custom server without one hides the cost. `money.rs` tags
  both money figures with their ISO code whenever the account's billing
  currency differs from `price_currency` (a CNY DeepSeek account using the
  USD price list); prices are never converted across currencies.
- Permission modes via Shift+Tab (also Ctrl+P, which the Pi's framebuffer console
  needs since it can't report Shift+Tab): ask / YOLO / plan (read-only), saved for the next session; colored
  diff before write/edit. Handled in every mode, and never confused with the
  composer's Tab autocomplete.
- Instruction files: the first of `HAIKUCODE.md`/`AGENTS.md`/`CLAUDE.md`/`GEMINI.md`
  in `~/config/settings/haikucode/` and in each directory from the repo root down to the
  working directory, stacked general → specific (12k chars each, 32k total,
  budget spent nearest-first).
- Session persistence + resume (`haikucode --continue`, per working directory).
- Composer: typing `/` opens a command palette (suggestions ranked by your
  usage history; ↑/↓ select, Tab or → fills, Enter runs), `@file` attach, Tab
  autocomplete (commands + paths), history (↑/↓ on the composer's first/last line),
  word-skip (Alt/Ctrl/Cmd + arrows), word-delete (Option/Alt+Backspace and
  Option/Alt+Delete), readline line editing (Ctrl+A/E line start/end,
  Ctrl+B/F char and Alt+B/F word moves, Ctrl+K/U kill to the end/start of
  the line, Ctrl+W kill word, Ctrl+Y yank it back, Alt+D kill the next
  word, Ctrl+D delete the char under the cursor — an empty line still
  quits, and while a turn runs a draft's Ctrl+D edits instead of
  interrupting), code-block highlighting. The readline keys are Ctrl+letter
  because that is a plain 0x01..0x1a byte that every terminal writes through
  — Haiku's Terminal included (TermViewStates::DefaultState::KeyDown passes
  anything it doesn't specially handle straight to the tty). Alt is the
  fragile class and no action depends on it alone: on Haiku it is Terminal's
  *menu* accelerator (Alt+A/C/F/G/L/P/Q/T/V/W; Alt+F = Find, so it never
  reaches the app) and it is only reported as ESC+<key> with Settings →
  "Use Option as Meta key" on; macOS needs its Option-as-Meta equivalent.
  Haiku's Terminal also strips modifiers from Backspace and Delete, so
  Ctrl+Backspace/Ctrl+Delete delete just one char there; Alt+Backspace still
  deletes a word with the meta option off (checked live in the UTM VM), and
  Ctrl+W, Alt+Backspace and Ctrl+←/→ are the spellings that work. It keeps Ctrl+Shift+↑/↓ and
  Shift+PgUp/PgDn for its own scrolling; tmux's default prefix is Ctrl+B and
  screen's Ctrl+A, and those reach the app only as the prefix.
- The composer never breaks a line in the middle of a word: the newline keys
  (Shift/Alt+Enter, Ctrl+J, a trailing `\`+Enter) do nothing while the caret
  sits inside one (`fo|o`, `src/ma|in.rs`), and the wrapped display moves a
  word that doesn't fit down whole instead of splitting it across two rows.
- Enables the Kitty keyboard protocol when the terminal supports it, so
  modified keys (e.g. Option+Backspace) are reported unambiguously instead of
  being flattened to a bare Backspace by terminals like Warp.
- Transcript scrolling: Ctrl/Alt+↑/↓ roll the output 3 lines, PgUp/PgDn a whole
  viewport, the mouse wheel a notch (where capture is on). Scrolling up pins the
  view and turns on a "↓ new" hint; sending a message snaps back to the live
  end. Keyboard scrolling also works when mouse capture is disabled.
- Mouse capture is enabled in every terminal, including Warp, so wheel events
  only scroll output instead of navigating input history. `HAIKUCODE_MOUSE=0`
  opts out; app-managed click-drag selection remains available with capture on.
- Selecting text: drag across the transcript and the cells under the drag are
  reversed as you go; letting go copies them. The copy is read back out of the
  frame ratatui just drew (`helpers::selected_text`), so it is exactly what was
  on screen — wrapped where it wrapped, diffs and tool output included, wide
  characters once — with no second model of the layout to keep in sync. The
  composer selects too, but copies its own input text rather than cells, so the
  prompt, the wrap points and the block cursor never come along; a plain click
  in it puts the caret where it landed. It goes to `pbcopy` (macOS),
  `clipboard -i` (Haiku), `wl-copy`/`xclip`/`xsel` (Linux), or OSC 52 where the
  terminal has no such tool, and the status bar flashes how much went. A click
  in the transcript, or a drag over blanks, copies nothing.
- ASCII fallback + clear-on-exit for the Pi's framebuffer console (`TERM=linux`),
  whose 16-color palette can't show a theme's RGB shades: the palette is snapped
  to the nearest ANSI color there (`palette::for_16color`), since the console
  ignores an `ESC[38;2;…m` and leaves the cell in whatever color came before.
- Launch banner: rainbow-color HAIKUCODE logo + live status (MEM, WiFi SSID + IP).
- Themes (`/theme`, numbered picker): `HaikuOS` (default: tab-yellow accent and
  logo on dark desktop blue, `> `), `Rainbow` (picoder's original look: Apple-
  rainbow logo, terminal background; configs saying `Default` get HaikuOS),
  `Apple ][` (green phosphor, `] ▒`),
  `MSDOS` (gray, `C:\>`), `macOS` (dark mode system colors, `~ `),
  `SUN` (amber/gold, `sun% `), `NeXT` (platinum monochrome, `NeXT>`),
  `SGI` (indigo/teal IRIX, `irix# `); persisted in config. Theme sets colors, prompt, cursor.
- `/statusline` (`ui/statusline.rs`): the first status row is a list of segments
  (`model effort cost tokens ctx balance git cwd time version`), saved as
  `statusline` in config.json (unset = the default row). Bare command opens a
  picker that previews live; `effort` and `tokens` glue to `model`/`cost` when
  they follow them. No segment spawns a process per frame: `git` reuses the
  title's 5s-throttled probe, `time` redraws once a minute.
- `/model` opens an interactive picker over the provider's model list —
  type to filter (handy for OpenRouter's hundreds), ↑/↓ + Enter to select;
  `/model <id|number>` still sets directly.
- Slash commands: `/model /auto /reset /compact [focus] /config /mcp /memory /theme /statusline /init /new
  /diff /undo /rewind /review /status /cost /permissions /hooks /trust /commands /clear /help /exit`, plus any
  custom command from `.haikucode/commands/<name>.md` (`$ARGUMENTS`). `!cmd` runs a shell
  command directly and records the output in the conversation.
- Permission rules (`policy.rs`): `permissions.allow` / `permissions.deny` arrays merged from
  `config.json`, `.haikucode/settings.json`, `.haikucode/settings.local.json` (a repo's allow
  rules, like its hooks, count only after `/trust`: `trust.rs`). Deny is checked
  before the permission mode (so it holds in YOLO), allow skips the prompt in ask mode.
  The approval prompt offers **P** — persist a suggested rule (`bash(cargo test:*)`,
  `edit_file(src/**)`) to `settings.local.json` (or config.json outside a repo). **N** denies
  and lets the model continue; **Esc** denies and interrupts the turn. Bash rules split on
  `&& || ; | &`; `$(…)`/backticks/`sh -c`/`sudo`/`xargs` never auto-allow. Path rules match the
  lexically normalized path (`tools::expand`), so `..`/`./`/`~` spellings can't dodge a deny.
- Hooks (`hooks.rs`): Claude-Code-shaped `hooks` block; each hook is `sh -c` with a JSON
  payload on stdin. Exit 2 blocks (PreToolUse → tool not run; UserPromptSubmit → turn
  skipped; Stop → stderr fed back and the loop continues, max 3 times). stdout becomes context.
- Thrashing guard: the third consecutive identical tool call (same name + args) is answered
  with an error instead of executed.
- History hygiene: `agent::repair_orphans` answers tool_calls that never got a result (panic
  mid-round, session saved by a crash) so the next request isn't a 400; `wait_reply` makes
  approval/ask_user prompts give up when the turn is cancelled, so quitting never hangs `join`.
- Edits match raw text first and fall back to NFC only when that fails, so a file with
  decomposed characters isn't rewritten wholesale; `apply_write` and `multi_edit` refuse
  symlinks (O_NOFOLLOW) like `edit_file`; auto-commit commits only the edited paths, never the
  user's own staged changes.
- One-shot scripting: piped stdin is appended as `<stdin>` context (or is the task);
  `--json` prints a final `{result, usage, cost, tool_calls, duration_ms, errors}` object,
  `--stream-json` prints JSON-lines events (`token`, `tool_start`, `tool_result`, `notice`,
  `error`, `diff`, `reasoning`, `result`).
- `/config`: interactive settings panel — provider preset (deepseek/openai/anthropic/groq/openrouter/google/zai/vercel),
  base URL, model, API key (masked), reasoning (auto/off/low/medium/high/xhigh/max, sent
  in each provider's own field; also `/effort`), default
  permission mode (ask/yolo/plan — applies live and saves for new sessions),
  auto-commit, theme, context window, max tool calls, price currency. Changes
  apply immediately and persist.
- Costs and balance: the cost counter follows the active provider — switching
  providers switches the price list (the built-in `PRICES` table in
  config/providers.rs for the presets, or the user's `prices.<provider>` entry in config.json,
  which wins and survives a provider round trip). A custom server without a
  price list hides the cost: the status segment drops out, `/cost` drops the
  figure, and the one-shot JSON reports `cost: null`. `src/money.rs` formats
  both money readouts, tagging each with its ISO code when the account's
  billing currency differs from `price_currency`. DeepSeek reports CNY for
  China-region accounts, so a CNY account on the default USD prices sees
  `$0.03 USD · … │ bal ¥135.70 CNY`; set `price_currency` (and CNY prices)
  for that provider if you want a single unit. Nothing is ever converted —
  an exchange rate would be a guess.

## Building (natively on Haiku)

There is no macOS→Haiku cross toolchain here; the Haiku box builds itself.

```sh
cargo build --release        # on Haiku
cargo test --bins            # the suite passes on Haiku and on the Mac
haiku/package.sh             # → dist/haikucode-<ver>-1-<arch>.hpkg
haiku/deploy.sh              # from the Mac: sync, build + package on HAIKU_HOST, activate
```

Copying the .hpkg into `~/config/packages` activates it a moment later
(binary → `~/config/bin`, launcher → `~/config/apps`, Deskbar entry under
`~/config/data/deskbar/menu`). `deploy.sh` waits for deactivation, then
activation, and `cmp`s the installed binary with the build: swapping a
same-version package in one go races the package daemon.

On macOS and Linux it's a plain `cargo build --release`; release builds come
from `.github/workflows/release.yml`, which stamps `HAIKUCODE_ASSET`
(`macos-arm64`, `linux-armv6`, …) into each so `update::platform()` finds its
own tarball (the 32-bit ARM builds share a Rust arch). `update::install`
replaces the running binary by renaming a staged copy over it, after the new
one has answered `--version`. `config::adopt_picoder` copies
`~/.config/picoder` into `~/.config/haikucode` on first run.

Haiku-specific code is behind `cfg(target_os = "haiku")`: `config::CONFIG_SUBDIR`,
`sysinfo::{haiku_os_name, mem_used_total}`, the `HAIKU_SHELL_RULE` in the system
prompt, `auth::open_browser` (`open`), and `helpers::tty_hung_up` in the UI loop.

Haiku gotchas this code works around:
- crossterm's default mio event source stops delivering keys after the first
  batch on Haiku → `use-dev-tty` feature (Cargo.toml).
- Haiku sends no SIGHUP when a pty goes away; the tty polls POLLHUP and reads
  fail → the UI loop checks `tty_hung_up()` and exits.
- Block elements (`█ ░`) render wider than a cell in Haiku Terminal → logo cells
  are background-colored spaces (`helpers::art_spans`).
- A roster-launched script that `exec`s Terminal leaves Terminal windowless →
  `launcher.sh` backgrounds it.

## Config / state

`~/config/settings/haikucode/` — `config.json` (provider/model/key), `memory.md`,
`history`, `sessions/`.

MCP servers are optional and configured by hand in `config.json`:

```json
{
  "provider": "deepseek",
  "model": "deepseek-v4-pro",
  "api_key": "...",
  "mcp_servers": {
    "filesystem": {
      "command": "npx",
      "args": ["-y", "@modelcontextprotocol/server-filesystem", "/boot/home"],
      "env": {}
    }
  }
}
```

Each server is spawned over stdio at launch; its tools appear as
`mcp__filesystem__<tool>`. `/model` and `/theme` rewrites preserve the block.

## Roadmap / wishlist

- **Session forking / naming**; `--resume` picker over several sessions per directory.
- **OS-native sandboxing** (Seatbelt / bubblewrap) for bash — rules + hooks are policy,
  not containment.
- **MCP server mode** (expose haikucode's tools over stdio).

- **ui.rs split** (~3100 lines → submodules). A clean split would extract:
  `ui/banner.rs` (banner rendering, ~300 lines), `ui/panels.rs` (config picker,
  model picker, theme picker, `/` palette — ~800 lines), `ui/transcript.rs`
  (~400 lines), and `ui/palette.rs` (Palette + THEMES, ~150 lines). Each
  submodule depends on ratatui/crossterm; they'd be `pub(crate)` re-exported by
  `ui.rs` so the rest of the crate sees no change.

- **Config/environment-driven integration tests**. MCP handshake and web_search
  tests currently `#[ignore]` because they need a live server; a `HAIKUCODE_TEST=1`
  gate would run them in CI with a containerized MCP stub.

## Performance / safety notes

- **Transcript render cache** (`ui.rs`). `ensure_display_cache` renders the
  static (non-`live`) transcript into `disp_cache` once and reuses it until the
  content (`tver`, bumped via `dirty()`/`set_palette`) or terminal width
  changes; each frame clones only the visible window. This avoids re-wrapping
  thousands of lines per streamed token on a single-core Pi (where picoder started).
- **Atomic state writes** (`config::atomic_write`). `config.json` and session
  files are written to a per-process temp file, fsync'd, then renamed over the
  target, so a power loss on the SD card never leaves a truncated file.
- **Symmetric symlink refusal** (`tools::deny_symlink`). `read`/`list` refuse
  symlinked paths just like `write`/`edit`; `expand` lexically collapses
  `.`/`..` so an approved path is the path actually used.
- **No raw escapes reach the terminal** (`helpers::clean_text`). Model and tool
  text is stripped of control characters before it is drawn — whole ANSI
  sequences (CSI/OSC, not just the ESC byte), so reading a colored log can't
  spill `[1;31m` into the transcript or corrupt the frame's colors. The composer
  buffer is sanitized at insert time too, so pasting colored text can't desync
  the screen either. `render_tline` splits on `\n` first, so multi-line tool
  output keeps its line structure instead of being reflowed into one paragraph.

## CI

`.github/workflows/ci.yml` runs build, `cargo test` and
`cargo clippy --all-targets -- -D warnings` on Linux with a pinned Rust version
(all hard gates); GitHub has no Haiku runners, so run `cargo test --bins` on the
VM before shipping. `cargo fmt --check` is advisory until the tree is
formatted. See [`DEVELOPMENT.md`](DEVELOPMENT.md).
