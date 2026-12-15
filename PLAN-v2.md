# zag v2 —— 一条命令、一个界面的多 agent 工作台（草案，待确认）

## 目标

在仓库里敲 `zag`，得到一个界面：左边是 boss（协调者），右边是 worker 状态面板和 worker 们。
boss 自己拆活、派 worker、被唤醒、审 diff；你只在需要判断时介入。

参考 orca 的核心模型（coordinator + worker + 给 agent 用的 CLI + 编排规则注入），
不要它的 Electron、聊天 UI、任务数据库、移动端。

## 界面（一个 zellij tab，由 zag 生成 layout）

```
┌───────────────────────────────┬──────────────────────────┐
│                               │ zag watch（面板）          │
│  boss（claude）                │  worker  agent 状态  未读 ±diff │
│                               │  > api   claude Working 0 +40-3 │
│                               │    docs  agy    Done    1 +12   │
│                               ├──────────────────────────┤
│                               │ worker panes（stacked）    │
│                               │  ▸ api   [展开中]          │
│                               │  ▸ docs  [折叠成标题栏]     │
└───────────────────────────────┴──────────────────────────┘
```

面板快捷键：`Enter` 跳到 worker pane（处理权限框）、`d` 用你的编辑器/difftool 看 diff、
`m` 合并、`x` 清理（删 worktree、分支、关 pane）。

## 去掉的手动步骤

| 现在手动 | v2 |
|---|---|
| `zag hooks install` 写进仓库 | 用 `claude --settings '<json>'` 按会话注入 Stop hook，**不往仓库写任何文件** |
| `zag name boss` | 每个 pane 由包装命令 `zag _run <名字> <agent>` 启动：自己读 `$ZELLIJ_PANE_ID` 登记，再 exec agent（也顺带消掉 `list-panes` 找 pane 的竞态） |
| 给 boss 贴一段 zag 用法 | `--append-system-prompt` 注入编排规则（改写自 orca 的 orchestration skill） |
| worker prompt 末尾的说明 | Claude worker 也改用 `--append-system-prompt`；agy 暂时保留 prompt 末尾说明 |
| worker 频繁要权限 | worker 默认用宽松模式（claude `--permission-mode`，agy `--mode auto`），反正在隔离 worktree 里 |
| 每个 worktree 点"信任" | 实测信任是按仓库记的：boss 启动时信任一次即可（待验证） |
| 手动 merge / 清理 | `zag merge <名字>`、`zag rm <名字>`，面板快捷键和 boss 都能调用 |

## boss 的编排规则（注入内容要点）

- 拆成互相独立的块，每块 `zag new <名字> --agent claude|agy "<任务>"`；派完结束本轮，等唤醒
- 收到 `done`：看该 worker 的 `git diff`，审查；可派 agy 交叉审查 claude 的 worktree（反之亦然）
- 合并前先问用户；用户批准后 `zag merge`，再 `zag rm`
- 收到 `ask`：能答就答（`zag send`），不能答就问用户

## 实现拆分

1. `zag`（无参数）：生成 layout，`zellij action new-tab --layout-string`；不在 zellij 里就新开 session
2. `zag _run`：pane 包装命令，登记身份 + 拼 agent 启动参数（hook、system prompt、权限模式）后 exec
3. `zag new` 改为 `new-pane --stacked` 放进 worker 区，而不是新 tab
4. `zag watch`：TUI 面板（ratatui），1 秒刷新，读 list-panes + 信箱 + `git diff --stat`
5. `zag merge` / `zag rm`
6. 编排规则文本（boss / worker 两份）

## 已定（2026-12-14）

- worker 布局：同 tab 叠放（stacked panes）
- worker 权限：auto 模式（claude `--permission-mode auto`，agy `--mode auto`）
- 合并：boss 审完给结论，**问过用户**再 `zag merge` + 清理

## v2.1 修订（2026-12-14，已确认）

反馈：控制面板和 zellij 原生能力重复；自定义 layout 盖掉了 tab 栏/状态栏；
"交给 boss 调度"意味着只关心结果，不关心 worker 过程；无头 worker 会丢上下文（审查后返工需要 worker 记得自己做过什么），所以保留交互式 worker。

- **删掉 `zag watch` 面板**和 ratatui；状态看 zellij 原生的（pane 标题、OSC 7501 attention、inbox）。
- **不用自定义 layout**：`zag` = `new-tab --cwd <repo> -- zag _run boss`，用户的默认 tab 模板，栏都在。不在 zellij 里时：后台建 session → 开 boss tab → attach。
- **worker 进单独的后台 tab** `zag-workers:<repo>`：第一个 worker 新建这个 tab，之后的叠放上去；最后一个 worker 关掉时 tab 自动消失。不再需要 anchor pane。
- **boss 自己审查、合并、清理，不问用户**；最后向用户汇报结果（改动在主工作区、未提交）。只有冲突解不开等情况才找用户。
- **agy 信任框**：启动时传 `agy --settings '{"trustedWorkspaces":["<worktree>"]}'`（只对本次会话生效，不改全局配置）。已实测有效。
- `zag diff` 只作为 boss 审查用的命令（含未跟踪新文件），去掉 `--color`。

## Zellij 插件评估

插件（wasm，跑在 zellij 里）能订阅 `PaneUpdate`，其中带每个 pane 的 `program_status`。这是 CLI 做不到的**事件驱动**：
- worker 卡在权限框 / 进程退出时主动通知 boss（现在 worker 不发信 boss 就永远等不到）
- worker 一变成空闲就投递信件，不再依赖各家 agent 的 Stop hook（也就不需要 agy 的全局 hooks.json）

成本：本机没有 wasm 编译目标（Fedora 系统 rust，无 rustup，需 `dnf install rust-std-static-wasm32-wasip1`）；
插件首次加载要授权；插件读写 `~/.local/state` 需要处理宿主文件系统映射；调试比 CLI 难。

结论：**现在不做**。Stop hook 在 claude 和 agy 上都已验证可用；先观察"worker 卡住没人知道"在真实使用中是否常见，常见就做插件，作为 zag 的"住在 zellij 里的 watcher"。

## 不做

任务依赖图、远程、移动端、无头 worker、Codex。
