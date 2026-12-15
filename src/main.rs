mod flow;
mod plugin;
mod prompts;
mod store;
mod zellij;

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use serde_json::json;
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
    /// Start a worker: its own worktree, a pane in the workers tab, an agent with a task.
    New {
        name: String,
        #[arg(long, value_parser = ["claude", "agy"], default_value = "claude")]
        agent: String,
        /// Branch point for the worktree.
        #[arg(long, default_value = "HEAD")]
        base: String,
        prompt: String,
    },
    /// Send a message to an agent; it is typed in when the agent is idle.
    Send {
        #[arg(long)]
        to: String,
        body: String,
    },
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
    /// List zag's agents with their live status.
    Ls,
    /// Print this pane's identity.
    Whoami,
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

fn main() -> Result<()> {
    match Cli::parse().cmd.unwrap_or(Cmd::Up { no_focus: false }) {
        Cmd::Up { no_focus } => flow::up(no_focus),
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
        Cmd::Send { to, body } => {
            plugin::sync(session, store)?;
            println!("{}", plugin::call(session, "send", &json!({ "from": me, "to": to, "body": body }).to_string())?);
        }
        Cmd::Ls => {
            plugin::sync(session, store)?;
            print!("{}", plugin::call(session, "ls", "{}")?);
        }
        Cmd::New { name, agent, base, prompt } => flow::new(store, session, me, &name, &agent, &base, &prompt)?,
        Cmd::Diff { name } => flow::diff(store, &name)?,
        Cmd::Merge { name } => flow::merge(store, &name)?,
        Cmd::Rm { name, force } => flow::rm(store, session, &name, force)?,
        Cmd::Up { .. } | Cmd::Run { .. } => unreachable!(),
    }
    Ok(())
}
