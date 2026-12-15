# zag v3 —— 用 zellij 插件替代 hook 和信箱（待确认）

## 原则

尽量用原生能力，不 hack，不依赖配置，尤其不碰 agent 的配置文件。
唯一保留的 agent 参数：agy 的 `--settings '{"trustedWorkspaces":[<worktree>]}'`（官方命令行参数，只对本次会话生效，不写文件）。

## 验证结论（2026-12-14 spike）

- 插件能编译、加载、拿到权限；`PaneUpdate` 实时给出每个 pane 的 OSC 7501 状态变化
- `zellij pipe` 与插件双向通信正常
- worker 主动调用外部命令（`zag send` / `zellij pipe`）会撞上 agent 自己的安全审查 → **worker 不再主动汇报**

## 架构

```
zag CLI（原生进程）                     zag 插件（wasm，后台常驻于 zellij session）
- 建/删 worktree、git diff/merge        - 订阅 PaneUpdate，跟踪每个 pane 的状态
- 启动 agent pane（_run）               - 维护：名字 ↔ pane、角色、谁是谁的 boss
- worker 元数据落盘（worktree/base）     - 每个 pane 一个待投递队列（内存）
- 通过 zellij pipe 跟插件说话  ───────▶  - 目标 pane 空闲时投递（bracketed paste + 回车）
                                       - worker 停下/卡住/退出 → 通知它的 boss
```

### worker ↔ boss 的通信

- **worker → boss**：worker 每结束一轮，就把报告写进自己 worktree 里的 `.zag-report.md`（第一行 `done` 或 `ask`，后面是总结或问题），然后结束本轮。
  在自己工作目录里写文件，任何 agent 的沙箱都允许，不触发审查。
  插件看到 worker `working → done/idle`，就给 boss 排一条：`[zag] worker X 停下了，报告：<路径>`。
- **worker 卡住**：`→ blocked` 时给 boss 排一条：`[zag] worker X 卡在<类型>确认框：<msg>`（boss 转告用户；用户也能从 zellij 原生提示看到）。
- **worker 退出 / pane 关闭**：给 boss 排一条。
- **boss → worker**：boss 运行 `zag send --to X "<消息>"` → pipe 给插件 → worker 空闲时投递。
- **投递**：只在目标 pane 为 idle/done/error 时写入；写入后把该 pane 标记为"已投递、等它开始工作"，避免重复注入。

### 插件的 pipe 接口

| 消息 | 内容 |
|---|---|
| `register` | `{pane, name, role, boss}`：`zag _run` 启动 agent 前发 |
| `send` | `{from, to, body}` |
| `ls` | 返回各 pane 的名字、角色、状态、队列长度 |
| `forget` | `{name}`：`zag rm` 时发 |

插件状态在内存里；插件或 zellij 重启后，CLI 的每次调用会先用磁盘上的元数据 `sync` 一遍注册信息。

### 加载插件

插件 wasm 编译后打包进 `zag` 二进制；`zag` 启动时写到 `~/.local/share/zag/zag-plugin.wasm` 并用 `zellij pipe` 唤起。
第一次加载需要用户授权一次（zellij 会记住）。授权提示在后台加载时是否可见，实现时验证；不可见就第一次用浮动 pane 加载。

## 删除

`hook.rs`、`zag hook` / `zag hooks` / `zag check`、Claude 的 `--settings` Stop hook、`~/.gemini/config/hooks.json`（用户的全局文件，最后删，需用户同意）、
store 里的信箱和文件锁、worker 规则里的 `zag send`。

## 文件

- 新增 `plugin/`（独立 crate，`wasm32-wasip1`）
- 改 `src/main.rs`、`src/flow.rs`、`src/store.rs`、`src/zellij.rs`、`src/prompts.rs`；删 `src/hook.rs`
- `build.sh`：先编插件，再编 CLI

## 自测

sandbox 仓库：`zag up` → boss 派 claude + agy 各一个 worker → 两者写报告结束 → boss 被插件唤醒 → 审查、合并、清理 → 汇报。
再测一次 worker 卡在确认框时 boss 是否收到通知。
