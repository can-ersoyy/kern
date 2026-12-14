# kern

**A self-contained multi-agent orchestrator for the terminal**

![kern in Council mode: claude, agy and opencode work on the same question in parallel](assets/kern-demo.gif)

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
3. Switch between agents with **`Alt+↑` / `Alt+↓`** or by clicking the sidebar. Typing into an agent's view sends a follow-up to the same CLI session. While the agent works, what you type reaches it as a btw message (see below).
4. **`Ctrl+G`** (`/merge`) applies the agent's changes to your files, unstaged. If they conflict with yours, nothing is touched.
5. **`/discard`** deletes the agent and its worktree. Unmerged work needs a second `/discard`.

Agents are saved across restarts. Quitting stops running agents but keeps their changes. Ignored files (such as `target/` or `node_modules/`) are not copied into worktrees, so an agent's first build there starts from scratch. Worktrees need git 2.40 or newer.

### Talking to Work in Progress

You don't have to wait for a turn to finish, or stop everything, to change course.

- **btw messages**: `/btw [agent|cli|all] <message>` sends a message to a running agent or worker. With no target, it goes to the agent on screen, to the worker picked with `Ctrl+T`, or to every worker of the current run.
  - **Claude** reads the message during its turn.
  - **agy** and **OpenCode** can't read messages mid-turn, so kern runs the message as a follow-up as soon as the turn ends. The transcript says which happened.
- **Pick a worker while a run streams**: `Ctrl+T` steps through the running workers of a council, pipeline or split task. Enter then sends a btw to the picked worker, and `Ctrl+X` stops only that worker. With no worker picked, Enter queues the message for after the run.
- **Stop one thing**: `Ctrl+X` or `/stop <agent|cli>` stops one worker or agent and lets the rest continue. A stopped council member is left out of the synthesis. A stopped build skips its review.
- **Clean stops**: kern asks the CLI to end the turn the way Ctrl+C would, so its session can be resumed and what it wrote so far is kept. A CLI that hasn't exited after a few seconds is ended. Stopping an agent a second time ends it at once.
- `Esc` still stops the whole main-chat run immediately.

### Hands Free Mode (voice to text)

Dictate a prompt instead of typing it.

- **Hold `Ctrl+Space`** to talk, then release to turn the speech into text. The text lands in the composer, and you press Enter to send it.
- **`/voice`** starts listening, and `/voice` again (or `Ctrl+Space`) stops and transcribes. Use it in terminals that can't report key release.
- While it listens, the composer's top border shows `● hands free · listening...` with an animated `...`. `Esc` cancels without transcribing.
- Speech is transcribed locally with [whisper.cpp](https://github.com/ggml-org/whisper.cpp). Audio never leaves your machine.

Setup:

1. Install a recorder: `pw-record` (pipewire), `parecord` (pulseaudio) or `arecord` (alsa-utils). kern picks the first one it finds.
2. Install whisper.cpp so that `whisper-cli` is on your PATH, and download a ggml model (for example `ggml-base.en.bin`).
3. Point kern at them in `config.toml`:

```toml
[voice]
model = "/home/you/models/ggml-base.en.bin"
# language = "auto"     # or e.g. "en"
# max_seconds = 60      # longer clips are transcribed automatically
# recorder = "arecord" # force a specific recorder
# whisper_bin = "whisper-cli"
```

If something is missing, the status line says what to install and kern keeps running.

### Permissions & Safety

- **3 Permission Modes** (`Shift+Tab` or `/mode`):
  - **`PLAN`** (`ask`): Read-only across all providers. When the agent offers choices (a plan's options, or a question it asks), a picker opens: `↑`/`↓` or a number to choose, `Enter` to send it, `Esc` to type your own reply instead. Claude asks its questions and plan approval (`ExitPlanMode`) the same way; approving the plan lets its edits run through the usual dialog.
  - **`CODE`** (`code`): Auto-approves edits. Claude's other tool requests appear as a dialog (`y` once, `a` for the session, `n` deny), queued when several agents ask at once.
  - **`YOLO`** (`yolo`): Full-auto, no prompts.
- Configurable `allowed_tools` and `sandbox` in `config.toml`.

### Terminal UI

- **Left**: agents with their status, sessions, and usage per CLI. Each CLI gets two bars, its 5-hour limit and its weekly limit, with the percentage left and the time until it resets. When a CLI reports several limits for one window (agy has one per model family), the bar shows the tightest. When no limit is known, the bar is dotted and shows the tokens kern spent in that window. Claude's limits are read from what it reports during turns. The limits refresh every 30 seconds while something runs, every 2 minutes otherwise, and after each turn.
- **Center**: the transcript with Markdown rendering, and the prompt box with history, `@file` and `/` completion, and queueing while busy.
- **Right**: subtask workers and the changed files of your workspace, or of the agent you are viewing. Open a file to see its diff.
- Mouse clicks work on the mode, tier and permission labels, sidebar rows, diffs, and Merge / Discard. Drag over the transcript to select text: it is copied when you let go (through `wl-copy`, `xclip`, `xsel` or `pbcopy`, else through the terminal). `F3` hands the mouse back to the terminal entirely.

### Asking How to Use kern

Type **`/help <question>`**, for example `/help how do I merge an agent?`. This guide is built into the app, and an inexpensive model answers from it, read-only. `/help` on its own lists the shortcuts without calling a model.

---

## Installation & Setup

### Prerequisites

- At least one supported provider CLI installed and authenticated:
  - **Antigravity CLI**: `agy login`
  - **Claude Code**: `claude auth login`
  - **OpenCode**: `opencode auth login` (or built-in `opencode/*-free` models)

### Download a Binary

Prebuilt binaries are on the [Releases](https://github.com/can-ersoyy/kern/releases) page: Linux (x86_64, ARM64; static, any distro), macOS (Intel, Apple Silicon) and Windows (x86_64, untested). Unpack the archive and put `kern` on your `PATH`:

```bash
tar -xzf kern-v*-x86_64-unknown-linux-musl.tar.gz
install -m 755 kern-v*/kern ~/.local/bin/
```

On macOS, if Gatekeeper blocks the unsigned binary: `xattr -d com.apple.quarantine ~/.local/bin/kern`.

### Install with Cargo

Needs a Rust toolchain on the machine (`cargo` and `rustc`, e.g. via [rustup](https://rustup.rs)). Installs straight from GitHub, no clone needed:

```bash
cargo install --git https://github.com/can-ersoyy/kern
```

The binary lands in `~/.cargo/bin/kern`, so make sure `~/.cargo/bin` is on your `PATH`. To update later, rerun the same command with `--force`.

### Build from Source

Needs a Rust toolchain (`cargo`, `rustc`).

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
| `Ctrl+T`                                   | Pick the running worker that Enter (btw) and `Ctrl+X` aim at                        |
| `Ctrl+X`                                   | Stop only the picked worker, or the agent on screen                                 |
| `Ctrl+Y`                                   | Copy the last reply or the open diff                                                |
| `F2` / `Ctrl+O`                          | Open Mode, Tier & Model Selector                                                    |
| `F3`                                       | Toggle mouse capture vs. free terminal text selection                               |
| `F4`                                       | Cycle model tier (`off` -> `cheap` -> `mid` -> `expensive`)                 |
| `F5` / `F6`                              | Toggle Left (Sessions/Limits) / Right (Workers/Git) panes                           |
| `F7` / `z`                               | Zoom / expand Git Diff viewer                                                       |
| `F8`                                       | Open live `config.toml` editor (`Ctrl+S` save & reload, `Ctrl+E` `$EDITOR`) |
| `Shift+Tab`                                | Cycle permission mode (`PLAN` -> `CODE` -> `YOLO`)                            |
| `Tab`                                      | Cycle focus between panes (or accept `@file` / `/cmd` autocomplete)             |
| `Esc`                                      | Close popup or dialog / stop or leave the agent on screen / stop the whole run      |
| `Shift+Enter` / `Alt+Enter` / `Ctrl+J` | Insert newline in prompt                                                            |

### Slash Commands

| Command                                                                                      | Description                                                    |
| -------------------------------------------------------------------------------------------- | -------------------------------------------------------------- |
| `/task [cli[:model]] <task>`, `/merge`, `/discard`, `/main`                          | Start, merge, delete, or leave a parallel agent                |
| `/btw [agent\|cli\|all] <message>`                                                          | Send a message to running work without stopping it             |
| `/stop [agent\|cli]`                                                                        | Stop the whole run, or only the named worker or agent          |
| `/clear-queue`                                                                             | Drop messages queued while busy                                |
| `/voice`                                                                                    | Toggle hands free mode: speak, then `/voice` again to add the text to the composer |
| `/multi`, `/council`, `/pipeline`, `/single [cli[:model]]`                           | Switch execution mode                                          |
| `/tier <cheap\|mid\|expensive\|off>`, `/cheap`, `/mid`, `/expensive`                    | Restrict automatic model selection to a tier                   |
| `/mode [ask\|code\|yolo]`                                                                    | Open mode picker or set permission mode                        |
| `/use <cli[:model]\|auto>`                                                                  | Pin or clear manual provider/model override                    |
| `/effort <low\|medium\|high\|deep\|auto>`                                                      | Force reasoning effort level                                   |
| `/compact`                                                                                 | Summarize older session turns into a compact SQLite checkpoint |
| `/config` (`/options`, `/settings`)                                                    | Open live `config.toml` editor                               |
| `/diff`                                                                                    | Open zoomed Git Diff viewer                                    |
| `/new [title]`, `/resume <query>`, `/delete`                                           | Create, resume, or delete sessions                             |
| `/copy`, `/refresh`, `/mouse`, `/setup`, `/clear`, `/help`, `/quit`          | Utilities                                                      |

---

## Configuration

`kern` loads `~/.config/kern/config.toml` and merges any project-local `.kern.toml` overrides on top (so a repository can override just `tier = "cheap"` or `default_mode = "ask"` without duplicating the rest of the config).

Press **`F8`** inside `kern` to inspect and edit every option live, including:

- `default_mode`, `routing_mode`, `tier`, `single_target`
- `[router]` (`primary`, `fallbacks`, `timeout_secs`, `fast_path`, `confirm_model_switch`, `confirm_expensive`, `confirm_multi_cli`)
- `[providers.<name>]` (`enabled`, `binary`, `default_model`, `daily_budget_usd`, `five_hour_token_cap`, `weekly_token_cap`, `min_remaining_fraction`, `server_url`)
- `[model_tiers.<tier>]` wildcard patterns per provider
- `allowed_tools`, `sandbox`, `parallel_worktrees`, `handoff_recent_turns`
