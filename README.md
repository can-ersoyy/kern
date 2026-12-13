# kern

**A self-contained, multi-agent orchestrator with a GPU-accelerated native desktop GUI ([GPUI](https://gpui.rs/)) and optional 3-pane TUI**

---

## Why `kern`?

Modern terminal coding agents are great individually, but using more than one quickly creates friction:

- **Fragmented sessions**: Switching from Claude Code to Antigravity or OpenCode means losing conversation context and re-explaining your codebase.
- **Rate limits & quotas**: Hitting a 5-hour or weekly quota cap mid-task forces you to manually copy-paste your work into another CLI.
- **No specialist routing**: Some tasks shine on Gemini's large-context exploration (`agy`), others on Claude's tool-heavy editing (`claude`), and quick/free tasks on `opencode` — yet each CLI locks you into its own ecosystem.
- **No unified diff or cost visibility**: Reviewing git changes, tracking spend across providers, and controlling model tiers or permissions requires juggling separate terminals and configs.

`kern` wraps the provider CLIs you already have installed and authenticated — **no extra API keys or proxy servers required** — and gives you a single persistent workspace, quota-aware routing, seamless cross-provider handoffs, parallel execution, and a responsive 3-pane terminal UI.

---

## Key Features

### Multi-Provider Orchestration

- **4 Execution Modes** (switch anytime with `F2` / `Ctrl+O` or slash commands):
  - **`MULTI`**: Quota-aware specialist routing (`claude` for implementation/debugging, `agy` for exploration/architecture, `opencode` as free/fallback) with automatic rate-limit failover and capability escalation.
  - **`COUNCIL`**: Queries all eligible providers in parallel on the same prompt and synthesizes consensus, differences, and a recommended answer.
  - **`PIPELINE`**: One specialist builds/implements, then a second provider automatically reviews the answer and live `git diff`.
  - **`SINGLE`**: Direct single-CLI wrapper with zero routing overhead.
- **Parallel Edit Workers via Git Worktrees**: When a task decomposes into multiple independent file-editing subtasks, `kern` runs them concurrently in isolated temporary git worktrees and merges their patches and new files back into your workspace.

### Model Tiers (`cheap` / `mid` / `expensive` / `off`)

- Pattern-based tiers (`gemini-*-hydrogen*`, `gemini-*-carbon*`, `gemini-*-neon*`, `haiku`/`sonnet`/`opus`, `opencode/*free*`) automatically resolve against each CLI's live model list so newly released models are picked up without hand-editing IDs.
- Cycle tiers live with **`F4`**, **`/tier <name|off>`**, **`kern --tier <name>`**, or inside the **`F2`** Mode & Tier selector.

### Persistent Sessions & Context Continuity

- **Same-provider native resume**: Follow-up turns on the same provider resume that CLI's native session (`--resume` / `--session`) for full tool/file memory and prompt caching.
- **Cross-provider handoffs**: Switching providers (or recovering from an expired native session) seamlessly injects kern's SQLite-backed unified session context + modified workspace files.
- **`/compact` Checkpointing**: Summarizes older conversation turns into a compact SQLite checkpoint so long sessions and cross-provider handoffs stay fast and cheap.

### Permissions & Safety

- **3 Clear Permission Modes** (`Shift+Tab` or `/mode`):
  - **`PLAN (read-only)`** (`ask`): Strictly read-only across all providers and enforces `read_only` on decomposed subtasks.
  - **`CODE (auto-edit)`** (`code`): Auto-approves edits; in TUI mode, Claude's bidirectional `stream-json` control protocol forwards live tool-approval prompts (`Allow once` / `Allow for session` / `Deny`) directly into `kern`.
  - **`YOLO (full-auto)`** (`yolo`): Full-auto execution without prompts.
- Configurable `allowed_tools` and `sandbox` flags in `config.toml`.

### Native GPUI Desktop GUI (+ `--tui` Fallback)

- **Default native window (`kern`)**: GPU-accelerated desktop app powered by GPUI with clickable Mode/Tier/Permission toolbars, native Wayland/X11 clipboard (`Copy` button on every reply & diff + `Ctrl+Y`/`Ctrl+V`), smooth mouse scrolling, live `@file` & `/` command autocomplete, VS Code-style Source Control Git panel, interactive Tool Permission dialogs, and a live `config.toml` editor.
- **Terminal fallback (`kern --tui`)**: Full 3-pane Ratatui TUI for SSH or headless terminal sessions.
- **Left Pane**: Scrollable **Sessions** list and live **Limits & Cost** panel (real-time `agy usage --json`, `opencode stats`, local SQLite ledger, cooldowns, and `[TIER]` indicators).
- **Center Pane**: Live per-worker streaming cards, multiline prompt composer with history (`↑`/`↓`), **`@file`** fuzzy autocomplete, **`/`** command dropdown, and prompt queueing while busy.
- **Right Pane**: Collapsible **Workers** activity list and a **VS Code-style Source Control Git panel** — browse changed/untracked files with `[M]`/`[A]`/`[D]`/`[?]` badges and `+add -del` stats, click any file to view its single-file diff, copy diffs, or step between files.
- **Live Config Editor (`Config` button / `F8` / `/config`)**: Edit `~/.config/kern/config.toml` directly inside `kern` with live TOML validation (`Ctrl+S`) and instant hot-reload of all settings.

---

## Installation & Setup

### Prerequisites

- Rust toolchain (`cargo`, `rustc`)
- At least one supported provider CLI installed and authenticated:
  - **Antigravity CLI**: `agy login`
  - **Claude Code**: `claude auth login`
  - **OpenCode**: `opencode auth login` (or built-in `opencode/*-free` models)

### Build from Source

```bash
git clone <repo-url> kern
cd kern
cargo build --release
# Optional: install to PATH
cp target/release/kern ~/.local/bin/kern
```

### First Run

```bash
# Inspect installed CLIs and generate ~/.config/kern/config.toml
kern init

# Launch the 3-pane TUI in the current repository
kern
```

---

## CLI Usage

```bash
# Launch native GPUI desktop app (auto-resumes latest session for current workspace)
kern

# Launch terminal UI instead (for SSH / headless terminals)
kern --tui

# Launch with specific routing mode, single target, or model tier
kern --routing council
kern --single claude:sonnet
kern --tier cheap

# Run a single prompt headlessly
kern run "Explain src/orchestrator/router.rs"
kern run -c "Now add unit tests for it"            # continue latest session
kern run --use agy --mode plan "Audit error handling"

# Manage sessions & inspect live provider quotas
kern sessions
kern resume [id-prefix-or-title]
kern limits [--tier cheap|mid|expensive]
kern setup
```

---

## Keybindings & Slash Commands

### Global Shortcuts

| Key                                          | Action                                                                              |
| -------------------------------------------- | ----------------------------------------------------------------------------------- |
| `F2` / `Ctrl+O`                          | Open Mode, Tier & Model Selector                                                    |
| `F3`                                       | Toggle mouse capture vs. free terminal text selection                               |
| `F4`                                       | Cycle model tier (`off` -> `cheap` -> `mid` -> `expensive`)                 |
| `F5` / `F6`                              | Toggle Left (Sessions/Limits) / Right (Workers/Git) panes                           |
| `F7` / `z`                               | Zoom / expand Git Diff viewer                                                       |
| `F8`                                       | Open live `config.toml` editor (`Ctrl+S` save & reload, `Ctrl+E` `$EDITOR`) |
| `Shift+Tab`                                | Cycle permission mode (`PLAN` -> `CODE` -> `YOLO`)                            |
| `Tab`                                      | Cycle focus between panes (or accept `@file` / `/cmd` autocomplete)             |
| `Esc`                                      | Stop active execution / close modal / return from file diff to file list            |
| `Shift+Enter` / `Alt+Enter` / `Ctrl+J` | Insert newline in prompt                                                            |

### Slash Commands

| Command                                                                                      | Description                                                    |
| -------------------------------------------------------------------------------------------- | -------------------------------------------------------------- |
| `/multi`, `/council`, `/pipeline`, `/single [cli[:model]]`                           | Switch execution mode                                          |
| `/tier <cheap\|mid\|expensive\|off>`, `/cheap`, `/mid`, `/expensive`                    | Restrict automatic model selection to a tier                   |
| `/mode [ask\|code\|yolo]`                                                                    | Open mode picker or set permission mode                        |
| `/use <cli[:model]\|auto>`                                                                  | Pin or clear manual provider/model override                    |
| `/effort <low\|medium\|high\|deep\|auto>`                                                      | Force reasoning effort level                                   |
| `/compact`                                                                                 | Summarize older session turns into a compact SQLite checkpoint |
| `/config` (`/options`, `/settings`)                                                    | Open live `config.toml` editor                               |
| `/diff`                                                                                    | Open zoomed Git Diff viewer                                    |
| `/new [title]`, `/resume <query>`, `/delete`                                           | Create, resume, or delete sessions                             |
| `/copy`, `/refresh`, `/mouse`, `/setup`, `/clear`, `/stop`, `/help`, `/quit` | Utilities                                                      |

---

## Configuration

`kern` loads `~/.config/kern/config.toml` and merges any project-local `.kern.toml` overrides on top (so a repository can override just `tier = "cheap"` or `default_mode = "ask"` without duplicating the rest of the config).

Press **`F8`** inside `kern` to inspect and edit every option live, including:

- `default_mode`, `routing_mode`, `tier`, `single_target`
- `[router]` (`primary`, `fallbacks`, `timeout_secs`, `fast_path`, `confirm_model_switch`, `confirm_expensive`, `confirm_multi_cli`)
- `[providers.<name>]` (`enabled`, `binary`, `default_model`, `daily_budget_usd`, `five_hour_token_cap`, `weekly_token_cap`, `min_remaining_fraction`, `server_url`)
- `[model_tiers.<tier>]` wildcard patterns per provider
- `allowed_tools`, `sandbox`, `parallel_worktrees`, `handoff_recent_turns`
