# zag

[English](README.md) · **简体中文**

一个架在 [zellij](https://zellij.dev) 上的极薄多 agent 工作台。在 git 仓库里运行 `zag`：你会得到一个
**boss** agent（Claude Code），它把你的任务拆开，派给若干 **worker**（Claude Code 或 Antigravity `agy`），
每个 worker 在自己的 git worktree 里干活；boss 审查它们的改动，合并到你的工作区（不提交），最后向你汇报结果。

你只跟 boss 说话。如果你关心每个 agent 具体怎么干，那就自己开几个 zellij 窗口，不需要 zag。

## 原则

- **原生优先。** 一切都通过 zellij 完成：pane、tab、zellij 读到的 agent 状态（OSC 7501），以及一个 zellij 插件。
  不用 hook，没有常驻进程，不往任何 agent 的配置文件里写东西。
- **agent 保持交互式。** worker 一直保留上下文，审查后要它返工时，它记得自己做过什么。
- **提交由你来做。** zag 从不提交；合并进来的改动以未提交状态留在你的工作区。

## 工作方式

```
 tab zag:<仓库>                  tab zag-workers:<仓库>（后台）
┌──────────────────┐            ┌──────────────────┐
│ boss（claude）    │  zag new   │ worker a（claude）│  各自在 <仓库>.wt/<名字>
│                  │ ─────────▶ │ worker b（agy）   │  叠放的 pane
└──────────────────┘            └──────────────────┘
          ▲                               │
          │    zag 插件（跑在 zellij 里）   │
          └── 盯着每个 pane 的状态，等对方空闲时把消息打进去 ──┘
```

- **worker → boss：** worker 每次结束一轮之前，在自己的 worktree 里写 `.zag-report.md`（第一行 `done` 或 `ask`）。
  插件看到 worker 停下，就通知 boss 去读报告。
- **worker 卡住：** worker 卡在确认框、报错或退出时，插件通知 boss。
- **boss → worker：** `zag send`；插件等 worker 空闲时把消息打进去。
- **审查与合并：** boss 用 `zag diff` 审查，然后 `zag merge`（把改动应用到你的工作区，不提交）
  和 `zag rm`（关掉 worker，删除它的 worktree 和分支）。

## 安装

需要 zellij ≥ 0.46.1、带 `wasm32-wasip1` 目标的 Rust（Fedora：`dnf install rust-std-static-wasm32-wasip1`），
以及 agent 命令行工具（`claude`，可选 `agy`）。

```sh
./build.sh          # 先编译插件，再把 zag 安装到 ~/.cargo/bin
```

zag 第一次加载插件时，zellij 会在一个浮动窗口里请你授权：读取 pane 状态、接收 `zag` 命令、往 agent pane 里输入。
只需授权一次。

## 命令

| 命令 | |
|---|---|
| `zag` | 为当前仓库打开 boss tab（不在 zellij 里时会新建一个 session） |
| `zag new <名字> --agent claude\|agy "<任务>"` | 启动一个 worker（通常由 boss 调用） |
| `zag send --to <名字> "<消息>"` | 给 agent 发消息；对方空闲时送达 |
| `zag ls` | 列出 agent 及其实时状态 |
| `zag diff <名字>` | worker 自派发以来的全部改动，包括新文件 |
| `zag merge <名字>` | 把 worker 的改动应用到你的工作区，不提交 |
| `zag rm <名字> [--force]` | 关掉 worker，删除它的 worktree 和分支 |

## 磁盘上的文件

- `plugin/`：zellij 插件（wasm）；打包在 `zag` 二进制里，使用时写到 `~/.local/share/zag/zag-plugin.wasm`。
- `~/.local/state/zag/<session>/panes/`：哪个 pane 是哪个 agent，以及每个 worker 的 worktree 和派发时的基准提交
  （diff / merge / rm 要用）。

zag 唯一传给 agent 的特定参数：`agy --settings '{"trustedWorkspaces":[<worktree>]}'`，
只在本次会话里信任新建的 worktree，不保存任何东西。
