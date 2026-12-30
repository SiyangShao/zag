# zag

**English** · [简体中文](README.zh-CN.md)

zag is a multi-agent workbench for [Zellij](https://zellij.dev). Run `zag` in a Git repo
and give your task to the **boss**. It dispatches **workers** into separate Git worktrees,
reviews their patches and merges the results into your checkout for you to commit.

The boss defaults to Codex. Each agent can run Codex, Antigravity (`agy`) or Claude Code
with its own model and effort settings. You can follow the work in the Zellij panes or
stay in the boss tab for the final report.

## Principles

- **Native first.** Everything goes through zellij: panes, tabs, its agent status (OSC 7501),
  and a zellij plugin. No hooks or daemon. zag leaves the agent's global defaults alone.
- **Agents stay interactive.** Workers keep their context, so review feedback lands on an agent
  that remembers what it did.
- **You own the commit.** zag never commits, so merged work sits uncommitted in your checkout.
  When you authorize a commit or amend, zag asks Codex to include
  `Co-authored-by: Codex <noreply@openai.com>` once unless explicit user or repository attribution
  rules take precedence. `zag merge` discards worker commit messages, so attribution follows the
  agent making the final commit. Manual commits, agy and Claude keep their usual behavior.
- **The boss can answer permission prompts for you.** Workers run in their CLI's auto permission
  mode. When one still stops at a prompt, the boss reads it and approves it once, denies it, or
  hands it to you (`approvals = "boss"`, the default), or leaves every prompt to you
  (`approvals = "user"`). zag only ever picks "yes, this once" or cancel, never an "always allow".

## How it works

```
 tab zag:<repo>                 tab zag-workers:<repo> (background)
┌──────────────────┐            ┌──────────────────┐
│ boss (codex)     │  zag new   │ worker a (codex) │  each in <repo>.wt/<name>
│                  │ ─────────▶ │ worker b (agy)   │  stacked panes
└──────────────────┘            └──────────────────┘
          ▲                               │
          │   zag plugin (inside zellij)  │
          └──── watches every pane's status, types messages in when idle ──┘
```

The default prompt asks the boss to start workers for independent tasks as soon as it identifies
them. Several Codex workers can tackle hard problems while several `agy` Helium workers handle
straightforward changes and tests. The boss assigns a stronger model to review each patch before
merging. You can specify the team size, models and division of work, or ask the boss to work alone.

- **worker → boss:** before ending each turn a worker writes `.zag-report.md` in its worktree
  (`done` or `ask` on the first line). When the plugin sees the worker stop, it tells the boss.
- **stuck workers:** if a worker is blocked on a confirmation prompt, errors or exits, the
  plugin tells the boss. For a prompt the boss runs `zag screen` to see it, then `zag approve`
  or `zag deny`, or asks you to answer it in the workers tab.
- **boss → worker:** the boss runs `zag send`, and the plugin types it in once the worker is idle.
- **Review and merge.** The boss reviews `zag diff` and runs `zag merge` to apply the worker's
  changes alongside yours. The three-way merge checks for conflicts in a temporary index.
  A conflict leaves your checkout untouched. After a successful merge, `zag rm` closes the
  worker and removes its worktree and branch.

## Install

Use Zellij 0.46.x (0.46.1 or later in that series), Git, Rust with the `wasm32-wasip1`
target and the agent CLIs you plan to run (`codex` by default, optionally `agy` and `claude`).
On Fedora you can install the Rust target with `dnf install rust-std-static-wasm32-wasip1`.
See [Checking a Zellij update](#checking-a-zellij-update) for the tested versions.

```sh
./build.sh          # builds the plugin, then installs zag into ~/.cargo/bin
```

### First run

**Use zag in trusted checkouts.** Review any existing `.zag/config.toml` first. Project settings
take precedence over user settings, including which environment variables to forward and which CLI
arguments to use, and Codex receives project trust for the launch.

1. Make sure `~/.cargo/bin` is on your `PATH`. Run `zag profiles` to check the active profiles
   and forwarded variable names. See [Configuration](#configuration) to change models, enable
   Claude or forward proxy settings.
2. Run `zag` in your Git repo. Inside Zellij this opens a `zag:<repo>` tab. Outside Zellij
   it creates or reattaches to the `zag-<repo>` session.
3. On first use, press `y` in the floating permission prompt to let the plugin read pane state,
   receive `zag` commands and type into agent panes.
4. Talk to the boss in `zag:<repo>`. To check progress, run `zag ls` from another pane or open
   the `zag-workers:<repo>` tab once workers start.

## Commands

| Command | Description |
|---|---|
| `zag [up] [-p <profile>] [--agent A] [--model M] [--effort E] [--no-focus]` | open the boss tab for the current repo (creates or reattaches to a session outside Zellij). A second boss in the same session is named `boss-<repo>` |
| `zag new <name> [-p <profile>] [--agent A] [--model M] [--effort E] [--base <ref>] "<task>"` | start a worker (the boss does this) |
| `zag send --to <name> "<message>"` | message an agent, delivered when it is idle |
| `zag ls` | agents, the profile / agent / model / effort each runs, and their live status |
| `zag profiles` | effective profiles, their sources and the active `pass_env` list |
| `zag config init [--project]` | write the built-in defaults to the user config (or the repo's `.zag/config.toml`) to edit |
| `zag diff <name>` | changes since the worker’s base commit, including new files |
| `zag merge <name>` | apply a worker's change to your checkout, uncommitted |
| `zag rm <name> [--force]` | close a worker, delete its worktree and branch |
| `zag screen <name> [--full]` | print what an agent's pane shows now (`--full`: with scrollback) |
| `zag approve <name> "<fragment>"` | approve a worker's confirmation prompt once (types `1`), only if the plugin sees it blocked, the screen shows a codex / agy / claude prompt, and that prompt contains `<fragment>` |
| `zag deny <name> ["<message>"]` | cancel a worker's confirmation prompt (Esc), then queue the message for it |

### Review, cleanup and paused delivery

`zag diff` reads the working copy through a private Git index. It excludes `.zag-report.md`
and ignored untracked files. Handle submodules and embedded repositories separately.
Their changes can show up in `zag diff`, but `zag merge` cannot transfer their contents.

`zag rm` checks for unmerged changes before closing the pane and again after shutdown.
If the worker edits a file on exit, its worktree and record remain available for
`zag diff` and `zag merge`. The exit check covers the direct worker process when its PID
is recorded. Older records may lack a PID, and independent background jobs can outlive it.

Use `--force` only to discard work. Even with `--force`, `zag rm` refuses to remove a
locked worktree or one that switched off its expected branch.

If `zag ls` shows `paused`, the pane changed state after a paste. zag cancelled Enter
and held back later messages. Inspect the input in that pane, clear or edit it as needed,
and start a new turn manually to resume delivery.

## Configuration

To customize settings, copy [config.example.toml](config.example.toml) to
`~/.config/zag/config.toml` or `<main checkout>/.zag/config.toml`, or run
`zag config init [--project]`. Run `zag profiles` to check the merged settings before launching a
new pane.

A **profile** names an agent CLI (`codex`, `agy` or `claude`) and, optionally, a model, an effort,
extra launch arguments and a note for the boss on what to use it for. The boss starts with the
`boss` profile. `zag new` uses `-p <profile>`, or falls back to the `worker` profile.

```toml
boss = "astra"       # profile the boss runs with
worker = "astra"     # profile for `zag new` without -p
agents = ["codex", "agy"]  # agent CLIs zag may start (add "claude" to enable it)
pass_env = ["PATH", "EDITOR", "VISUAL"]
approvals = "boss"   # who answers workers' permission prompts: "boss" (may hand one to you) | "user"
clone = "auto"       # CoW-clone gitignored entries into new worktrees: "auto" | "off"
clone_exclude = [".env", ".env.*", "*.pem", "*.key", "*.tfstate", "*.tfstate.*"]

[profiles.astra]
agent = "codex"      # codex | agy | claude
model = "gpt-6.3-astra"  # optional --model (omitted uses the CLI's own default)
effort = "high"      # optional --effort, named profile on Codex (omitted uses the CLI's own default)
args = []            # optional extra launch arguments, appended as they are
use_for = "..."      # optional note shown to the boss
```

Layers override earlier ones in order: built-in defaults (`src/default-config.toml`) <
`~/.config/zag/config.toml` (`$XDG_CONFIG_HOME`) < `<main checkout>/.zag/config.toml` <
command-line flags. A `[profiles.X]` in a later layer with no `agent` or the same agent overrides
field by field (`args` as a whole, `""` clears a field). With another agent it replaces the
profile. On the command line, `--agent`, `--model` and `--effort` override single fields of the
chosen profile. Changing the agent with `--agent` drops the profile's model, effort and args, and
switching from another agent to Codex picks up `astra`'s model and effort if `astra` is still a
Codex profile. Selecting the same agent keeps the chosen profile's settings, and `--model ""` or
`--effort ""` omits that flag.

**`agents`** lists the agent CLIs zag may start, and a later layer replaces the list whole. A
profile whose agent is not listed is disabled: `zag profiles` marks it, the boss is not told about
it, and starting it is an error. Claude is disabled by default. To enable it, set
`agents = ["codex", "agy", "claude"]`. If an older config selects `opus`, enable Claude or change
the default to `astra`. An explicit `-p astra` overrides a disabled default.

Both roles default to `astra` (Codex). The built-in `agy` profiles are `carbon` for design
evaluation and review, `neon` for investigation and reproduction, and `helium` for simple
implementation and tests, in decreasing cost order (`carbon > neon > helium`). `opus` (claude,
disabled) implements and reviews. The `claude` (disabled) and `agy` profiles pass no model flags
so they use your CLIs' own defaults. zag does not check model or effort names. Models and efforts
are set only by launch flags because `/model` and `/effort` inside a session rewrite the CLI's
global settings, which parallel agents would fight over.

### Environment variables

`pass_env` lists variables to forward from the process launching each pane. A boss gets
values from `zag`, a worker from `zag new`. The defaults are `PATH`, `EDITOR` and `VISUAL`.
For example, to forward proxy settings, add this at the top of `~/.config/zag/config.toml`.

```toml
pass_env = ["PATH", "EDITOR", "VISUAL", "HTTPS_PROXY", "NO_PROXY"]
```

Later layers replace the list. Use `[]` to turn off optional forwarding. List exact names
and keep credentials out of the file. `zag profiles` shows the effective list. Values travel
through a one-shot local Unix socket and stay out of pane command lines.

zag also carries over `HOME`, `XDG_CONFIG_HOME`, `XDG_STATE_HOME`, `XDG_DATA_HOME` and
`CODEX_HOME`. It keeps `XDG_CACHE_HOME` for Zellij session lookup and basic terminal, locale,
desktop and SSH agent settings from the pane, sets `PWD` to the actual working directory, and
drops parent agent session IDs and Git checkout overrides. This controls the agent's launch
environment. Shell startup files can still set variables. Open a fresh pane with zag to apply
changes, since reattaching leaves running processes unchanged.

### Worktree CoW cloning

`zag new` always creates the worktree with plain `git worktree add`, so tracked files match the
base commit exactly and submodules, hooks, LFS, etc. behave natively.

- **`clone = "auto"` (default):** CoW-clones gitignored entries from the main checkout (e.g.
  `target/`, `node_modules/`, listed by `git ls-files -o -i --directory`), only copying entries
  that are also ignored by the worker's `.gitignore` and do not already exist there.
- **Exclusions:** entries matching `clone_exclude` (default above) are skipped. Limitation: if an
  entire directory is ignored, files inside it (e.g. `local/.env`) cannot be excluded individually.
- **Incremental builds:** for tracked files in the main checkout that match base, the worker's
  copy gets the main checkout's mtime, so builds hit the cache immediately while changed files
  recompile normally. Each worker gets its own copy, so parallel builds do not contend or overwrite
  each other.
- **Filesystems:** requires reflink on Linux (XFS with `reflink=1`, btrfs, bcachefs, ZFS 2.2+ with
  block cloning) or APFS on macOS. If unsupported, zag prints a note and starts the worker without
  caches. Time scales with the number of copied files.
- **Where it helps:** most useful for Rust (reuses compiled dependencies), JS/TS (`node_modules`,
  incremental outputs), and relative-path Make/Ninja. Limited for CMake/Meson build dirs and Python
  venvs, which hardcode the main checkout's absolute path.
- **Off & cleanup:** `clone = "off"` copies nothing. `zag diff` and `zag merge` still exclude
  gitignored files. `zag rm` can remove read-only cloned cache directories.

### Several models on one task

Each worker has its own profile, so one task can run on several models at once. The boss sees
every profile's `use_for` and picks, or you can ask for it directly, e.g. "have `carbon` and
`neon --effort low` both try this, merge the better one". Common patterns are sending the same
task to several profiles and keeping the best diff, splitting work by role (a strong model designs
while cheaper ones implement or test), or having one profile write and another review the first
worker's `zag diff`. A worker started with `--base zag/<other>` sees only that worker's commits,
not its uncommitted changes.

## Layout on disk

- `plugin/` — the zellij plugin (wasm), embedded in the `zag` binary and written to
  `~/.local/share/zag/zag-plugin.wasm` when used.
- `~/.local/state/zag/<session>/panes/` — which pane is which agent, its profile, and each worker's
  worktree and base commit (needed for diff/merge/rm).
- `~/.local/state/zag/<session>/prompts/<pane>/GEMINI.md` — zag's rules for an `agy` pane, loaded
  into its system instructions via `--add-dir`. Overwritten on launch and removed with the worker
  by `zag rm` (nothing is written to `~/.gemini` or the repo).
- `~/.config/zag/config.toml` — your config, if any. `zag config init` writes the defaults there.
- `<main checkout>/.zag/config.toml` — the repo's config, if any. `zag config init --project`
  writes it and `.zag/.gitignore` (`*`), touching no file the repo already has. zag never creates
  `.zag/` otherwise.
- `$CODEX_HOME/zag-effort-<level>.config.toml` — selected Codex effort file (default directory
  `~/.codex`), created on demand.

### Agent launch flags

By default, zag launches Codex with `--no-daemon` and `--approve-for-me` for automatic review with a
workspace-write sandbox. It uses per-launch `-c` settings for developer instructions, project
trust and the startup update check.

For `effort = "high"`, zag selects `--profile zag-effort-high`. It creates
`$CODEX_HOME/zag-effort-high.config.toml` on first use (default directory `~/.codex`).
Each effort has its own file. If Codex saves a model or a different effort there, zag atomically
replaces the file on the next launch, restoring `model_reasoning_effort = "high"`, removing
`model` and keeping `tui` and `notice` settings. If the file contains other top-level settings,
zag reports an error and leaves it untouched. zag never edits the global `config.toml`.
A project config can override the effort in a Codex profile.

If `args` already selects a Codex profile, zag leaves its permission policy in place
and uses the legacy `-c` effort override when an effort is set.
Custom permission arguments such as `args = ['-c', 'approvals_reviewer="user"']` also keep
the legacy permission flags so the requested settings take effect. Codex may show a
deprecation warning in these cases.

For `agy`, `--add-dir` is used in two ways—always pointing at
`~/.local/state/zag/<session>/prompts/<pane>/` so agy loads `GEMINI.md` into its system
instructions, and for workers also pointing at the main repo's `.git` common dir so `git` works
inside the linked-worktree sandbox without exposing the main checkout. `--settings` grants
session-only `trustedWorkspaces` for those directories (nothing is saved), and for an agy boss also
sets `permissions.allow` for `command(zag)` and `command(<zag path>)` so `zag` can run outside the
sandbox without a confirmation prompt.

## Checking a Zellij update

Isolated tests passed on Cargo builds of Zellij 0.46.1 and 0.46.2, including
plugin permission recovery. Zellij 0.47 has not been verified yet. See the
[upstream source notes](docs/zellij.md) for the integration points to review when evaluating a
newer release.

To test an installed Zellij binary without installing zag, run these commands from the repo root.

```sh
cargo build --release --target wasm32-wasip1 --manifest-path plugin/Cargo.toml
cargo build
cargo test
cargo test --manifest-path plugin/Cargo.toml
python3 tests/zellij_smoke.py
```

The optional smoke test opens a private Zellij session in a temporary directory with its own
home, sockets, permission cache and Git checkout. It answers the test plugin's first permission
prompt in that session, runs a fake agent, checks OSC 7501 status and message delivery, and
verifies that a file written on SIGHUP survives cleanup.
