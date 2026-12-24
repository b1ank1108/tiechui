<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset=".github/assets/logo-dark.svg">
    <img src=".github/assets/logo.svg" width="130" alt="Tiechui">
  </picture>
</p>

<h1 align="center">Tiechui · 铁锤</h1>

<p align="center">
  A terminal coding agent written in Rust.<br>
  One binary, installed as <code>chui</code> and <code>tiechui</code>, with an interactive terminal UI, a headless <code>exec</code> and a JSON-RPC <code>app-server</code>.
</p>

<p align="center">
  <img alt="Rust 1.95" src="https://img.shields.io/badge/Rust-1.95-8fa8c9?style=flat-square&logo=rust&logoColor=white">
  <img alt="macOS | Linux | Windows" src="https://img.shields.io/badge/platform-macOS%20%7C%20Linux%20%7C%20Windows-a99ccf?style=flat-square">
  <img alt="Anthropic · OpenAI · Gemini" src="https://img.shields.io/badge/wires-Anthropic%20%C2%B7%20OpenAI%20%C2%B7%20Gemini-8fb996?style=flat-square">
  <a href="LICENSE"><img alt="AGPL-3.0" src="https://img.shields.io/badge/license-AGPL--3.0-d6b07a?style=flat-square"></a>
</p>

<p align="center">
  <b>English</b> · <a href="README.zh-CN.md">简体中文</a> · <a href="https://tiechui-f0d.pages.dev/">Website</a>
</p>

<p align="center">
  <img src=".github/assets/tui.png" width="720" alt="chui in a terminal: the session header, a turn with tool calls, a diff and a background shell, the composer, the status line in auto mode and the background activity row">
</p>

## Highlights

- **Four provider wires.** Anthropic Messages, OpenAI Chat Completions, OpenAI Responses and Google Gemini, including compatible gateways.
- **Sessions you can rewind and fork.** Append-only JSONL with branches, resume, fork, compaction, per-file patch rewind and whole-directory hidden Git snapshots in managed worktrees.
- **A permission gate.** Rules for tools, shell commands, paths and MCP calls, in three modes: `rules`, `auto` (a model reviews what the rules would ask about) and `yolo`.
- **Background shells and subagents.** Long-running commands and subagents run in the background (with default background dispatch, prompt-cache-sharing fork subagents and cross-runtime delegation) and notify the parent when they finish.
- **Modules behind `tiechui-module-api`.** Questions, side chats, goals, scheduled prompts, subagents, skills, prompt templates, hooks, MCP, deferred `tool_search` and programmatic tool calls (`run_code`).
- **Desktop `app-server` and external runtimes.** Multi-client JSON-RPC over stdio or Unix sockets, driving Codex, Claude Code and Antigravity (`agy`) alongside native `chui` with mid-session runtime switching, a built-in local MCP gateway, session plans, inline visuals, message queues, unified tasks and Bot group rooms.

The interactive UI, `exec` and native `app-server` sessions run on the same
session actor, providers, tools, permissions and modules.

[Quick start](#quick-start) · [Install](#install) · [Configure](#configure) ·
[Use](#use) · [UI gallery](#ui-gallery) · [Permissions](#permissions-and-trust) ·
[Extend](#extend) · [Develop](#develop) · [Status](#status) · [License](#license)

## Quick start

```sh
npm i -g @tiechui/cli
chui
```

With no provider configured, `chui` asks for the service, address, key and model,
lists the models the service offers, checks them with one request and saves the
answers to `~/.tiechui`. `chui setup` adds another provider later.

## Install

macOS, Linux and Windows (x64) are supported. Content search uses ripgrep,
which npm, the install scripts and the release archives bundle; file discovery
and `@` completion are built in. On Windows the bash tool runs
through Git Bash from [Git for Windows](https://git-scm.com/download/win); set
`TIECHUI_GIT_BASH_PATH` if it is not found automatically.

**npm.**

```sh
npm i -g @tiechui/cli
```

Node 16 or later runs the native build for your platform, which npm installs as
an optional dependency. pnpm, yarn and bun work too.

**macOS and Linux.**

```sh
curl -fsSL https://github.com/b1ank1108/tiechui/releases/latest/download/install.sh | sh
```

It verifies the archive against `SHA256SUMS`, installs `chui` and `tiechui`
into `~/.local/bin`, and puts the bundled `rg` in `~/.local/libexec/tiechui`,
where it does not replace an `rg` you already have. Set `TIECHUI_VERSION` to pin
a release or `TIECHUI_INSTALL_DIR` to choose another directory; `rg` then goes
to `libexec/tiechui` beside that directory's parent.

**Windows (PowerShell).**

```powershell
irm https://github.com/b1ank1108/tiechui/releases/latest/download/install.ps1 | iex
```

It installs `chui.exe`, `tiechui.exe` and the bundled `rg.exe` into
`%LOCALAPPDATA%\Programs\tiechui` and adds that directory to the user `Path`.
The same variables apply.

Building from source needs Rust through rustup (the checkout pins **1.95.0**
with rustfmt and clippy), Git and a C compiler (for the embedded QuickJS engine
used by `modules/ptc`).

**From source.** `cargo install --locked --path crates/tiechui-cli --root
<prefix>` installs `chui` and `tiechui` into `<prefix>/bin`, without `rg`:
content search then uses `rg` from `PATH` or `~/.tiechui/bin`. For development,
`cargo run --locked --bin chui -- --help` runs without installing.

**Managed install from a source checkout (macOS and Linux).** Build a tarball
with `cargo xtask dist`, or download one from a GitHub Release, then:

```sh
cargo xtask install tiechui-VERSION-TARGET.tar.gz --prefix ~/.local
~/.local/bin/chui doctor --prefix ~/.local
cargo xtask uninstall --prefix ~/.local
```

The installer has no default prefix. It:

- validates the archive and its manifest, including the bundled `rg`, which it
  does not install (content search uses `rg` from `PATH`);
- records the hash of each binary it owns in `<prefix>/.tiechui-install/`;
- refuses to replace commands it did not install, including a `cargo install` copy;
- repairs moved or partial installs;
- rolls interrupted runs back through a journal.

Installation never touches the profile or your sessions. `cargo xtask
verify-release` runs the full release checks against a candidate.

## Configure

The profile directory is `$TIECHUI_HOME`, default `~/.tiechui`:

| Path | Contents |
| --- | --- |
| `config.toml` | Model selection, modules, permissions, MCP servers, UI |
| `providers.toml` | Providers and their models |
| `sessions/` | Session logs, grouped by working directory |
| `trust.json` | Project trust decisions |
| `mcp-oauth/` | MCP OAuth tokens (0600) |
| `agents/`, `themes/` | User subagent definitions, extra `.tmTheme` files |
| `state/` | Rewind, compaction, subagent and programmatic tool store state |
| `worktrees/` | Managed Git session worktrees and registry |
| `bots/`, `bot-groups/` | Bot definitions, `MEMORY.md` and group room logs |
| `run/` | Daemon Unix socket (`app-server.sock`), PID and transient `0600` runtime configs |

Configuration layers are applied in this order:

1. built-in defaults;
2. `~/.tiechui/config.toml`;
3. the nearest project's `.agents/config.toml` (or `.claude/config.toml`);
4. CLI flags.

Project files are searched up to the Git root and are ignored until you trust
the project. Providers come only from `~/.tiechui/providers.toml`; no project
or CLI layer can add or change them. There is no built-in model catalog, so you
declare every model.

The closest config wins; at the same directory `.agents/config.toml` takes
precedence over `.claude/config.toml`. Both use Tiechui's TOML schema. Supported
hooks can also come from `.claude/settings.json` and `.claude/settings.local.json`;
other Claude settings are not imported. Project `.tiechui/` resources are ignored.
The user profile remains `$TIECHUI_HOME` (default `~/.tiechui`).

[examples/config.toml](examples/config.toml) lists every supported configuration
field with explanations, and [examples/providers.toml](examples/providers.toml)
does the same for providers. Active entries preserve default behavior; optional
settings and non-default examples are commented out. `chui setup` writes the
minimal setup below for you: your own endpoint and model, then selects it.

`~/.tiechui/providers.toml`, where each top-level table is one provider:

```toml
[gateway]
wire = "openai-completions"            # or "openai-responses", "anthropic-messages", "google-gemini"
base_url = "https://gateway.example"   # /v1 (or /v1beta for Gemini) is added unless the URL has a version
api_key_env = "GATEWAY_API_KEY"        # or api_key = "..." to write the key inline

[gateway.compat]                       # only for non-OpenAI services
thinking_format = "deepseek"
max_tokens_field = "max_tokens"
requires_reasoning_content_on_assistant_messages = true

[[gateway.models]]
id = "example-model"
context_window = 400000
max_output = 131072
reasoning = true
images = true
```

`~/.tiechui/config.toml`:

```toml
model = "gateway/example-model"        # <provider>/<model id>
thinking = "high"                      # off | minimal | low | medium | high | xhigh | max

[tui]
theme = "automatic"                    # follows the terminal background

[modules]
# goal = false                         # every built-in module is on by default
```

- If `base_url` is omitted, the default is `https://api.anthropic.com`,
  `https://api.openai.com` or `https://generativelanguage.googleapis.com`,
  depending on the wire. `/v1` (or `/v1beta` for `google-gemini`) and the wire's
  path are appended; end the URL with `#` to request it exactly, as in
  `https://open.bigmodel.cn/api/paas/v4/chat/completions#`.
- The `compat` table adapts the request to services such as DeepSeek-style
  reasoning gateways. A model's own `compat` table overrides single members, for
  gateways that mix model families.
- Thinking levels are clamped to what the model declares in `thinking_levels`.
  On `openai-responses`, off sends effort `none`; for a model without it, map
  `off` to `"minimal"` or mark it `false`.
- Models can also set `cache_retention`, `prices` and, on Anthropic,
  `fallback_models`.
- `[network]` sets a proxy, hosts that bypass it and an extra CA file for model
  and MCP requests. User-only settings in `~/.tiechui/config.toml` also cover
  `lightweight_model`, `[sessions]` (`archive_after_days`), `[retention]`
  (subagent archive age and size limits), `[skills]` (`disabled`,
  `omit_descriptions`), `[claude]` (`idle_compaction`), `[terminal]`,
  `[worktrees]` auto-clean policies, `[bots]` and `[tui]` (`copy_on_select`).
  `[session]` sets optional per-turn `max_tool_steps` and
  `max_turn_duration_sec`, and trusted project configs can declare
  `[worktrees] post_create_script`.

Each provider takes its key from `api_key` in `providers.toml` or from the
environment variable named by `api_key_env`, never both. An inline key stays out
of the environment that tools inherit; keep the file private with `chmod 600`,
which `chui doctor` checks. Tiechui does not load any secrets file itself, so with
`api_key_env` export the variable in the shell that starts `chui`.
[schema/config.json](schema/config.json) and
[schema/providers.json](schema/providers.json) are the complete key references, and
[crates/tiechui-providers](crates/tiechui-providers/README.md) covers wire
compatibility.

## Use

```sh
chui                                         # interactive fullscreen UI, current directory
chui --no-alt-screen                         # inline mode with native terminal scrollback
chui --cwd ~/src/app --model gateway/example-model --thinking high
chui --mode auto                             # permission mode for this run
chui --yolo                                  # shortcut for --mode yolo
chui --resume                                # pick a saved session
chui --resume SESSION_ID
chui exec "Explain the failing tests"        # headless, prints the answer
echo "Review this diff" | chui exec -        # read prompt from stdin
chui exec "Continue" --resume SESSION_ID --json --approval allow-listed
chui app-server --socket ~/.tiechui/run/app-server.sock   # multi-client daemon
chui app-server --connect ~/.tiechui/run/app-server.sock  # bridge stdio to daemon
```

`chui exec` accepts:

- `--model`, `--thinking`, `--mode`, `--yolo` and `--cwd`;
- a prompt argument, `-` for stdin, or omitted when stdin is piped;
- `--resume ID` (headless resume always needs an ID);
- `--json`, which prints protocol events;
- `--approval`, described in [Permissions and trust](#permissions-and-trust).

Other subcommands (each with `--help`):

- `setup`, `doctor`, `trust`, `skills`, `hooks` and `mcp` manage providers,
  health checks, project trust, skills, hooks and MCP OAuth/status.
- `home relocate --from OLD_DIR [--profile DIR] [--json]` rewrites absolute
  paths across session headers, encoded session directories, worktree
  registries, Bot group logs and rewind manifests after moving `$TIECHUI_HOME`.
- `bot` runs Bot autonomy commands from an active Bot session:
  `bot session list|read|send|stop`, `bot memory forget`,
  `bot worktree start|list|send|stop|approve`, and
  `bot group post|read|seat`.
- `task` queries, creates and updates unified tasks (`list`, `show`, `add`,
  `update`) across project, Bot and Bot group scopes from an active session.
- `app-server` serves sessions to desktop clients over JSON-RPC on stdio or a
  Unix domain socket (`--socket` / `--connect`), covering workspace files, Git
  (status, diffs, commit graph, commit actions and paused
  merge/rebase/cherry-pick/revert continuation), GitHub PR/CI tracking,
  terminals, managed worktrees, usage analytics, external runtimes, Bots, Bot
  groups, unified tasks and user settings; its TypeScript contract is generated
  in [schema/app-server.ts](schema/app-server.ts). See
  [crates/tiechui-cli](crates/tiechui-cli/README.md).

The built-in tools are `read`, `write`, `edit`, `grep`, `find` and `bash`, plus
`shell_list`, `shell_output` and `shell_stop` for background commands,
`set_plan` for session checklists and `write_visual` when a session enables
inline visuals. Modules and MCP servers add more (such as `subagent*`,
`tool_search`, `call_tool`, `run_code`, `task_*` and `room_*`).

### Keys

By default `chui` runs on the alternate screen with mouse wheel / PageUp /
PageDown scrolling and drag, double-click and triple-click selection copying via
OSC 52 (`tui.copy_on_select`, enabled by default). Pass `--no-alt-screen` to use
inline mode with native terminal scrollback.

| Key | Action |
| --- | --- |
| Enter | Send. While a turn is running, this queues steering for after the next tool call |
| Tab | Queue a follow-up; complete a menu item |
| Ctrl+Enter | Send now, skipping menu completion. While a turn is running, interrupt it and send the first queued message (keeping the draft) or the current draft |
| Shift+Enter, Ctrl+J | New line |
| Up / Down | Input history |
| Alt+S | Stash or restore the draft |
| Ctrl+B | Move a running foreground `bash` command or foreground `subagent` dispatch to the background (empty composer) |
| Esc | Stop the running turn (or clear selection / jump to latest output). When idle, press twice to clear the draft; with an empty composer, twice opens rewind |
| Ctrl+O | Expanded transcript (scroll, select, copy) |
| Ctrl+Home / Ctrl+End | Jump to the start or latest output in fullscreen chat |
| Ctrl+V | Attach a clipboard image (PNG, JPEG, GIF, WebP, up to 20 MiB) |
| Ctrl+/ | Switch between the main chat and the side chat (`/btw`) |
| Alt+Left / Alt+Right | Open the subagent viewer (empty composer) |
| Ctrl+C | Copy active selection, or clear input; press again to exit. Ctrl+D exits from an empty composer |

In the composer:

- `/` opens commands above the composer: Tab completes, Enter runs.
- `@` finds files and directories. Tab enters a directory; Enter inserts an `@path` reference. Shift+Tab switches to All, including MCP servers, skills and tasks.
- `$` selects a skill by name or description; Tab/Enter inserts its bound reference. Its instructions load when you send the message.
- `!command` runs a shell command through the permission gate. Like the model's commands, it shows in `/shells` and can move to the background.

The status line below the composer shows the model, directory and branch on the
left, and the permission mode (outside `rules`) and remaining context on the
right. A second row appears only while something runs in the background: shells,
subagents, a goal or scheduled tasks. `/statusline` chooses the items. See
[crates/tiechui-tui](crates/tiechui-tui/README.md).

### Slash commands

| Command | Purpose |
| --- | --- |
| `/model [provider/id]`, `/thinking [level]` | Switch model or thinking level and save it as the default for new sessions |
| `/new`, `/resume`, `/retry` | New session, saved session, retry the failed request |
| `/reload` | Reload config, context files, skills, prompts, MCP and hooks |
| `/compact [instructions]` | Summarize older context now |
| `/context [system\|tools\|injections\|messages\|cache]` | Inspect what is sent to the model |
| `/rewind [detach]` | Restore code, conversation or both to an earlier turn |
| `/btw [question]`, `/btw model [provider/id]` | Side question on a snapshot of the main context |
| `/goal [objective]`, `/goal edit\|pause\|resume\|clear` | Persistent goal that continues while idle |
| `/loop [interval] <prompt>`, `/cron-list`, `/cron-delete <id>` | Run a prompt now and on an interval; list or cancel scheduled tasks |
| `/subagents [background\|stop <id>]` | Child tasks and their output; move a foreground dispatch to background or stop it |
| `/shells [output\|background\|stop <id>]` | Shell tasks: view output, move a running command to the background, stop it |
| `/permissions [rules\|auto\|yolo\|show]` | Switch the mode and save it as the default, or show rules, grants and recent decisions |
| `/status` | Module state, config paths, diagnostics |
| `/trust [allow\|deny]` | Project trust |
| `/skills` | Insert a skill into the draft; use `chui skills list` outside the TUI |
| `/mcp`, `/hooks` | Integration views |
| `/theme`, `/statusline` | Syntax theme picker, status line items |
| `/help`, `/quit` | Shortcuts, exit |

Disabling a module removes its commands. [Prompt templates](#skills-prompts-context-files-and-hooks) can add commands.

### Features

- **Background shells.**
  - The model sets `background: true` on `bash` for servers and watchers. After half a second it gets a task ID with the output so far, or the whole result if the command already ended, and it is woken with a structured notification when the command finishes; `shell_output` reads newer output and `shell_stop` stops it. The timeout still applies.
  - Pressing `Ctrl+B` with an empty composer moves a running foreground `bash` command to the background. `/shells` lists running and recent commands; in the panel, `b` backgrounds, `x` stops, Enter shows output and Esc closes.
  - Background tasks end with the session. Subagents run commands in the foreground only.

  [modules/exec](modules/exec/src/lib.rs)
- **Rewind.**
  - Per-file patch rewind previews edits tracked by `write` and `edit` before restoring them and keeps the abandoned branch; shell changes outside those tools are not restored.
  - In managed Git session worktrees and external runtime sessions with exclusive directory ownership, Tiechui records raw-byte hidden Git tree snapshots (`refs/tiechui/checkpoints/...`) before turns without touching the user's Git index, allowing whole-directory restore and per-turn undo.

  [modules/rewind](modules/rewind/README.md)
- **Side chat.**
  - `/btw` uses tools on a frozen reference copy of the main context. Reads and
    searches are allowed; workspace changes require an explicit side-chat request
    and still pass the normal permissions. The filesystem is shared.
  - Ctrl+S shares the last answer with the main chat.
  - Otherwise the side chat is discarded on reload or restart.

  [modules/btw](modules/btw/README.md)
- **Goals.**
  - A goal lives on the current branch and can keep the agent working while idle.
  - Esc or Ctrl+C pauses it. After a restart it waits for input or `/goal resume`.

  [modules/goal](modules/goal/README.md)
- **Scheduled prompts.**
  - `/loop 5m <prompt>` runs the prompt now and then every 5 minutes while the session is idle.
  - The model can schedule one-shot or recurring prompts with cron expressions in local time.
  - Tasks are session-only unless saved to the trusted project's `.agents/scheduled_tasks.json`; recurring tasks expire after 7 days.

  [modules/loop](modules/loop/README.md)
- **Compaction.**
  - Native compaction runs near the context limit and on a recoverable overflow.
  - Range compaction adds the tools `context_status`, `compact_history`, `search_history` and `read_history`.
  - The session log is never rewritten.

  [modules/compaction](modules/compaction/README.md)
- **Subagents.**
  - `subagent` runs in the background by default (`background: false` waits in the foreground; `Ctrl+B` or `/subagents background <id>` moves a foreground dispatch to the background in place). Completed background tasks wake the parent with a pointer notification (`result_id`), and `chui exec` waits for active background subagents before exiting.
  - Omitting `agent` runs the default general-purpose subagent; passing `agent` loads custom definitions from `agents/*.md` in the profile or project; setting `fork: true` forks the parent context prefix to reuse prompt cache.
  - Tasks can override `model` (`<provider>/<id>` or `inherit`), `thinking`, `runtime` (`codex`, `claude`, `agy` or native `chui`) and external `runtime_options`. Companion tools `subagent_send`, `subagent_result`, `subagent_stop` and `subagent_list` steer, resume, inspect and cancel children.
  - A dispatch is one task, a parallel batch of up to 8 tasks, or a chain. Up to 8 child tasks run concurrently across the session, and extras queue. Children inherit the parent's policy with monotonic permission clamping (never above the parent's mode) and have their own sessions and grants.

  [modules/subagents](modules/subagents/README.md)
- **Tool search and programmatic tool calls.**
  - `tool_search` and `call_tool` defer MCP tool catalogs that exceed 10% of the model context window (20,000 tokens when unknown). Models look up tools by exact `names` or local BM25 `query` (ASCII words and CJK bigrams) without expanding the request's tool list.
  - `run_code` executes async JavaScript in an embedded QuickJS engine (64 MiB heap, 30 s JS CPU budget, no direct filesystem or network) to batch calls through `tools.<name>` and store session-scoped JSON values with `store`, `load`, `storeKeys` and `storeDelete`.

  [modules/tool-search](modules/tool-search/README.md) · [modules/ptc](modules/ptc/README.md)
- **External agent runtimes, switching, fork and rewind.**
  - `chui app-server` runs external CLI runtimes (`codex`, `claude`, `agy`) behind the same session protocol as native `chui`. `runtimes/models` fetches model catalogs and per-model `runtime_options` (`effort`, `service_tier`, Claude Ultracode) before opening a session without creating session files.
  - `Op::SwitchRuntime` switches a live idle session between runtimes on the same host with deterministic context handoff (`full_thread_summary` or `delta_since_target_last_seen`).
  - External sessions support `fork`, `branch` and `rewind` natively where available (Codex `thread/fork` and `thread/revert`, Claude Code `--resume-session-at` and `--fork-session`, agy ACP `session/fork`), falling back to a new thread with full-thread handoff otherwise. `session/check_holder` detects when an external session ID is held by another terminal process.

  [crates/tiechui-runtime](crates/tiechui-runtime/README.md)
- **Built-in MCP gateway.**
  - `chui app-server` starts a local Streamable HTTP MCP server (`127.0.0.1:0/mcp`) with per-session Bearer tokens injected natively into Codex (`TIECHUI_MCP_TOKEN` env var), Claude Code (`0600` temp `--mcp-config` file) and agy (ACP `mcpServers`), never passed on the command line.
  - It exposes core tools (`subagent*`, `set_plan`, `task_list`, `task_get`, `task_add`, `task_update` and `tool_search`) directly, and exposes `bot_*` and `room_*` tools in Bot sessions or on demand through `tool_search`.

  [crates/tiechui-cli](crates/tiechui-cli/README.md)
- **Session plans, inline visuals and message queue.**
  - **Session plans.** Native/MCP `set_plan`, Claude `TodoWrite`, Codex `turn/plan/updated` and agy ACP plans emit unified `tiechui.plan` checklists scoped by `(source, agent_id, plan_id)` and replayed on resume.
  - **Inline visuals.** Sessions opened with `inline_visuals: true` get a private `visuals/` directory and `write_visual` (plus equivalent runtime instructions) to write self-contained HTML pages up to 512 KiB, embedded via `::tiechui-visual{file="..." title="..."}` and read strictly through `session/visual_read`.
  - **Message queue and sync.** Native and external sessions persist queued inputs by stable `message_id` in the session JSONL, supporting idempotent `move_queued` (`operation_id`), `edit_queued`, `delete_queued`, `set_queue_paused`, selective `send_queued_now` and compatible batch `send_all_queued` with restart reconciliation. `app-server` also supports cursor-based incremental resume (`resume_token` / `since_seq`), opt-in deferred loading for tool outputs over 16 KiB and inline images (`defer_outputs`, `defer_images`), and `session/close` with `keep_running: true`.

  [crates/tiechui-protocol](crates/tiechui-protocol/README.md)
- **Claude prompt cache countdown and idle compaction.**
  - Live Claude main requests publish `tiechui.prompt_cache` with measured TTL (300 s when any 5-minute write occurs, 3,600 s for 1-hour-only writes) for client countdown timers.
  - Optional user-only `[claude] idle_compaction = true` (off by default) schedules one idle `/compact` at minute 54 for idle 1-hour-cached sessions at or above 200,000 tokens.

  [examples/config.toml](examples/config.toml)
- **Unified tasks, Bots and Bot group message graph.**
  - **Unified tasks** track persistent work across project, Bot and Bot group scopes (`todo | in_progress | in_review | done | canceled`, priorities, labels, checklist steps) through `chui task`, native/MCP `task_*` tools and `app-server` RPCs. Only clients can permanently delete tasks.
  - **Bots** store default runtime, model and options (`thinking` or `runtime_options`) in `bot.json`, keep durable notes in `MEMORY.md` and dispatch cross-project worktree workers (`chui bot worktree`).
  - **Bot group rooms** maintain a numbered message graph (`seq`, `#N` references and ancestor-chain traversal within a 24,000-character budget) with structured intents (`ask`, `handoff`, `done`, `blocked`), accessible through `room_post`, `room_read`, `room_seat` and `chui bot group`. Members can fork or cold-start derived seats that auto-release when completed, apply per-seat model overrides and share a configurable room turn concurrency limit (`max_running_seats`, 1–16, default 4).

  [crates/tiechui-workspace](crates/tiechui-workspace/README.md) · [crates/tiechui-cli](crates/tiechui-cli/README.md)

## UI gallery

The [UI gallery](https://tiechui-f0d.pages.dev/docs.html#ui-transcript) on the
[website](https://tiechui-f0d.pages.dev/) shows the terminal UI screen by
screen, in dark and light themes, at 80 and 40 columns and at three color
levels, rendered cell by cell from the TUI snapshot tests. The website is
maintained outside this repository.

## Permissions and trust

Permissions are a **rule gate, not an OS sandbox**.

- **What is checked.** Every tool call, shell command (parsed with tree-sitter),
  path and MCP call passes the interceptor. Once allowed, a program runs with
  Tiechui's full user rights and inherits its environment, including exported
  provider keys.
- **Rules.** Each rule has a `surface`, a `pattern`, an `action` (`allow`, `ask`
  or `deny`) and an optional `reason` for denies. Within a surface, the last
  matching rule wins, and an explicit deny always wins.
- **Defaults.** Reading and searching tools, session tools, MCP metadata and
  read-only shell commands are allowed; everything else asks. Setting
  `permissions.rules = []` drops the default tool allows.
- **Prompts.** You can allow once, allow the shown scope for the session, or
  deny. Session grants are not restored on resume.

The **mode** decides what happens to a call the rules would ask about:

| Mode | Behavior |
| --- | --- |
| `rules` (default) | You are asked |
| `auto` | Edits inside the workspace and MCP tools their server marks `readOnlyHint` pass. Anything else is reviewed by a one-off request to the session's model, or to the user-level `permissions.classifier_model` (`<provider>/<id>`) when set; the reviewer sees your messages and the session's recent calls, not their output. Allowed calls run, blocked calls return the reason to the model. After 3 blocks in a row or 20 in a session, or without model access, you are asked. Broad `bash` allows (`*`, interpreters, `npm run`, …) are ignored, so those commands are reviewed too |
| `yolo` | Approves asks (including protected-path writes and explicit `ask` rules), denies fail-closed rules without prompting and declines MCP elicitations |

Set the mode with `permissions.mode` in the user config (project config cannot
set it), or pass `--mode` or `--yolo` for one run without modifying
`config.toml` (`--yolo` conflicts with `--mode`, and in `chui exec` with an
explicit `--approval`). `/permissions <mode>` switches the current session and
saves the mode to `permissions.mode`, so a saved `yolo` applies to every later
session until you switch back.
Explicit `deny` rules apply in every mode. Writes to **protected paths** ask in
`rules` and `auto` unless a user `protected_path` rule allows them: `.git`,
`.husky`, `.agents`, `.claude`, `.tiechui`, `.vscode`, `.idea`, `~/.config/git`,
shell profiles, `.gitconfig`, `.mcp.json` and `.env` files. `yolo` approves those writes and
explicit `ask` rules, declines MCP elicitations, and keeps `request_user_input`
and folder and hook trust prompts. Invalid project permission rules fail
closed. They ask in `rules` and `auto`, and `yolo` denies them immediately
without prompting.

Headless runs choose `--approval`:

| Value | Behavior |
| --- | --- |
| `allow-listed` (default) | Calls that still need you fail as tool errors |
| `deny` | Every intercepted call is denied |
| `yolo` | Same as `--mode yolo` when `--mode` is absent |

`chui trust allow|deny|status --cwd DIR` (or `/trust`) decides whether a project's
`.agents/` configuration, rules, skills, prompts and hooks load, with `.claude/`
compatibility. Command hooks have their own approvals. See
[modules/permissions](modules/permissions/README.md).

The first time `chui` opens a project with such files, it asks and saves the answer
for the Git root. It then asks about any new or changed command hooks. Your home
directory and its parents are never saved this way, because every project below
would inherit them; use `chui trust allow` there. `chui exec` never asks: it skips
undecided project content and warns.

## Extend

### Skills, prompts, context files and hooks

**Skills** are loaded from:

- `.agents/skills` and `.claude/skills` in your home directory
  and in trusted projects;
- the profile's `skills/`.

These roots are discovered by default; `[skills] disabled` leaves named skills out.
List skills with `chui skills list`, or select one with `/skills` in the TUI. `AGENTS.md` and the other context files are
described in [modules/context-files](modules/context-files/README.md).

**Prompts** are Markdown templates in the profile's `prompts/` and in trusted
projects' `.agents/prompts` and `.claude/commands`. Each file is a command named
after it; `/name text` sends the body with `$ARGUMENTS` replaced as a user message.
See [modules/prompts](modules/prompts/README.md).

**Hooks:** `chui hooks list` lists them and `chui hooks trust` approves command
hooks. Desktop clients edit only `hooks.json` files; a handler saved there is
approved, and handlers approved before stay so. A handler with `args` runs
`command` directly with those arguments instead of through `$SHELL -lc`. With
`"onFailure": "block"`, a `PreToolUse`, `UserPromptSubmit` or `PermissionRequest`
handler that fails to start, times out, exits non-zero or prints invalid output
blocks or denies; `Stop` and `PreCompact` handlers never block on failure.

### MCP

MCP supports stdio and Streamable HTTP servers: tools, resources and
elicitation. All of it goes through the permission gate.

```toml
[mcp_servers.local]
command = "/path/to/server"
args = []
env_vars = ["SERVICE_TOKEN"]     # passed through; beyond HOME, PATH and a few basics, nothing else is

[mcp_servers.remote]
url = "https://mcp.example/mcp"
tool_timeout_sec = 60
```

```sh
chui mcp list
chui mcp login remote [--scopes a,b] [--no-browser]   # browser OAuth with PKCE (or manual paste on remote hosts)
chui mcp logout remote
```

OAuth tokens are refreshed automatically and stored with mode 0600. Logout
deletes the local token but does not revoke it on the server. A static header
or `bearer_token_env_var` takes precedence over OAuth. For external runtimes
managed by `chui app-server`, Tiechui also runs an internal loopback MCP gateway
bound to each session; there is no public `chui mcp serve` command. See
[modules/mcp](modules/mcp/README.md).

## Sessions and diagnostics

- **Sessions.** They are append-only JSONL trees with branches.
  - Resuming restores messages and module state.
  - It does not restore session grants or the side chat.
  - The resume picker searches and previews. See [crates/tiechui-session](crates/tiechui-session/README.md).
- **`chui doctor`.** It is read-only and exits nonzero when it finds a problem. It checks:
  - installed binaries against the ownership record;
  - interrupted installs;
  - 0700 profile directories, and 0600 secret and token files and a
    `providers.toml` that holds an inline key;
  - config and grant shapes, and session versions.

  It never opens secret or token files and never prints credentials. Use `--prefix` and `--profile` to point it
  elsewhere. A binary built from source skips the install checks.
- **`chui home relocate`.** After moving `$TIECHUI_HOME` to a new path, run
  `chui home relocate --from OLD_DIR [--profile NEW_DIR] [--json]` to atomically
  rewrite absolute paths in session headers, encoded session directories,
  worktree registries, Bot group logs and rewind manifests while keeping file
  permissions intact.

## Develop

You need:

- Rust 1.95.0, Git, Python 3.10+ (standard library only), Node 25 (optional);
- `just`, `cargo-nextest`, `cargo-deny`, `lizard` 1.26.2 (or `uvx lizard@1.26.2 --version` once to cache it);
- `rg` for content-search tests.

Tests use no network and no real credentials.

```sh
cargo fetch --locked && cargo deny fetch    # once, before offline checks
just check     # fmt, clippy, complexity, nextest, deny, schema and TypeScript drift, packaging tests
just pty       # terminal emulator suite against a local mock provider
just pty resume approval                    # selected PTY cases
just session-model                          # seeded app-server session lifecycle model checker (default 10000 seeds)
```

- Each part of `check` is its own recipe: `fmt`, `lint`, `complexity`, `test`,
  `deny`, `schema-check`, `ts-check` and `packaging-check`.
- `just complexity` rejects functions above 9 unless `scripts/complexity-baseline.json`
  lists them. After simplifying or moving one, run `python3 -B scripts/complexity.py --update`.
- `just fmt` only checks; `cargo fmt --all` rewrites.
- On a small disk, set `CARGO_INCREMENTAL=0`.
- The PTY suite is described in [tests/pty](tests/pty/README.md).

**CI** (`.github/workflows/ci.yml`) runs `just check` with `NEXTEST_PROFILE=ci`
and `just pty --retries 1` on Linux and macOS. On Windows, it builds the
workspace (`--all-features`) and runs the full workspace nextest suite
(`--profile ci`) plus doc tests.

**Release** (`.github/workflows/release.yml`) runs on a `v*` tag that must match
the workspace version:

- it builds tarballs on native Linux x86_64 and aarch64 and macOS arm64 and x86_64 runners, and a zip for Windows x86_64;
- it attaches them and a combined `SHA256SUMS` to a **draft** release, which you publish by hand;
- the annotated tag message (`git tag -a v0.7.0 -F notes.md`) becomes the release notes;
- publishing the release runs `.github/workflows/npm.yml`, which publishes `@tiechui/cli`.

### Layout

| Path | Role |
| --- | --- |
| `crates/tiechui-protocol`, `tiechui-model` | Protocol events, app-server contracts and model types ([README](crates/tiechui-protocol/README.md)) |
| `crates/tiechui-core` | Session actor: turns, tool scheduling, queues, retry, replay, module lifecycle ([README](crates/tiechui-core/README.md)) |
| `crates/tiechui-providers` | Anthropic, OpenAI-compatible and Google Gemini wires ([README](crates/tiechui-providers/README.md)) |
| `crates/tiechui-config`, `tiechui-session` | Typed config, JSONL session store ([README](crates/tiechui-session/README.md)) |
| `crates/tiechui-runtime` | External agent runtime drivers (`codex`, `claude`, `agy` ACP), handoff, fork and rewind ([README](crates/tiechui-runtime/README.md)) |
| `crates/tiechui-workspace` | Workspace files, Git operations and commit graph, terminals, managed worktrees, Bots, Bot groups and unified tasks ([README](crates/tiechui-workspace/README.md)) |
| `crates/tiechui-exec`, `tiechui-tools` | Process execution, built-in tools |
| `crates/tiechui-tui`, `tiechui-cli` | Terminal UI (protocol only) ([README](crates/tiechui-tui/README.md)), CLI and `app-server` ([README](crates/tiechui-cli/README.md)) |
| `crates/tiechui-module-api` | Module API |
| `modules/` | editing, exec, permissions, ask, hooks, context-files, skills, prompts, mcp, context, rewind, btw, goal, loop, compaction, subagents, tool-search, ptc |
| `xtask/`, `scripts/`, `tests/` | Maintenance tasks, schema/TypeScript generators, packaging, PTY tests |

Features live in modules behind `tiechui-module-api`. The kernel carries no
feature policy or external runtime knowledge, and the TUI depends only on the
protocol. The session actor is described in
[crates/tiechui-core](crates/tiechui-core/README.md).

## Status

Tiechui is young and changes quickly; config and session formats may still
change before 1.0. Not yet supported:

- an OS sandbox;
- subscription logins;
- `chui mcp serve`;
- Homebrew.

## License

Tiechui is licensed under the [GNU Affero General Public License v3.0](LICENSE).
Contributions are welcome; see [CONTRIBUTING.md](CONTRIBUTING.md).
