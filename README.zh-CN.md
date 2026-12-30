# zag

[English](README.md) · **简体中文**

zag 是基于 [Zellij](https://zellij.dev) 的多 agent 工作台。在 Git 仓库里运行 `zag`，把任务交给 **boss**。
它会拆分任务，让每个 **worker** 在独立的 Git worktree 里工作，再审查补丁、合并到你的工作区，留给你提交。

boss 默认使用 Codex。每个 agent 都可以选用 Codex、Antigravity（`agy`）或 Claude Code，并单独配置模型和推理强度。
你可以在 Zellij 窗格里查看进度，也可以留在 boss 的 tab 里等它汇报。

## 原则

- **原生优先。** 一切都通过 zellij 的 pane、tab、agent 状态（OSC 7501）和一个 zellij 插件完成。
  不用 hook，没有常驻进程，保留 agent 的全局默认设置。
- **agent 保持交互式。** worker 一直保留上下文，审查后要它返工时，它记得自己做过什么。
- **提交由你来做。** zag 从不提交，合并进来的改动以未提交状态留在你的工作区。
  如果你授权 Codex 创建或修改提交，zag 会提示它在提交信息末尾加入且只保留一条 `Co-authored-by: Codex <noreply@openai.com>`。
  用户或仓库另有署名要求时优先遵从。
  `zag merge` 会丢弃 worker 的提交信息，最终署名由执行提交的 agent 决定。手动提交、agy 和 Claude 的署名设置保持原样。
- **boss 可以替你回答确认框。** worker 以 CLI 的自动权限模式运行。仍然停在权限确认框上时，boss 看清内容后可以批准一次、拒绝或交给你（`approvals = "boss"`，默认），也可以设成全部由你处理（`approvals = "user"`）。
  zag 只会选“只批准这一次”或取消，从不选“总是允许”。

## 工作方式

```
 tab zag:<仓库>                  tab zag-workers:<仓库>（后台）
┌──────────────────┐            ┌──────────────────┐
│ boss（codex）     │  zag new   │ worker a（codex） │  各自在 <仓库>.wt/<名字>
│                  │ ─────────▶ │ worker b（agy）   │  叠放的 pane
└──────────────────┘            └──────────────────┘
          ▲                               │
          │    zag 插件（跑在 zellij 里）   │
          └── 盯着每个 pane 的状态，等对方空闲时把消息打进去 ──┘
```

默认提示词要求 boss 主动拆分任务，有多少工作能独立推进，就据此安排人手。
多个 Codex 可以分头解决难题，同时让多个 `agy` Helium 处理简单实现和测试。每份补丁在合并前交给强模型独立审查。
你可以指定人数、模型和分工，也可以让 boss 独自完成。

- **worker → boss：** worker 每次结束一轮之前，在自己的 worktree 里写 `.zag-report.md`（第一行 `done` 或 `ask`）。
  插件看到 worker 停下，就通知 boss 去读报告。
- **worker 卡住：** worker 卡在确认框、报错或退出时，插件通知 boss。确认框由 boss 用 `zag screen` 查看，
  再 `zag approve` 或 `zag deny`，或者请你去 workers tab 里处理。
- **boss → worker：** boss 用 `zag send` 发消息，插件等 worker 空闲时把消息打进去。
- **审查与合并：** boss 用 `zag diff` 审查，然后 `zag merge`（把改动三方合并到你的工作区，不提交也不改暂存区，遇冲突不做改动）
  和 `zag rm`（关掉 worker，删除它的 worktree 和分支）。

## 安装

需要 Zellij 0.46.x（从 0.46.1 起）、Git、带 `wasm32-wasip1` 目标的 Rust，以及要使用的 agent 命令行工具（默认 `codex`，可选 `agy`、`claude`）。
Fedora 上可运行 `dnf install rust-std-static-wasm32-wasip1` 安装 Rust 目标。已测试的版本见[验证 Zellij 更新](#验证-zellij-更新)。

```sh
./build.sh          # 先编译插件，再把 zag 安装到 ~/.cargo/bin
```

### 首次上手

1. 确认 `~/.cargo/bin` 在 `PATH` 中，运行 `zag profiles` 查看生效的默认 profile 和透传环境变量。如果需要代理、启用 Claude 或调整模型，可先参考[配置](#配置)准备 `~/.config/zag/config.toml`。
2. 在可信的 git 仓库根目录运行 `zag`（如果仓库里已有 `.zag/config.toml`，请先检查内容）。不在 Zellij 中时，`zag` 会新建或重连 `zag-<仓库>` 会话，在 Zellij 中则会新开 `zag:<仓库>` tab。
3. 第一次加载插件时，Zellij 会在浮动窗口里请你授权（读取 pane 状态、接收 `zag` 命令、往 agent pane 输入），按 `y` 授权一次即可。
4. 之后在 `zag:<仓库>` tab 里直接跟 boss 对话。需要查看状态或排查时，可以运行 `zag ls`，或切到后台的 `zag-workers:<仓库>` tab。

## 命令

| 命令 | 说明 |
|---|---|
| `zag [up] [-p <profile>] [--agent A] [--model M] [--effort E] [--no-focus]` | 为当前仓库打开 boss tab（不在 zellij 里时会新建或重连 `zag-<仓库>` session），同一 session 里的第二个 boss 叫 `boss-<仓库>` |
| `zag new <名字> [-p <profile>] [--agent A] [--model M] [--effort E] [--base <ref>] "<任务>"` | 启动一个 worker（通常由 boss 调用） |
| `zag send --to <名字> "<消息>"` | 给 agent 发消息，对方空闲时送达 |
| `zag ls` | 列出 agent、各自的 profile / agent / 模型 / 强度，以及实时状态 |
| `zag profiles` | 合并各层配置后的 profile 列表、来源文件及生效的 `pass_env` |
| `zag config init [--project]` | 把内置默认写到用户配置（或仓库的 `.zag/config.toml`），方便修改 |
| `zag diff <名字>` | worker 相对基准提交的改动，包括新文件 |
| `zag merge <名字>` | 把 worker 的改动应用到你的工作区，不提交 |
| `zag rm <名字> [--force]` | 关掉 worker，删除它的 worktree 和分支 |
| `zag screen <名字> [--full]` | 打印 agent pane 当前的屏幕（`--full` 带滚动历史） |
| `zag approve <名字> "<片段>"` | 批准 worker 的确认框一次（输入 `1`），仅在插件报告它 blocked、屏幕上认得出 codex / agy / claude 的确认框且包含 `<片段>` 时才输入 |
| `zag deny <名字> ["<消息>"]` | 取消 worker 的确认框（Esc），再把消息排队发给它 |

### 合并、清理与暂停状态

`zag diff` 用独立的 Git 索引读取工作区，排除 `.zag-report.md` 和被 Git 忽略的未跟踪文件。
子模块和嵌套仓库的改动可以在 `zag diff` 中看到，但 `zag merge` 无法传递其中的内容，需要单独处理。

`zag rm` 在关闭窗格前和 worker 退出后各检查一次未合并改动。如果 worker 在退出时又写了文件，
zag 会保留 worktree 和记录，仍可执行 `zag diff` 和 `zag merge`。
退出检查只跟踪记录了 PID 的 worker 主进程。旧记录可能没有 PID，独立的后台任务也可能继续运行。

仅在确定要丢弃改动时使用 `--force`。如果 worktree 已锁定或切换了分支，即使加上 `--force` 也会拒绝删除。

如果 `zag ls` 显示 `paused`，说明粘贴后窗格状态发生变化，zag 已取消回车并暂停后续投递。
请检查该窗格的输入，按需清空或修改，手动开始新一轮即可恢复投递。

## 配置

可以从 [config.example.toml](config.example.toml) 开始配置 Codex 和 agy。
把它放到 `~/.config/zag/config.toml` 或主工作区的 `.zag/config.toml`，
用 `zag profiles` 检查合并后的配置，再启动新窗格。

**请在可信仓库中使用 zag。** 如果仓库已有 `.zag/config.toml`，请先检查内容。
项目配置会覆盖用户配置，包括环境变量名单和 CLI 启动参数。zag 启动 Codex 时会为本次运行设置信任当前项目。

**profile** 指定一个 agent 命令行工具（`codex`、`agy` 或 `claude`），以及可选的模型、推理强度、额外启动参数，
和给 boss 看的用途说明。boss 用 `boss` 指定的 profile 启动，`zag new` 用 `-p <profile>`，不写就用 `worker` 指定的。

```toml
boss = "astra"       # boss 用的 profile
worker = "astra"     # zag new 不写 -p 时用的 profile
agents = ["codex", "agy"]  # zag 可以启动哪些 agent CLI，要启用 claude 就加上 "claude"
pass_env = ["PATH", "EDITOR", "VISUAL"]
approvals = "boss"   # worker 的权限确认框谁来回答，"boss"（拿不准时交给你）| "user"
clone = "auto"       # 把 gitignored 条目 CoW 克隆到新 worktree，"auto" | "off"
clone_exclude = [".env", ".env.*", "*.pem", "*.key", "*.tfstate", "*.tfstate.*"]

[profiles.astra]
agent = "codex"      # codex | agy | claude
model = "gpt-6.3-astra"  # 可选，传 --model，不写就用 CLI 自己的默认
effort = "high"      # 可选，传 --effort（Codex 用独立 profile），不写就用 CLI 自己的默认
args = []            # 可选，额外启动参数，原样追加
use_for = "..."      # 可选，给 boss 看的用途说明
```

配置按分层合并，后者覆盖前者，顺序为内置默认（`src/default-config.toml`）< `~/.config/zag/config.toml`（`$XDG_CONFIG_HOME`）
< `<主工作区>/.zag/config.toml` < 命令行参数。高层的 `[profiles.X]` 没写 `agent` 或 agent 相同时按字段覆盖
（`args` 整体替换，写 `""` 清空该字段），agent 不同则整体替换。命令行上，`--agent` / `--model` / `--effort`
在选中的 profile 上单项覆盖。`--agent` 改变了 agent 时丢弃 profile 的模型、强度和额外参数。`--model ""` 和 `--effort ""` 表示不传对应的参数。

**`agents`** 列出 zag 可以启动的 agent CLI，后面的层整体替换前面的。agent 不在列表里的 profile 会被禁用，
`zag profiles` 会标出来，boss 看不到它，启动它会报错。默认禁用 claude，要启用就写
`agents = ["codex", "agy", "claude"]`。
如果旧配置默认选择了 `opus`，可以启用 Claude 或把默认值改成 `astra`，
也可以用 `-p astra` 临时覆盖已禁用的默认 profile。

boss 和 worker 默认都用 `astra`（Codex）。从其他 agent 切换到 Codex 时，如果 `astra` 仍是 Codex profile，
则使用它的模型和强度。指定相同的 agent 会沿用所选 profile 的设置。模型和强度都可以通过命令行覆盖。
agy 的 `carbon` 负责复杂方案推演和交叉审查，`neon` 负责调研与复现，`helium` 负责简单实现和测试，价格从高到低为 carbon、neon、helium。
`opus`（claude，已禁用）做实现和审查。`claude`（已禁用）、`agy` 两个 profile 不传模型参数（用你的 CLI 自己的默认）。
zag 不校验模型名和强度。模型和强度只通过启动参数设置，因为会话里用
`/model`、`/effort` 会改写 CLI 的全局设置，并行的 agent 会互相覆盖。

### 环境变量

`pass_env` 指定从调用方传给新窗格的变量名。boss 启动时取 `zag` 的环境，worker 启动时取 `zag new` 的环境。
默认传递 `PATH`、`EDITOR` 和 `VISUAL`。如果需要代理，可以在 `~/.config/zag/config.toml` 的顶层写入下面的配置。

```toml
pass_env = ["PATH", "EDITOR", "VISUAL", "HTTPS_PROXY", "NO_PROXY"]
```

后面的配置层整体替换列表，`[]` 关闭可选透传。只填变量名，别把令牌写进文件。
`zag profiles` 显示生效的名单。zag 通过一次性本地 Unix socket 传值，窗格命令行里看不到这些值。

zag 另外保留调用方的 `HOME`、`XDG_CONFIG_HOME`、`XDG_STATE_HOME`、`XDG_DATA_HOME` 和 `CODEX_HOME`，
以及新窗格中供 Zellij 查找会话的 `XDG_CACHE_HOME` 和终端、语言、桌面、SSH agent 等基础环境。`PWD` 取实际工作目录。
父 agent 的会话标识和指向旧工作区的 Git 变量不会传给新 agent。
这个名单控制 agent 启动时的环境，shell 启动脚本仍可自行设置变量。改完请用 zag 新开窗格，重新连接不会刷新已有进程。

### worktree CoW 克隆

`zag new` 永远用普通的 `git worktree add` 建 worktree，tracked 文件就是 base 提交的内容，子模块、hook、LFS 等全部是 git 原生行为。

- **`clone = "auto"`（默认）：** 额外把主工作区里被 gitignore 的条目（`target/`、`node_modules/` 这类，按 `git ls-files -o -i --directory` 列出）用 CoW 克隆进去。只复制在 worker 的 `.gitignore` 里也被忽略、且 worker 里尚不存在的条目。
- **排除规则：** 匹配 `clone_exclude`（默认值见上）的条目跳过。不过当某个目录整个被 ignore 时，它里面的文件排除不了（如 `local/.env`）。
- **增量构建：** 对主工作区里内容和 base 相同的 tracked 文件，把 worker 那份的 mtime 改成主工作区的，直接命中缓存，改过的文件正常重编。每个 worker 有独立的一份缓存，并行构建不会抢锁或互相覆盖。
- **适用文件系统：** Linux 上支持 reflink 的文件系统（XFS `reflink=1`、btrfs、bcachefs、开启 block cloning 的 ZFS 2.2+），macOS 上的 APFS。不支持时打一行说明，worker 照常启动，只是没有缓存。耗时随被复制的文件数增长。
- **收益范围：** 收益最大的是 Rust（第三方依赖编译产物全部复用）、JS/TS（`node_modules`、增量产物）、相对路径的 Make/Ninja。收益有限的是 CMake/Meson 的 build 目录和 Python venv，因为里面写死了主工作区的绝对路径。
- **关闭与清理：** `clone = "off"` 时不复制任何东西。`zag diff` / `zag merge` 依旧不含 gitignored 文件。`zag rm` 能删除克隆过来的只读缓存目录。

### 同一任务用多个模型

每个 worker 有自己的 profile，所以一个任务可以同时交给多个模型。boss 能看到每个 profile 的 `use_for` 并自行挑选，
你也可以直接说，比如“让 `carbon` 和 `neon --effort low` 都试一下，merge 更好的那个”。常见用法包括把同一任务派给
几个 profile 并留下最好的 diff、按工作类型拆分（强模型做设计，便宜的模型实现或写测试），以及一个写、另一个审
（把前者的 `zag diff` 作为任务交给后者）。用 `--base zag/<另一个>` 启动的 worker 只能看到那个 worker 已提交的内容，
看不到它未提交的改动。

## 磁盘上的文件

- `$CODEX_HOME/zag-effort-<level>.config.toml`：按需保存对应的 Codex 推理强度。
- `plugin/`：zellij 插件（wasm），打包在 `zag` 二进制里，使用时写到 `~/.local/share/zag/zag-plugin.wasm`。
- `~/.local/state/zag/<session>/panes/`：哪个 pane 是哪个 agent、用的哪个 profile，以及每个 worker 的 worktree
  和派发时的基准提交（diff / merge / rm 要用）。
- `~/.local/state/zag/<session>/prompts/<pane>/GEMINI.md`：给 `agy` pane 的 zag 规则，通过 `--add-dir`
  载入系统指令。启动前覆盖写入，`zag rm` 删 worker 时一并删除（不写 `~/.gemini`，也不写仓库）。
- `~/.config/zag/config.toml`：你的配置（如果有），`zag config init` 把默认值写到这里。
- `<主工作区>/.zag/config.toml`：仓库的配置（如果有），`zag config init --project` 写它和 `.zag/.gitignore`（`*`），
  不碰仓库里已有的任何文件。除此之外 zag 不会创建 `.zag/`。

### 传给 agent 的额外参数

除 profile 里的参数外，zag 启动不同 CLI 时还会传入一些默认参数。

默认情况下，zag 启动 Codex 时传入 `--no-daemon` 和 `--approve-for-me`，使用可写工作目录的沙箱和自动审核。
zag 的规则、工作目录信任和关闭启动更新检查通过 `-c` 传入，只对本次启动生效。

设置 `effort = "high"` 时，zag 使用 `--profile zag-effort-high`，首次启动时在
`$CODEX_HOME`（默认 `~/.codex`）下创建 `zag-effort-high.config.toml`。每种强度共用一个专用文件。
如果 Codex 把模型或其他强度写回这个文件，zag 下次启动时会原子替换它，将
`model_reasoning_effort` 恢复为 `"high"`，移除 `model`，保留 `tui` 和 `notice` 设置。
遇到其他顶层设置时，zag 会报错并保留原文件。zag 不修改全局 `config.toml`。
项目级 Codex 配置可以覆盖 profile 的强度。

如果 `args` 已经指定 Codex profile，zag 会保留其权限策略，设置强度时沿用 `-c`。如果指定了自定义权限参数，
例如 `args = ['-c', 'approvals_reviewer="user"']`，zag 也会保留旧的权限参数，以便自定义设置生效。
这些情况下 Codex 仍可能显示弃用警告。

`agy` 会用到两个 `--add-dir`。boss 和 worker 都传
`~/.local/state/zag/<session>/prompts/<pane>/`，让 agy 把其中的 `GEMINI.md` 载入系统指令。worker 还会额外传
主仓库的 `.git` common dir，让沙箱里的 linked worktree 能正常跑 `git` 且不暴露主工作区。`--settings` 只为本次会话
放行这些目录的 `trustedWorkspaces`（不保存任何东西），agy 当 boss 时还会加上 `permissions.allow` 放行
`command(zag)` 和 `command(<zag 绝对路径>)`，以便在沙箱外免确认运行 `zag`。

## 验证 Zellij 更新

升级 Zellij 前，可先参照 [Zellij 源码核对说明](docs/zellij.md) 检查关键接口。
目前已在 Cargo 安装的 Zellij 0.46.1、0.46.2 上跑通隔离测试（含授权恢复），0.47 尚未验证。

在仓库根目录运行以下命令即可测试当前安装的 Zellij，无需安装 zag。

```sh
cargo build --release --target wasm32-wasip1 --manifest-path plugin/Cargo.toml
cargo build
cargo test
cargo test --manifest-path plugin/Cargo.toml
python3 tests/zellij_smoke.py
```

最后一项是可选的端到端测试。它在临时目录启动独立 Zellij 会话，在该会话内为测试插件确认首次授权，
用模拟 agent 检查 OSC 7501 状态和消息投递，再验证收到 SIGHUP 后写入的文件能保留下来。
测试独立使用临时 HOME、socket、权限缓存和 Git 仓库。
