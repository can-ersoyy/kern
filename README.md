# kern

**A self-contained multi-agent orchestrator with a terminal UI and a desktop window**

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
- **Parallel Edit Workers via Git Worktrees**: When a task decomposes into several independent file-editing subtasks, `kern` runs them concurrently in temporary git worktrees and merges their changes back into your workspace.

### Model Tiers (`cheap` / `mid` / `expensive` / `off`)

- Pattern-based tiers (`gemini-*-hydrogen*`, `gemini-*-carbon*`, `gemini-*-neon*`, `haiku`/`sonnet`/`opus`, `opencode/*free*`) automatically resolve against each CLI's live model list so newly released models are picked up without hand-editing IDs.
- Cycle tiers live with **`F4`**, **`/tier <name|off>`**, **`kern --tier <name>`**, or inside the **`F2`** Mode & Tier selector.

### Persistent Sessions & Context Continuity

- **Same-provider native resume**: Follow-up turns on the same provider resume that CLI's native session (`--resume` / `--session`) for full tool/file memory and prompt caching.
- **Cross-provider handoffs**: Switching providers (or recovering from an expired native session) seamlessly injects kern's SQLite-backed unified session context + modified workspace files.
- **`/compact` Checkpointing**: Summarizes older conversation turns into a compact SQLite checkpoint so long sessions and cross-provider handoffs stay fast and cheap.

### Parallel Agents

Run several tasks at once, on the same or different CLIs, while the main chat stays free.

1. Type a task and press **`Ctrl+P`** (or `/task claude:sonnet fix the flaky test`). Without a CLI, `kern` picks the provider running the fewest turns.
2. Each agent works in **its own git worktree**, started from your current files, including uncommitted and untracked ones.
3. Switch between agents with **`Alt+↑` / `Alt+↓`** or by clicking the sidebar. Typing into an agent's view sends a follow-up to the same CLI session.
4. **`Ctrl+G`** (`/merge`) applies the agent's changes to your files, unstaged. If they conflict with yours, nothing is touched.
5. **`/discard`** deletes the agent and its worktree. Unmerged work needs a second `/discard`.

Agents are saved across restarts. Quitting stops running agents but keeps their changes. Ignored files (such as `target/` or `node_modules/`) are not copied into worktrees, so an agent's first build there starts from scratch. Worktrees need git 2.40 or newer.

### Permissions & Safety

- **3 Permission Modes** (`Shift+Tab` or `/mode`):
  - **`PLAN`** (`ask`): Read-only across all providers.
  - **`CODE`** (`code`): Auto-approves edits. Claude's other tool requests appear as a dialog (`y` once, `a` for the session, `n` deny), queued when several agents ask at once.
  - **`YOLO`** (`yolo`): Full-auto, no prompts.
- Configurable `allowed_tools` and `sandbox` in `config.toml`.

### Terminal UI

- **Left**: agents with their status, sessions, and live limits per CLI.
- **Center**: the transcript with Markdown rendering, and the prompt box with history, `@file` and `/` completion, and queueing while busy.
- **Right**: subtask workers and the changed files of your workspace, or of the agent you are viewing. Open a file to see its diff.
- Mouse clicks work on the mode, tier and permission labels, sidebar rows, diffs, and Merge / Discard. `F3` hands the mouse back to the terminal for selecting text.

---

### Desktop Window

`kern gui` opens a native window drawn with GPUI. It shares sessions, agents, settings and commands with the terminal UI.

- Sidebar with parallel agents, saved sessions and provider limits
- Transcript blocks with Markdown and copy buttons, and a composer with `@file` and `/command` completion
- Changes panel with per-file diffs, and Merge / Discard for agents
- Command palette with `Ctrl+K`, model search with `Ctrl+O`

| Key | Action |
| --- | --- |
| `Enter` / `Shift+Enter` | Send / new line |
| `Ctrl+Enter` | Run the message on a parallel agent |
| `Alt+↑` `Alt+↓` | Switch between main chat and agents |
| `Ctrl+G` | Merge the viewed agent |
| `Shift+Tab` | Cycle permission mode |
| `Ctrl+N` / `Ctrl+,` | New session / settings |
| `Ctrl+B` / `Ctrl+J` | Toggle sidebar / changes panel |
| `Ctrl+Shift+C` | Copy the latest reply |
| `Esc` / `Ctrl+Q` | Close or stop / quit |

It needs Linux with Wayland and a Vulkan driver.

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

# Terminal UI only (much faster to build)
cargo build --release --no-default-features

# Optional: install to PATH
cp target/release/kern ~/.local/bin/kern
```

### First Run

```bash
# Inspect installed CLIs and generate ~/.config/kern/config.toml
kern init

# Launch in the current repository
kern
```

---

## CLI Usage

```bash
# Launch (auto-resumes the latest session for the current workspace)
kern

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
| `Ctrl+P` / `Ctrl+Enter`                  | Run the typed task on a new parallel agent                                          |
| `Alt+↑` / `Alt+↓`                      | Switch between the main chat and agents                                             |
| `Ctrl+G`                                   | Merge the viewed agent into your files                                              |
| `Ctrl+Y`                                   | Copy the last reply or the open diff                                                |
| `F2` / `Ctrl+O`                          | Open Mode, Tier & Model Selector                                                    |
| `F3`                                       | Toggle mouse capture vs. free terminal text selection                               |
| `F4`                                       | Cycle model tier (`off` -> `cheap` -> `mid` -> `expensive`)                 |
| `F5` / `F6`                              | Toggle Left (Sessions/Limits) / Right (Workers/Git) panes                           |
| `F7` / `z`                               | Zoom / expand Git Diff viewer                                                       |
| `F8`                                       | Open live `config.toml` editor (`Ctrl+S` save & reload, `Ctrl+E` `$EDITOR`) |
| `Shift+Tab`                                | Cycle permission mode (`PLAN` -> `CODE` -> `YOLO`)                            |
| `Tab`                                      | Cycle focus between panes (or accept `@file` / `/cmd` autocomplete)             |
| `Esc`                                      | Close popup or dialog / leave agent view / stop the run                             |
| `Shift+Enter` / `Alt+Enter` / `Ctrl+J` | Insert newline in prompt                                                            |

### Slash Commands

| Command                                                                                      | Description                                                    |
| -------------------------------------------------------------------------------------------- | -------------------------------------------------------------- |
| `/task [cli[:model]] <task>`, `/merge`, `/discard`, `/main`                          | Start, merge, delete, or leave a parallel agent                |
| `/clear-queue`                                                                             | Drop messages queued while busy                                |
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
