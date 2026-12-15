mod flow;
mod hook;
mod prompts;
mod store;
mod zellij;

pub use flow::zag_bin;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use std::path::PathBuf;
use store::Store;

/// Multi-agent workbench on zellij. Run `zag` in a git repo to open it.
#[derive(Parser)]
#[command(name = "zag")]
struct Cli {
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

#[derive(Subcommand)]
enum Cmd {
    /// Open the workbench for the current repo (same as plain `zag`).
    Up {
        /// Open the tab without switching to it.
        #[arg(long)]
        no_focus: bool,
    },
    /// Start a worker: its own worktree, a pane in the worker stack, an agent with a task.
    New {
        name: String,
        #[arg(long, value_parser = ["claude", "agy"], default_value = "claude")]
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
    /// A worker's whole change since it was dispatched (committed, uncommitted, new files).
    Diff { name: String },
    /// Apply a worker's change to the main checkout, uncommitted.
    Merge { name: String },
    /// Close a worker and delete its worktree and branch.
    Rm {
        name: String,
        #[arg(long)]
        force: bool,
    },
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
    #[command(name = "_run", hide = true)]
    Run {
        name: String,
        agent: String,
        #[arg(long, default_value = "worker")]
        role: String,
        #[arg(long)]
        boss: Option<String>,
        #[arg(long)]
        base: Option<String>,
        #[arg(long)]
        repo: Option<String>,
        #[arg(last = true)]
        prompt: Option<String>,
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
    /// Install the Claude Code Stop hook into <dir>/.claude/settings.local.json (manual setups only).
    Install {
        #[arg(default_value = ".")]
        dir: PathBuf,
    },
    /// Print the hook snippet for agy (its hook file is global).
    Print { agent: String },
}

fn main() -> Result<()> {
    match Cli::parse().cmd.unwrap_or(Cmd::Up { no_focus: false }) {
        Cmd::Up { no_focus } => flow::up(no_focus),
        Cmd::Hook { which: HookCmd::Stop { agent } } => hook::stop(&agent),
        Cmd::Hooks { which: HooksCmd::Install { dir } } => hook::install_claude(&dir),
        Cmd::Hooks { which: HooksCmd::Print { agent } } => hook::print(&agent),
        Cmd::Run { name, agent, role, boss, base, repo, prompt } => {
            flow::run_agent(flow::RunArgs { name, agent, role, boss, base, repo, prompt })
        }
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
        Cmd::New { name, agent, base, prompt } => flow::new(store, session, me, &name, &agent, &base, &prompt)?,
        Cmd::Diff { name } => flow::diff(store, &name)?,
        Cmd::Merge { name } => flow::merge(store, &name)?,
        Cmd::Rm { name, force } => flow::rm(store, session, &name, force)?,
        _ => unreachable!(),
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

fn ls(store: &Store, session: &str) -> Result<()> {
    println!("{:<12} {:<14} {:<7} {:<7} {:<18} {:>6}  msg/title", "pane", "alias", "role", "kind", "status", "unread");
    for p in zellij::list_panes(session)?.iter().filter(|p| !p.exited) {
        let key = p.key();
        let rec = store.pane(&key)?;
        println!(
            "{:<12} {:<14} {:<7} {:<7} {:<18} {:>6}  {}",
            key,
            rec.aliases.join(","),
            rec.role.as_deref().unwrap_or("-"),
            rec.kind.as_deref().or(p.status().and_then(|s| s.app.as_deref())).unwrap_or("-"),
            p.status_label(),
            store.unread(&key)?.len(),
            p.status().and_then(|s| s.msg.as_deref()).unwrap_or(&p.title)
        );
    }
    Ok(())
}
