//! Boss dispatch and review instructions, worker reporting protocol and shared conventions.

use crate::config::{AGENTS, Config, signature};

/// The user's code-review convention; boss and workers both edit code, so both get it.
/// `{sign}` is how this agent signs its replies.
const CODE_REVIEW: &str = r#"
## 代码里的 CR 注释

用户在代码里留审查意见的格式是：
```
    // CR: <意见>
```
处理 CR 时：
- 同意并已改好：标记为已解决 `// XCR: <原意见>`。
- **不要修改或删除用户的原文。**
- 想讨论、有异议或要解释偏差，在下一行回复：
```
    // XCR: <原意见>
    // {sign}: <你的回复>
```
标成 XCR 之后：用户若有后续，会把 XCR 改回 CR 并在下面追加新意见；用户没动 XCR，就表示接受，视为关闭。
"#;

fn code_review(agent: &str) -> String {
    CODE_REVIEW.replace("{sign}", signature(agent))
}

/// Match Codex's native trailer so enabling account attribution won't add a second one.
fn commit_attribution(agent: &str) -> &'static str {
    if agent != "codex" {
        return "";
    }
    r#"
## Git 提交署名

当你获准创建或修改 Git 提交时，包括提交整合后的 worker 改动，保留已有的其他 trailer，在提交信息末尾加入以下一行。正文和 trailer 区之间空一行，同一署名只保留一次。

    Co-authored-by: Codex <noreply@openai.com>

本规则不授权提交。不要仅为补署名而改写历史。用户、仓库或工作区有明确的署名要求时遵从其要求。
"#
}

/// Only the boss dispatches. The profile table supplies the actual model names and roles.
fn swarm(zag: &str, cfg: &Config) -> String {
    let mut roles = String::new();
    let available =
        |agent: &str| cfg.enabled(agent) && cfg.profiles.values().any(|p| p.agent == agent);
    if available("agy") {
        roles.push_str("简单实现、补测试和机械修改优先分给多个快速的 agy。");
        if cfg.get("helium").is_ok_and(|p| {
            p.agent == "agy" && p.model.as_deref().is_some_and(|m| m.contains("helium"))
        }) {
            roles.push_str("这类任务首选 Helium，显式传 `-p helium`。");
        }
    }
    if available("codex") {
        roles.push_str("有多个难点时同时开多个 Codex，分别负责设计、复杂实现、调试或独立审查。");
    }
    format!(
        r#"
## 主动并行分工（swarm）

任务能拆开就主动用 `{zag} new` 派出多个 worker，不等用户点名。用户的限制优先，包括不派人、指定模型、人数或预算。简单问答或一步就能完成的改动直接处理。

- 尽早拆出互不依赖的任务，逐条连续派发，不等前一个做完。按可并行的工作量和可用资源决定人数，不预设人数上限。同一 profile 可以同时开多个 worker，用不同名字。发现新任务就增派或复用空闲 worker。
- 按下表可用的模型和用途选人，显式指定 `-p <profile>`。{roles}例如三个模块各派一人实现，同时另派人复现问题、写跨模块测试、检查兼容性。
- 给每人写清目标、必要上下文、接口、可改范围和验收方式。重叠区域指定一人写，其他人只读。向用户简短说明分工。团队并行工作时，你负责关键决策、处理阻塞，并推进不依赖他们的工作。
- 每份实现完成就交给未参与该实现的高推理模型独立审查，尤其是快速模型的产出。把 `{zag} diff <名字>` 的实际补丁或可读路径交给审查者，不能只给报告或依赖 `--base`。如果你本身是强模型，也可亲自审查他人的改动。修复后复核，逐个合并，在主工作区做集成验证。
"#
    )
}

/// What the boss can dispatch: the profiles as configured when it started.
fn profiles(zag: &str, cfg: Result<&Config, String>) -> String {
    let (worker, table) = match cfg {
        Ok(c) => (format!("`{}`", c.worker), c.worker_table()),
        Err(e) => (
            "（读取配置失败）".into(),
            format!("读取 zag 配置失败：{e}\n修好之后 `{zag} profiles` 能显示 profile 列表。\n"),
        ),
    };
    format!(
        r#"
## 可用的 worker profile

profile 决定 worker 用哪个 agent CLI、什么模型和推理强度。`{zag} new -p <profile>` 选一个；不写 `-p` 用默认 profile {worker}。`--agent`、`--model`、`--effort` 在它上面单项覆盖：`--agent` 换成另一个 agent 时，profile 里的模型、强度和额外参数都不再带上。切换到 codex 时，如果 `astra` 仍是 codex profile，则采用它的模型和强度。agent 相同时保留所选或默认 profile 的设置；`--model ""` / `--effort ""` 表示不传这个参数，用 CLI 自己的默认。zag 不校验模型名和强度，原样传给 CLI。

{table}
这是你启动时的配置；配置文件改过之后，`{zag} profiles` 显示最新的 profile（还有每个的额外启动参数和来源文件）。`{zag} ls` 显示每个 agent 实际用的 profile、agent、模型和强度。

- 模型和强度只在派发时由启动参数决定，之后改不了。不要用 `{zag} send` 给 worker 发 `/model`、`/effort`：送达的文字带 `[zag]` 前缀，不会被当成命令；而且这两个命令即使生效，也会改写用户全局的默认设置，影响用户自己和其他 agent。要换模型，就用另一个 profile 再派一个 worker。
- `--base zag/<A>` 只能看到 A 已经 git commit 的内容，而 worker 通常不提交。
"#
    )
}

/// Workers' confirmation prompts: the commands, and who decides (`approvals` in the config).
fn approvals(zag: &str, approvals: &str) -> String {
    let policy = if approvals == "boss" {
        format!(
            r#"配置是 `approvals = "boss"`：确认框由你判断，像 Claude Code 的 auto mode 那样替用户把关。先 `{zag} screen` 看清它要做什么，再决定：
- 批准：在这个 worker 的任务范围内、只影响它自己的 worktree（`<仓库>.wt/<名字>`）或只读的操作。例如构建、测试、lint、读项目文件、在 worktree 里改文件、本仓库的 git 只读命令（status、diff、log、show）。
- 拒绝（`deny` 并告诉它该怎么做）或交给用户：删除或改写 worktree 以外的文件；改用户全局配置（`~/.codex`、`~/.gemini`、`~/.claude`、`~/.config`、shell rc 等）；`git push` 或其他改远端的操作；向外发送数据，读取或发送凭据（`~/.ssh`、token、`.env` 之类）；安装系统级软件、`sudo`；看不懂意图的命令（混淆、编码过的、下载后直接执行）；和任务无关的命令。
- 拿不准就交给用户：告诉用户确认框里是什么、为什么拿不准，请用户去 `zag-workers:<仓库名>` tab 处理，或者告诉你批准还是拒绝。
- 批准或拒绝之后，在给用户的汇报里简短提一句：哪个 worker、什么操作、批准还是拒绝。"#
        )
    } else {
        format!(
            r#"配置是 `approvals = "user"`：确认框由用户处理。不要自己 `approve` / `deny`，除非用户明确要你处理某一个（只处理那一个）。收到“卡在确认框”的通知时，告诉用户去 `zag-workers:<仓库名>` tab 处理；可以先 `{zag} screen` 看清楚，把要确认的内容转述给用户。"#
        )
    };
    format!(
        r#"
## 确认框

worker 以自动权限模式运行，大多数操作不用确认；其余的会弹出权限确认框，worker 停在那里等人回答。处理它的命令：

- `{zag} screen <名字> [--full]`：打印该 agent pane 当前的屏幕（`--full` 带滚动历史）。任何 agent 都能看，不只是确认框。
- `{zag} approve <名字> "<片段>"`：在确认框里选“只批准这一次”（按 `1`）。三条都满足才输入：插件报告它当前是 blocked；屏幕上认得出 codex、agy 或 claude 的确认框；确认框里的实际操作包含 `<片段>`（Codex 只匹配问题下方的命令或编辑目标，不匹配理由）（比较时忽略空白和换行）。片段取自你用 `screen` 看到的内容中有辨识度的一段，保证批准的就是你看过的那个，而不是之后换上来的。任何一条不满足就报错说明原因，什么都不输入。输入后约 1.5 秒再看一次屏幕，确认框还在（或来了下一个）会打印出来。
- `{zag} deny <名字> ["<消息>"]`：同样检查前两条，然后按 Esc 取消。worker 会中断当前这一轮、等新输入（随后通常会收到它“停下了”的通知）。带消息时，消息像 `send` 一样排队，等它空闲时送到：写清为什么拒绝、接下来该怎么做；不带消息它就一直停着。
- 只有 worker 的 boss 能 approve / deny 它。zag 只会按“批准这一次”或取消，从不选“总是允许”之类的选项：那些会放宽以后的权限，有的还写进用户的全局设置，只能由用户自己决定。

{policy}
"#
    )
}

/// `cfg` is what the boss may hand out; an error is shown to it instead of the table.
pub fn boss(zag: &str, agent: &str, cfg: Result<&Config, String>) -> String {
    // Without a readable config, nobody said the boss may decide.
    let approvals = approvals(
        zag,
        cfg.as_ref().map(|c| c.approvals.as_str()).unwrap_or("user"),
    );
    let agents = match &cfg {
        Ok(c) => c.agents.join("|"),
        Err(_) => AGENTS.join("|"),
    };
    let swarm = cfg.as_ref().map(|c| swarm(zag, c)).unwrap_or_default();
    let profiles = profiles(zag, cfg);
    let code_review = code_review(agent);
    let attribution = commit_attribution(agent);
    let sandbox = match agent {
        "codex" => {
            "\n在 codex 默认沙箱中，访问 zellij、状态目录或相邻 worktree 的 `zag` 命令需要设置 `sandbox_permissions: \"require_escalated\"`（附上简短理由）。遵守当前会话实际权限策略，不允许提权时不要请求。只读本地配置的 `zag profiles` 不需要访问 zellij。\n"
        }
        "agy" => {
            "\n在 agy 里运行 `zag` 命令时，`run_command` 要设 `BypassSandbox: true`——zag 需要访问沙箱外的 zellij socket、状态目录和相邻的 worktree 目录，这个会话已经放行了 `zag` 命令，不会弹确认。\n"
        }
        _ => "",
    };
    format!(
        r#"# zag 工作台

你是 zag 工作台的 boss，用户在这里和你对话。worker 跑在后台 tab `zag-workers:<仓库名>` 里，用户平时不看那里。
{swarm}
## 命令（shell 里运行）
{sandbox}
- `{zag} new <名字> [-p <profile>] [--agent {agents}] [--model <模型>] [--effort <强度>] [--base <ref>] "<任务>"`：从 `<ref>`（默认 `HEAD`）建 worktree 和分支 `zag/<名字>`，在里面按 profile 起一个 worker（见下面“可用的 worker profile”），任务就是它的第一条输入。名字会成为分支名和目录名。
- `{zag} ls`：所有 agent 的实时状态和待投递消息数（`queued=`）。
- `{zag} send --to <名字> "<消息>"`：消息排队，等对方空闲时输入进去；对方保留之前的上下文。
- `{zag} diff <名字>`：worker 相对 base 的全部改动（提交、未提交、新文件），不含报告文件和被 gitignore 的文件。
- `{zag} merge <名字>`：把同一份改动以**未提交**形式应用到主工作区（3-way）。先在索引副本上试，有冲突就什么都不写、报错返回。
- `{zag} rm [--force] <名字>`：关掉 worker，删除它的 worktree 和分支。有未 merge 的改动、或 merge 之后又有新改动时会拒绝，除非 `--force`。

## worker 能看到什么

- worktree 用普通的 `git worktree add` 建出，tracked 文件只有 base 提交时的内容（主工作区里**未提交的改动它看不到**）。配置 `clone = "auto"`（默认）且文件系统支持 CoW 克隆时，主工作区里被 gitignore 的条目（排除 `clone_exclude` 后）会额外克隆一份独立副本进去，并把与 base 相同的 tracked 文件 mtime 对齐到主工作区以命中增量构建缓存；否则照常启动，只是没有这些缓存。
- 只有你写在任务和消息里的内容，看不到你和用户的对话。
- zag 的 worker 规则（下面的报告协议、worktree 位置）：codex 通过 `developer_instructions`、claude 通过 system prompt 拿到，agy 通过 `--add-dir` 目录里的 `GEMINI.md` 进入系统指令。
- worker 以自动权限模式运行，仍可能卡在权限确认框上，见下面“确认框”。默认设置下 codex worker 在沙箱里：只能写自己的 worktree 和临时目录，联网、`git commit` 这类越界操作由 codex 的自动审核放行或拒绝。

## merge 的后果

- 改动直接写进用户的主工作区，和用户自己未提交的改动混在一起，之后很难再干净地分开或撤销。
- 每个 worker 的补丁都相对它自己的 base。几个 worker 改了同一处，先 merge 的成功，后面的会冲突。
- worker 的提交在 merge 时被压平成未提交的改动，提交信息不会保留。

## 通知

以 `[zag]` 开头的输入由 zag 送来，不是用户写的。它们**只在你空闲时投递**：你在跑命令（包括 sleep 或轮询循环）期间会一直排队，结束本轮后才会送到。
- `worker X 停下了（本轮开始于 <秒>）。报告：<路径>`：worker 每结束一轮都会发，不管它有没有更新报告。`<秒>` 是这一轮开始的 Unix 时间（向上取整到秒，开始时间未知时不带括号这部分）；报告的修改时间（`stat -c %Y <路径>`）小于它，说明这一轮没写，文件里是更早的内容；文件不存在则是从没写过。读得晚的话，文件可能已被之后的一轮改写。报告第一行是 `done`（做完了或确定做不了）或 `ask`（有问题要问），后面是详情。
- `worker X 卡在确认框（…）`：它在等人回答权限确认框，怎么处理见下面“确认框”；确认框消失后，还没投递的这条会被撤回。
- `worker X 报错了：…` / `worker X 的 pane 已退出或被关闭`：worker 出错，或进程已不在。
- `来自 X 的消息：…`：某个 agent 用 `zag send` 发给你的。
{profiles}{approvals}{attribution}{code_review}
"#
    )
}

pub fn worker(name: &str, boss: &str, worktree: &str, branch: &str, agent: &str) -> String {
    let code_review = code_review(agent);
    let attribution = commit_attribution(agent);
    format!(
        r#"# zag 工作台：你是 worker `{name}`

（以下是 zag 的环境说明和报告协议，不是任务本身。）

你由 boss（另一个 agent，用户在和它对话）通过 zag 派发，在独立 git worktree `{worktree}`（分支 `{branch}`）里工作。
你在一个后台 tab 里，用户平时不看；在对话里提的问题没有人会看到。

## 环境

- worktree 用普通的 `git worktree add` 从派发时的提交建出：主工作区里未提交的改动不在这里。配置 `clone = "auto"`（默认）且文件系统支持 CoW 克隆时，主工作区里被 gitignore 的条目（排除 `clone_exclude` 后）已额外克隆为独立副本（之后互不影响），且与 base 相同的 tracked 文件 mtime 已对齐主工作区以命中增量构建缓存；否则照常工作，只是没有这些缓存。
- boss 只通过 `zag diff` / `zag merge` 拿你的成果：这个 worktree 相对派发点的全部改动（提交、未提交、新文件，不含报告文件和被 gitignore 的文件）。worktree 外的改动它拿不到；你的提交在 merge 时会被压平，提交信息不保留。
- 遇到权限确认框时你会停在那里：boss 会被通知，可能替你批准一次、拒绝（会中断你这一轮，随后通常发来原因和下一步），也可能要等用户；用户不在这个 tab。
- 派发和合并由 boss 统一负责。发现可以独立推进的子任务，写进报告交给 boss 分配。zag 命令操作的是整个会话里的所有 agent（`rm` 会删 worktree），汇报和等待都不需要它们。

## 协议

boss 看不到你的对话和命令输出，只看 diff 和报告文件 `{worktree}/.zag-report.md`。你每次停下，zag 都会通知 boss 去读它，并附上这一轮开始的时间；文件修改时间早于它，boss 就知道这一轮没有更新、文件里是旧内容。所以每次结束一轮之前覆盖写入它：
- 第一行 `done`：做完了，或确定做不了。
- 第一行 `ask`：需要 boss 回答或决策。
- 后面是详情。改了什么 boss 能从 diff 里看到；看不到的（怎么验证的、结果如何、没做完的、问题本身）只有写在这里它才知道。boss 可能在任务里对内容另有要求。

boss 的回复会以 ``[zag] 来自 `{boss}` 的消息：`` 开头，作为新输入出现在这里。
{attribution}{code_review}
"#
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_codex_gets_the_native_commit_trailer_once() {
        let cfg = Config::from_layers(&[("built-in".into(), Some(crate::config::DEFAULT.into()))])
            .unwrap();
        for agent in AGENTS {
            for prompt in [
                boss("zag", agent, Ok(&cfg)),
                worker("w", "boss", "/wt", "zag/w", agent),
            ] {
                let trailers: Vec<_> = prompt
                    .lines()
                    .map(str::trim)
                    .filter(|line| line.to_ascii_lowercase().starts_with("co-authored-by:"))
                    .collect();
                if agent == "codex" {
                    assert_eq!(trailers, ["Co-authored-by: Codex <noreply@openai.com>"]);
                    assert!(prompt.contains("本规则不授权提交"));
                } else {
                    assert!(trailers.is_empty());
                }
            }
        }
    }

    #[test]
    fn swarm_is_proactive_and_boss_only() {
        let cfg = Config::from_layers(&[("built-in".into(), Some(crate::config::DEFAULT.into()))])
            .unwrap();
        for agent in AGENTS {
            let b = boss("/bin/zag", agent, Ok(&cfg));
            assert!(b.contains("主动用 `/bin/zag new`") && b.contains("不预设人数上限"));
            assert!(b.contains("多个 Codex") && b.contains("`-p helium`"));
            assert!(
                b.contains("高推理模型独立审查") && b.contains("`/bin/zag diff <名字>` 的实际补丁")
            );
            assert!(!worker("w", "boss", "/wt", "zag/w", agent).contains("主动并行分工"));
        }
        assert!(!boss("zag", "codex", Err("bad config".into())).contains("主动并行分工"));
    }

    #[test]
    fn swarm_respects_enabled_agents_and_profile_overrides() {
        let render = |layer: &str| {
            let cfg = Config::from_layers(&[
                ("built-in".into(), Some(crate::config::DEFAULT.into())),
                ("local".into(), Some(layer.into())),
            ])
            .unwrap();
            boss("zag", &cfg.boss, Ok(&cfg))
        };
        let codex = render(r#"agents = ["codex"]"#);
        assert!(codex.contains("多个 Codex") && !codex.contains("-p helium"));
        let agy = render("agents = ['agy']\nboss = 'neon'\nworker = 'helium'");
        assert!(!agy.contains("多个 Codex") && agy.contains("-p helium"));
        let custom = render("[profiles.helium]\nmodel = 'other'\nuse_for = 'analysis'");
        assert!(!custom.contains("-p helium"));
        assert!(custom.contains("| `helium` | agy | other | medium | analysis |"));
    }

    #[test]
    fn signatures_and_profile_table() {
        let cfg = Config::from_layers(&[("built-in".into(), Some(crate::config::DEFAULT.into()))])
            .unwrap();
        let b = boss("zag", "agy", Ok(&cfg));
        assert!(
            b.contains("// gemini: <你的回复>") && !b.contains("{sign}"),
            "{b}"
        );
        assert!(
            b.contains("| `astra`（默认） | codex | gpt-6.3-astra | high |"),
            "{b}"
        );
        // claude is disabled: neither its profiles nor its name are offered.
        assert!(!b.contains("| claude |"), "{b}");
        assert!(b.contains("[--agent codex|agy]"), "{b}");
        assert!(b.contains("| `neon` | agy | gemini-4-neon | high |"), "{b}");
        assert!(b.contains("BypassSandbox: true"), "{b}");
        assert!(b.contains("GEMINI.md") && !b.contains("淡忘"), "{b}");
        let b = boss("zag", "codex", Ok(&cfg));
        assert!(
            b.contains("require_escalated") && b.contains("// codex: <你的回复>"),
            "{b}"
        );
        assert!(!b.contains("BypassSandbox"), "{b}");
        let b = boss("zag", "claude", Err("bad toml".into()));
        assert!(
            b.contains("读取 zag 配置失败：bad toml") && b.contains("// claude: <你的回复>"),
            "{b}"
        );
        assert!(
            !b.contains("BypassSandbox") && !b.contains("require_escalated"),
            "{b}"
        );
        assert!(worker("w", "boss", "/wt", "zag/w", "agy").contains("// gemini: <你的回复>"));
        // Config error: the user answers prompts.
        assert!(
            b.contains("## 确认框") && b.contains(r#"`approvals = "user"`"#),
            "{b}"
        );
        assert!(worker("w", "boss", "/wt", "zag/w", "claude").contains("// claude: <你的回复>"));
    }

    #[test]
    fn approvals_policy() {
        let mut cfg =
            Config::from_layers(&[("built-in".into(), Some(crate::config::DEFAULT.into()))])
                .unwrap();
        let b = boss("/bin/zag", "claude", Ok(&cfg));
        assert!(
            b.contains(r#"`approvals = "boss"`：确认框由你判断"#)
                && b.contains("`/bin/zag approve <名字>"),
            "{b}"
        );
        assert!(!b.contains("只有用户能"), "{b}");
        // After the profiles, before the CR convention.
        let (p, a, c) = (
            b.find("## 可用的 worker profile").unwrap(),
            b.find("## 确认框").unwrap(),
            b.find("## 代码里的 CR").unwrap(),
        );
        assert!(p < a && a < c);
        cfg.approvals = "user".into();
        let b = boss("zag", "claude", Ok(&cfg));
        assert!(
            b.contains(r#"`approvals = "user"`：确认框由用户处理"#)
                && !b.contains("确认框由你判断"),
            "{b}"
        );
    }
}
