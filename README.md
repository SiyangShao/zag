# zag

**English** · [简体中文](README.zh-CN.md)

A thin multi-agent workbench on [zellij](https://zellij.dev). In a git repo, run `zag`: you get a
**boss** agent (Claude Code) that splits your task, dispatches **workers** (Claude Code or
Antigravity `agy`) into their own git worktrees, reviews their changes, merges them into your
working tree (uncommitted) and reports the final result.

You only talk to the boss. If you care how each agent works, open your own zellij panes instead.

## Principles

- **Native first.** Everything goes through zellij: panes, tabs, its agent status (OSC 7501),
  and a zellij plugin. No hooks, no daemon, nothing written into any agent's config files.
- **Agents stay interactive.** Workers keep their context, so review feedback lands on an agent
  that remembers what it did.
- **You own the commit.** zag never commits; merged work sits uncommitted in your checkout.

## How it works

```
 tab zag:<repo>                 tab zag-workers:<repo> (background)
┌──────────────────┐            ┌──────────────────┐
│ boss (claude)    │  zag new   │ worker a (claude)│  each in <repo>.wt/<name>
│                  │ ─────────▶ │ worker b (agy)   │  stacked panes
└──────────────────┘            └──────────────────┘
          ▲                               │
          │   zag plugin (inside zellij)  │
          └──── watches every pane's status, types messages in when idle ──┘
```

- **worker → boss:** before ending each turn a worker writes `.zag-report.md` in its worktree
  (`done` or `ask` on the first line). When the plugin sees the worker stop, it tells the boss.
- **stuck workers:** if a worker is blocked on a confirmation prompt, errors or exits, the
  plugin tells the boss.
- **boss → worker:** `zag send`; the plugin types it in once the worker is idle.
- **review & merge:** the boss runs `zag diff`, then `zag merge` (3-way-applies the change to your
  checkout, uncommitted, alongside your own uncommitted work; your index is left alone, and on a
  conflict nothing is changed) and `zag rm` (closes the worker, deletes its worktree and branch).

## Install

Needs zellij ≥ 0.46.1, Rust with the `wasm32-wasip1` target
(Fedora: `dnf install rust-std-static-wasm32-wasip1`), and the agent CLIs (`claude`, optionally `agy`).

```sh
./build.sh          # builds the plugin, then installs zag into ~/.cargo/bin
```

The first time zag loads its plugin, zellij asks you to grant it permissions in a floating pane:
read pane state, receive `zag` commands, and type into agent panes.

## Commands

| Command | |
|---|---|
| `zag` | open the boss tab for the current repo (starts a zellij session if you are not in one) |
| `zag new <name> --agent claude\|agy "<task>"` | start a worker (the boss does this) |
| `zag send --to <name> "<message>"` | message an agent; delivered when it is idle |
| `zag ls` | agents and their live status |
| `zag diff <name>` | a worker's whole change since dispatch, including new files |
| `zag merge <name>` | apply a worker's change to your checkout, uncommitted |
| `zag rm <name> [--force]` | close a worker, delete its worktree and branch |

## Layout on disk

- `plugin/` — the zellij plugin (wasm); embedded in the `zag` binary and written to
  `~/.local/share/zag/zag-plugin.wasm` when used.
- `~/.local/state/zag/<session>/panes/` — which pane is which agent, and each worker's worktree
  and base commit (needed for diff/merge/rm).

The only agent-specific flag zag passes: `agy --settings '{"trustedWorkspaces":[<worktree>]}'`,
which trusts the new worktree for that session only (nothing is saved).
