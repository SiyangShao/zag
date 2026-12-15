mod hook;
mod store;
mod zellij;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use std::process::Command;
use store::Store;

/// Thin multi-agent glue for zellij: worktree tabs + mailboxes + status-gated wake-ups.
#[derive(Parser)]
#[command(name = "zag")]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Create a worktree, open it in a new tab and start an agent there with a prompt.
    New {
        name: String,
        #[arg(long, value_parser = ["claude", "codex", "agy"])]
        agent: String,
        /// Branch point for the worktree.
        #[arg(long, default_value = "HEAD")]
        base: String,
        prompt: String,
    },
    /// Leave mail for a pane, and wake it if it is idle.
    Send {
        #[arg(long)]
        to: String,
        #[arg(long = "type", default_value = "msg")]
        kind: String,
        /// Inject the wake-up line even if the pane is not idle (for testing what breaks).
        #[arg(long)]
        force: bool,
        body: String,
    },
    /// Print this pane's unread mail and mark it read.
    Check,
    /// Give this pane an alias others can `--to`.
    Name { alias: String },
    /// List panes, their agent status and unread mail.
    Ls,
    /// Print this pane's identity.
    Whoami,
    /// Hook entry points (called by agents, not by you).
    Hook {
        #[command(subcommand)]
        which: HookCmd,
    },
    /// Hook configuration helpers.
    Hooks {
        #[command(subcommand)]
        which: HooksCmd,
    },
}

#[derive(Subcommand)]
enum HookCmd {
    Stop {
        #[arg(long)]
        agent: String,
    },
}

#[derive(Subcommand)]
enum HooksCmd {
    /// Install the Claude Code Stop hook into <dir>/.claude/settings.local.json.
    Install {
        #[arg(default_value = ".")]
        dir: PathBuf,
    },
    /// Print the hook snippet for codex or agy (their hook files are global).
    Print { agent: String },
}

fn main() -> Result<()> {
    match Cli::parse().cmd {
        Cmd::Hook { which: HookCmd::Stop { agent } } => hook::stop(&agent),
        Cmd::Hooks { which: HooksCmd::Install { dir } } => hook::install_claude(&dir),
        Cmd::Hooks { which: HooksCmd::Print { agent } } => hook::print(&agent),
        cmd => {
            let (session, me) = zellij::me().context("not inside a zellij pane")?;
            let store = Store::open(&session)?;
            run(cmd, &store, &session, &me)
        }
    }
}

fn run(cmd: Cmd, store: &Store, session: &str, me: &str) -> Result<()> {
    match cmd {
        Cmd::Whoami => {
            println!("{session} {me} {}", store.alias_of(me).unwrap_or_default());
            println!("state: {}", store.root().display());
        }
        Cmd::Name { alias } => {
            store.set_alias(me, &alias)?;
            println!("{me} is now {alias:?}");
        }
        Cmd::Send { to, kind, force, body } => {
            let to = store.resolve(&to)?;
            {
                let _lock = store.lock()?;
                store.post(&to, me, &kind, &body)?;
            }
            println!("{}", notify(store, session, &to, force)?);
        }
        Cmd::Check => {
            let _lock = store.lock()?;
            let mut mails = store.unread(me)?;
            if mails.is_empty() {
                println!("no new mail");
            }
            for m in &mut mails {
                println!("{}\n", m.render());
                m.read = true;
                store.update(m)?;
            }
        }
        Cmd::Ls => ls(store, session)?,
        Cmd::New { name, agent, base, prompt } => new(store, session, me, &name, &agent, &base, &prompt)?,
        Cmd::Hook { .. } | Cmd::Hooks { .. } => unreachable!(),
    }
    Ok(())
}

/// Delivery path A: if the target is idle, type a one-line wake-up into its prompt.
/// The mail itself stays unread until the agent runs `zag check` (or its Stop hook delivers it).
fn notify(store: &Store, session: &str, to: &str, force: bool) -> Result<String> {
    let _lock = store.lock()?;
    let mut mails = store.unread(to)?;
    if mails.is_empty() {
        return Ok("delivered already".into());
    }
    let Some(pane) = zellij::find_pane(session, to)? else {
        return Ok(format!("queued: {to} is not a live pane"));
    };
    let status = pane.status_label();
    if !(pane.is_idle() || force) {
        store.log(&format!("notify {to}: queued, status={status}"));
        return Ok(format!("queued: {to} is {status}; its Stop hook will deliver"));
    }
    let line = format!("[zag] 你有 {} 封新消息，运行 `{} check` 查看并处理。", mails.len(), zag_bin());
    zellij::inject_line(session, to, &line)?;
    for m in &mut mails {
        m.notified += 1;
        store.update(m)?;
    }
    store.log(&format!("notify {to}: injected, status={status} force={force}"));
    Ok(format!("woke {to} (was {status}{})", if force { ", forced" } else { "" }))
}

/// Absolute path of this binary: panes zellij spawns may not have it on PATH.
pub fn zag_bin() -> String {
    std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "zag".into())
}

fn ls(store: &Store, session: &str) -> Result<()> {
    println!("{:<12} {:<14} {:<7} {:<18} {:>6}  msg/title", "pane", "alias", "kind", "status", "unread");
    for p in zellij::list_panes(session)?.iter().filter(|p| !p.exited) {
        let key = p.key();
        let rec = store.pane(&key)?;
        println!(
            "{:<12} {:<14} {:<7} {:<18} {:>6}  {}",
            key,
            rec.aliases.join(","),
            rec.kind.as_deref().or(p.status().and_then(|s| s.app.as_deref())).unwrap_or("-"),
            p.status_label(),
            store.unread(&key)?.len(),
            p.status().and_then(|s| s.msg.as_deref()).unwrap_or(&p.title)
        );
    }
    Ok(())
}

fn git(args: &[&str]) -> Result<String> {
    let out = Command::new("git").args(args).output()?;
    if !out.status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
}

fn new(store: &Store, session: &str, me: &str, name: &str, agent: &str, base: &str, prompt: &str) -> Result<()> {
    if store.resolve(name).is_ok() {
        bail!("{name:?} is already taken");
    }
    let top = PathBuf::from(git(&["rev-parse", "--show-toplevel"])?);
    let repo = top.file_name().context("repo has no name")?.to_string_lossy();
    let wt = top.parent().context("repo has no parent")?.join(format!("{repo}.wt")).join(name);
    let wt_s = wt.to_string_lossy().to_string();
    let branch = format!("zag/{name}");
    git(&["worktree", "add", "-b", &branch, &wt_s, base])?;
    if agent == "claude" {
        hook::install_claude(&wt)?;
    }

    let boss = store.alias_of(me).unwrap_or_else(|| me.to_string());
    let bin = zag_bin();
    let full = format!(
        "{prompt}\n\n---\n[zag] 你是 worker `{name}`，在独立 worktree {wt_s}（分支 {branch}）里工作，由 `{boss}` 派发。\n\
         完成（或确定无法完成）时运行：\n  {bin} send --to {boss} --type done \"<总结：做了什么、改了哪些文件、遗留问题>\"\n\
         需要提问时用 --type ask，然后结束本轮等待回复（回复会自动送达）。"
    );
    let cmd: Vec<String> = match agent {
        "claude" => vec!["claude".into(), full],
        "codex" => vec!["codex".into(), full],
        "agy" => vec!["agy".into(), "-i".into(), full],
        _ => unreachable!(),
    };
    // Commands zellij spawns get the zellij server's environment, whose PATH may be much thinner
    // than ours (e.g. no ~/.cargo/bin, so neither `zag` nor `zellij` resolve). Hand ours down.
    let mut cmd = cmd;
    if let Ok(path) = std::env::var("PATH") {
        cmd.splice(0..0, ["env".to_string(), format!("PATH={path}")]);
    }
    let tab = zellij::new_tab(session, name, &wt_s, &cmd)?;

    let mut pane = None;
    for _ in 0..20 {
        pane = zellij::list_panes(session)?.into_iter().find(|p| p.tab_id == Some(tab));
        if pane.is_some() {
            break;
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
    let key = pane.context("new tab's pane did not show up")?.key();
    {
        let _lock = store.lock()?;
        store.set_alias(&key, name)?;
        let mut rec = store.pane(&key)?;
        rec.kind = Some(agent.into());
        rec.worktree = Some(wt_s.clone());
        store.save_pane(&key, &rec)?;
    }
    println!("{name}: {agent} in {key}, tab {tab}, worktree {wt_s}");
    Ok(())
}
