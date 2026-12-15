# zag — Zellij 上的极薄多 agent 胶水层（原型）

## 目标

用最少的代码验证三件有风险的事：
1. 能否按状态把消息**可靠注入**空闲 agent pane
2. 各家 Stop hook 能否 **block + reason** 把消息送回 agent（Claude / Codex / agy）
3. "agent 自己编排" 的最小闭环能否跑通：coordinator 派活 → worker 完成 → coordinator 被唤醒

不追求功能完整，不做 UI，不做 daemon。

## 已验证的环境事实（2026-12-14）

- zellij 0.46.1、claude 2.1.347、codex 0.169.0、agy 1.5.30、rustc 1.100
- `zellij action list-panes --json -a` 输出每个 pane 的 `program_status`（OSC 7501）和 `attention`；
  已实测看到 Claude Code pane 的 `state: Working, app: claude-code`
- `zellij action write-chars / paste / send-keys` 都支持 `--pane-id`

## 设计

单 crate、单二进制 `zag`。依赖：clap、serde、serde_json、anyhow、fs2(flock)。

状态目录：`$(git rev-parse --git-common-dir)/zag/` —— 所有 worktree 共享同一个 common dir，天然共享。
```
.git/zag/
  <zellij-session>/
    panes/terminal_<id>.json   # {aliases, kind?, worktree?, branch?, agent_session_id?, last_message?}
    mail/terminal_<id>/<ts>-<id>.json  # {from, type, body, delivered: bool}
  lock                      # flock，投递时互斥
```

身份：**`$ZELLIJ_SESSION_NAME` + `$ZELLIJ_PANE_ID`**（规范化为 `terminal_<id>`，避免和同号 plugin pane 混淆）。
每个 zellij pane 自带这两个变量，agent 进程和它的 hook 都会继承，所以 `zag send/check/hook` 无需任何注入就知道"我是谁"，
**手动起的 agent 也能直接参与**。名字只是别名：`zag new` 自动登记 `<name> → pane`，也可以 `zag name <alias>` 给当前 pane 起名；
`--to` 接受别名或 `terminal_<id>`。registry/mailbox 以 pane key 为主键，目录按 session 分开。

### 命令

| 命令 | 行为 |
|---|---|
| `zag new <name> --agent claude\|codex\|agy "<prompt>"` | `git worktree add ../<repo>.wt/<name> -b zag/<name>`；装该 worktree 的 hook 配置；`zellij action new-tab --name <name> --cwd <wt>` 跑 `<agent> "<prompt>"`；从 `list-panes` 找到新 pane id，登记别名 `<name>` |
| `zag send --to <name> [--type msg\|done\|ask] <body>` | 写 mail；然后尝试**路径 A** 投递 |
| `zag check` | 打印自己的未投递 mail 并标记已投递 |
| `zag name <alias>` | 给当前 pane 起别名（手动起的 agent 用） |
| `zag ls` | 列出 agent、pane 状态（来自 program_status）、未读数 |
| `zag hook stop --agent <kind>` | 读 stdin JSON，记录 session_id / 最后回复；若有未投递 mail → 输出 block + reason（**路径 B**），标记已投递 |

### 投递规则

- **路径 A（发送方当场）**：持锁；查目标 pane 的 program_status；仅当状态为 idle/done（无状态则视为未知→不注入）时，
  `paste --pane-id` 一行提示 `[zag] 你有 N 封新消息，运行 zag check` + `send-keys Enter`，标记已投递。
  注入的是**短提示**而不是正文，避免长文本/多行/特殊字符的注入问题。
- **路径 B（接收方 Stop hook）**：持锁；有未投递 mail 就 block，reason 里直接带正文，标记已投递。
- 两条路径都在锁内检查-并-标记，保证不重复、不丢。

## 文件

```
zag/
  PLAN.md
  CHECKLIST.md        # 手工测试清单 + 结果记录
  Cargo.toml
  src/main.rs         # clap 入口
  src/zellij.rs       # 调 zellij action、解析 list-panes JSON
  src/store.rs        # registry + mailbox + 锁
  src/hook.rs         # 各 agent Stop hook 的输入解析与输出格式、hook 配置安装
```

## 测试清单（CHECKLIST.md 里逐项记录结果）

1. **状态可见性**：claude / codex / agy 各自在 idle、working、等权限 三种状态下 `program_status` 是什么
2. **空闲注入**：paste + Enter 能否提交；三家各测
3. **忙碌门控**：working / 权限框打开时 `zag send` 应不注入、留在信箱；再故意强制注入一次，记录会坏成什么样
4. **Stop hook block**：三家分别返回 block + reason，是否继续本轮并看到消息
5. **竞态**：在对方一轮结束的瞬间 send，不重复、不丢
6. **端到端**：Claude coordinator 用 `zag new` 起 Codex worker → worker `zag send --type done` → coordinator 被唤醒并处理

## 不做（这一版）

超时检测、任务依赖、resume、远程、Zellij 插件 UI、给人类 pane 发通知。

## 待确认

- Codex 和 agy 的 hook 配置文件格式/位置：实现时参照 orca `src/main/codex/hooks/`、`src/main/antigravity/hook-*.ts` 确认
- hook 配置装在 worktree 本地（如 `.claude/settings.local.json`），不改全局配置
