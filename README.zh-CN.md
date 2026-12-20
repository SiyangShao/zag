# zag

[English](README.md) · **简体中文**

一个架在 [zellij](https://zellij.dev) 上的极薄多 agent 工作台。在 git 仓库里运行 `zag`：你会得到一个
**boss** agent（Claude Code 或 Antigravity `agy`），它把你的任务拆开，派给若干 **worker**（Claude Code 或 `agy`，模型和推理强度由你配置的 profile 决定），
每个 worker 在自己的 git worktree 里干活；boss 审查它们的改动，合并到你的工作区（不提交），最后向你汇报结果。

你只跟 boss 说话。如果你关心每个 agent 具体怎么干，那就自己开几个 zellij 窗口，不需要 zag。

## 原则

- **原生优先。** 一切都通过 zellij 完成：pane、tab、zellij 读到的 agent 状态（OSC 7501），以及一个 zellij 插件。
  不用 hook，没有常驻进程，不往任何 agent 的配置文件里写东西。
- **agent 保持交互式。** worker 一直保留上下文，审查后要它返工时，它记得自己做过什么。
- **提交由你来做。** zag 从不提交；合并进来的改动以未提交状态留在你的工作区。
- **boss 可以替你回答确认框。** worker 以 CLI 的自动权限模式运行；仍然停在权限确认框上时，boss 看清内容后
  批准一次、拒绝，或交给你（`approvals = "boss"`，默认）；也可以设成全部由你处理（`approvals = "user"`）。
  zag 只会选“只批准这一次”或取消，从不选“总是允许”。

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
- **worker 卡住：** worker 卡在确认框、报错或退出时，插件通知 boss。确认框由 boss 用 `zag screen` 查看，
  再 `zag approve` 或 `zag deny`，或者请你去 workers tab 里处理。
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
| `zag [up] [-p <profile>] [--agent A] [--model M] [--effort E] [--no-focus]` | 为当前仓库打开 boss tab（不在 zellij 里时会新建一个 session）；同一 session 里的第二个 boss 叫 `boss-<仓库>` |
| `zag new <名字> [-p <profile>] [--agent A] [--model M] [--effort E] [--base <ref>] "<任务>"` | 启动一个 worker（通常由 boss 调用） |
| `zag send --to <名字> "<消息>"` | 给 agent 发消息；对方空闲时送达 |
| `zag ls` | 列出 agent、各自的 profile / agent / 模型 / 强度，以及实时状态 |
| `zag profiles` | 合并各层配置后的 profile 列表，以及每个来自哪些文件 |
| `zag config init [--project]` | 把内置默认写到用户配置（或仓库的 `.zag/config.toml`），方便修改 |
| `zag diff <名字>` | worker 自派发以来的全部改动，包括新文件 |
| `zag merge <名字>` | 把 worker 的改动应用到你的工作区，不提交 |
| `zag rm <名字> [--force]` | 关掉 worker，删除它的 worktree 和分支 |
| `zag screen <名字> [--full]` | 打印 agent pane 当前的屏幕（`--full` 带滚动历史） |
| `zag approve <名字> "<片段>"` | 批准 worker 的确认框一次（输入 `1`）；仅当插件报告它 blocked、屏幕上认得出 claude / agy 的确认框、且确认框里包含 `<片段>` 时才输入 |
| `zag deny <名字> ["<消息>"]` | 取消 worker 的确认框（Esc），再把消息排队发给它 |

## 配置

**profile** 指定一个 agent 命令行工具（`claude` 或 `agy`），以及可选的模型、推理强度、额外启动参数，
和给 boss 看的用途说明。boss 用 `boss` 指定的 profile 启动；`zag new` 用 `-p <profile>`，不写就用 `worker` 指定的。

```toml
boss = "opus"        # boss 用的 profile
worker = "helium"    # zag new 不写 -p 时用的 profile
approvals = "boss"   # worker 的权限确认框谁来回答："boss"（拿不准时交给你）| "user"
clone = "auto"       # 把 gitignored 条目 CoW 克隆到新 worktree："auto" | "off"
clone_exclude = [".env", ".env.*", "*.pem", "*.key", "*.tfstate", "*.tfstate.*"]

[profiles.opus]
agent = "claude"     # claude | agy
model = "opus"       # 可选：传 --model；不写就用 CLI 自己的默认
effort = "high"      # 可选：传 --effort；不写就用 CLI 自己的默认
args = []            # 可选：额外启动参数，原样追加
use_for = "..."      # 可选：给 boss 看的用途说明
```

分层，后者覆盖前者：内置默认（`src/default-config.toml`）< `~/.config/zag/config.toml`（`$XDG_CONFIG_HOME`）
< `<主工作区>/.zag/config.toml` < 命令行参数。高层的 `[profiles.X]` 没写 `agent` 或 agent 相同时按字段覆盖
（`args` 整体替换，写 `""` 清空该字段）；agent 不同则整体替换。命令行上，`--agent` / `--model` / `--effort`
在选中的 profile 上单项覆盖；`--agent` 改变了 agent 时丢弃 profile 的模型、强度和额外参数；`--model ""` 表示不传 `--model`。

内置默认 boss 用 `opus`，worker 用 `helium`。`claude`、`agy` 两个 profile 不传模型参数（用你的 CLI 自己的默认）；
`opus`（claude）做实现和审查，`carbon`、`neon`（agy）做跨文件 brainstorm 和核实，`helium`（agy）做执行。
价格：carbon > opus > neon > helium。zag 不校验模型名和强度。模型和强度只通过启动参数设置：在会话里用
`/model`、`/effort` 会改写 CLI 的全局设置，并行的 agent 会互相覆盖。

### worktree CoW 克隆

`zag new` 永远用普通的 `git worktree add` 建 worktree，tracked 文件就是 base 提交的内容，子模块、hook、LFS 等全部是 git 原生行为。

- **`clone = "auto"`（默认）：** 额外把主工作区里被 gitignore 的条目（`target/`、`node_modules/` 这类，按 `git ls-files -o -i --directory` 列出）用 CoW 克隆进去。只复制在 worker 的 `.gitignore` 里也被忽略、且 worker 里尚不存在的条目。
- **排除规则：** 匹配 `clone_exclude`（默认值见上）的条目跳过。局限：某个目录整个被 ignore 时，它里面的文件排除不了（如 `local/.env`）。
- **增量构建：** 对主工作区里内容和 base 相同的 tracked 文件，把 worker 那份的 mtime 改成主工作区的，直接命中缓存；改过的文件正常重编。每个 worker 有独立的一份缓存，并行构建不会抢锁或互相覆盖。
- **适用文件系统：** Linux 上支持 reflink 的文件系统（XFS `reflink=1`、btrfs、bcachefs、开启 block cloning 的 ZFS 2.2+），macOS 上的 APFS。不支持时打一行说明，worker 照常启动，只是没有缓存。耗时随被复制的文件数增长。
- **收益范围：** 收益最大的是 Rust（第三方依赖编译产物全部复用）、JS/TS（`node_modules`、增量产物）、相对路径的 Make/Ninja。收益有限的是 CMake/Meson 的 build 目录和 Python venv，因为里面写死了主工作区的绝对路径。
- **关闭与清理：** `clone = "off"` 时不复制任何东西。`zag diff` / `zag merge` 依旧不含 gitignored 文件。`zag rm` 能删除克隆过来的只读缓存目录。

### 同一任务用多个模型

每个 worker 有自己的 profile，所以一个任务可以同时交给多个模型。boss 能看到每个 profile 的 `use_for`，自己挑；
你也可以直接说，比如“让 `carbon` 和 `neon --effort low` 都试一下，merge 更好的那个”。常见用法：同一任务派给
几个 profile，留下最好的 diff；按工作类型拆分（强模型做设计，便宜的模型实现或写测试）；一个写、另一个审
（把前者的 `zag diff` 作为任务交给后者）。用 `--base zag/<另一个>` 启动的 worker 只能看到那个 worker 已提交的内容，
看不到它未提交的改动。

## 磁盘上的文件

- `plugin/`：zellij 插件（wasm）；打包在 `zag` 二进制里，使用时写到 `~/.local/share/zag/zag-plugin.wasm`。
- `~/.local/state/zag/<session>/panes/`：哪个 pane 是哪个 agent、用的哪个 profile，以及每个 worker 的 worktree
  和派发时的基准提交（diff / merge / rm 要用）。
- `~/.local/state/zag/<session>/prompts/<pane>/GEMINI.md`：给 `agy` pane 的 zag 规则，通过 `--add-dir`
  载入系统指令；启动前覆盖写入，`zag rm` 删 worker 时一并删除（不写 `~/.gemini`，也不写仓库）。
- `~/.config/zag/config.toml`：你的配置（如果有）；`zag config init` 把默认值写到这里。
- `<主工作区>/.zag/config.toml`：仓库的配置（如果有）；`zag config init --project` 写它和 `.zag/.gitignore`（`*`），
  不碰仓库里已有的任何文件。除此之外 zag 不会创建 `.zag/`。

除 profile 里的参数外，zag 传给 agent 的特定参数：`agy` 会用到两个 `--add-dir`——boss 和 worker 都传
`~/.local/state/zag/<session>/prompts/<pane>/`，让 agy 把其中的 `GEMINI.md` 载入系统指令；worker 还会额外传
主仓库的 `.git` common dir，让沙箱里的 linked worktree 能正常跑 `git` 且不暴露主工作区。`--settings` 只为本次会话
放行这些目录的 `trustedWorkspaces`（不保存任何东西）；agy 当 boss 时还会加上 `permissions.allow` 放行
`command(zag)` 和 `command(<zag 绝对路径>)`，以便在沙箱外免确认运行 `zag`。
