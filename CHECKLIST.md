# zag 测试清单

在 zellij 里跑。`zag ls` 随时看状态，`~/.local/state/zag/<session>/zag.log` 看投递日志。
结果填在每项的「结果」里。

## 0. 准备

- [x] `cargo install --path .` 后 `zag` 在 PATH 上
- [x] 冒烟测试（自动化，2026-12-14）：对无状态的 `cat` pane，`zag send` 正确排队；`--force` 用 paste+Enter 注入成功，中文正常
- [x] Stop hook 模拟：有信 → 输出 block+reason 并标记已读；再次调用无输出；不在 zellij 里直接 no-op
- [ ] 当前 pane 起名：`zag name boss`
- [ ] Codex hook：`zag hooks print codex`，合并进 `~/.codex/hooks.json`，启动 codex 时在它的 hook review 里信任
- [ ] agy hook：`zag hooks print agy`，合并进 `~/.gemini/config/hooks.json`
- Claude worker 的 hook 由 `zag new` 自动装进 worktree 的 `.claude/settings.local.json`

## 1. 状态可见性（OSC 7501）

各起一个：`zag new t-claude --agent claude "列出仓库文件"`（codex / agy 同理），然后 `zag ls`。

| agent | 空闲 | 工作中 | 等权限 | 结果 |
|---|---|---|---|---|
| claude | Done / Idle | Working（后台 shell 未结束时仍是 Working） | Blocked:Permission（含"信任目录"框） | ✅ |
| codex | Error（模型配置报错时） | 未测 | **无状态**（信任框期间什么都不报） | ⚠️ 部分；被 gpt-6-astra 配置错误挡住 |
| agy | Idle | Working | Blocked:Permission（含"信任目录"框） | ✅ |

## 2. 空闲注入

对空闲的 worker：`zag send --to t-claude "回复 ping"`。期望输出 `woke ...`，且 agent 自己运行 `zag check`。
若 paste 不提交，用 `ZAG_INJECT=chars zag send ...` 再试。

| agent | paste | chars | 结果 |
|---|---|---|---|
| claude | ✅ 提交成功，自己跑 zag check | 未测 | ✅ |
| codex | | | 未测（模型配置错误） |
| agy | ✅ 提交成功，自己跑 zag check（auto 模式下会先弹一次权限确认） | 未测 | ✅ |

## 3. 忙碌门控

- 让 worker 跑一个长任务（如"sleep 60 然后说完成"），期间 `zag send` → 期望 `queued: ... is Working`
- 弹出权限框时 `zag send` → 期望 `queued: ... is Blocked:permission`
- 故意 `--force` 注入到 Working / 权限框，记录会坏成什么样：

结果：claude 在 Working 时 `zag send` 正确排队（`queued: ... is Working`）。权限框 / --force 未测。

## 4. Stop hook block + reason（路径 B）

接第 3 项：worker 这一轮结束时，是否**自动继续**并处理排队的消息？

| agent | 继续本轮？ | 看到消息正文？ | 结果 |
|---|---|---|---|
| claude | ✅ | ✅（界面显示为"Stop hook reported a problem"，但内容完整、继续本轮） | ✅ |
| agy | ✅ | ✅（同时送达 2 封，逐条处理） | ✅ |

## 5. 竞态

worker 即将结束一轮时连续 `zag send` 几次。期望：每封恰好被处理一次（`zag.log` 里没有重复投递，无遗漏）。

结果：

## 发现的问题（已修）

- **agy 沙箱**：auto 模式下 agy 的 shell 沙箱把 `~/.local/state` 挂成只读，`zag send` 第一次必然失败（Read-only file system），
  agy 随后申请沙箱外执行，批准后成功。**未修**：需要在 agy 里对 `zag` 选"总是允许并写入 settings.json"，或换个沙箱可写的状态目录。
- Codex 支持已移除（无订阅）。

- zellij server 的 PATH 只有 `~/.local/bin:/usr/local/bin:/usr/bin`，新 tab 里的 agent 找不到 `zag` 和 `zellij`。
  修复：注入文本用 zag 绝对路径；`zag new` 用 `env PATH=<派发方 PATH>` 启动 agent。
- 投递失败时信件不丢：`post` 先落盘，唤醒失败只影响通知。

## 6. 端到端

在一个 Claude pane（已 `zag name boss`，且装了 hook：`zag hooks install`）里让它：
"用 zag new 起一个 codex worker 给 README 加一段用法说明，等它完成后审查它的 worktree diff 并告诉我结论。"
期望：boss 起 worker → 结束本轮 → worker `zag send --type done` → boss 被唤醒（注入或 Stop hook）→ 审查 diff。

结果：简化版已通过 —— claude worker 用 `zag send --type done` 回报，boss 忙时正确排队、`zag check` 收到。完整版（boss 被自动唤醒）需要 boss pane 也装 hook，未测。
