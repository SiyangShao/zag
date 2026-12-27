mod approve;
mod config;
mod env_wire;
mod flow;
mod git;
mod plugin;
mod prompts;
mod store;
mod zellij;

use anyhow::{Context, Result};
use clap::{Args, Parser, Subcommand};
use serde_json::json;
use store::Store;

/// Multi-agent workbench on zellij. Run `zag` in a git repo to open it.
#[derive(Parser)]
#[command(name = "zag", args_conflicts_with_subcommands = true)]
struct Cli {
    #[command(flatten)]
    up: UpArgs,
    #[command(subcommand)]
    cmd: Option<Cmd>,
}

/// Which agent to start: a profile from the config, and single-field overrides on top.
#[derive(Args, Clone, Default)]
struct AgentOpts {
    /// Profile from the config (see `zag profiles`).
    #[arg(short = 'p', long)]
    profile: Option<String>,
    /// Changing the agent drops profile arguments. Switching to Codex uses astra's model and effort.
    #[arg(long, value_parser = config::AGENTS)]
    agent: Option<String>,
    /// Passed as --model, unchecked; "" passes none.
    #[arg(long)]
    model: Option<String>,
    /// Effort level. Codex uses a dedicated profile or a -c override. "" omits it.
    #[arg(long)]
    effort: Option<String>,
}

impl AgentOpts {
    fn overrides(self) -> config::Overrides {
        config::Overrides {
            profile: self.profile,
            agent: self.agent,
            model: self.model,
            effort: self.effort,
        }
    }
}

#[derive(Args, Clone, Default)]
struct UpArgs {
    #[command(flatten)]
    opts: AgentOpts,
    /// Open the tab without switching to it.
    #[arg(long)]
    no_focus: bool,
}

#[derive(Subcommand)]
enum ConfigCmd {
    /// Write the built-in defaults to ~/.config/zag/config.toml (or the repo's .zag/config.toml).
    Init {
        /// Write <main checkout>/.zag/config.toml (and .zag/.gitignore) instead.
        #[arg(long)]
        project: bool,
    },
}

#[derive(Subcommand)]
enum Cmd {
    /// Open the workbench for the current repo (same as plain `zag`).
    Up(UpArgs),
    /// Start a worker: its own worktree, a pane in the workers tab, an agent with a task.
    New {
        name: String,
        #[command(flatten)]
        opts: AgentOpts,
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
    /// Print what an agent's pane shows now.
    Screen {
        name: String,
        /// Include the scrollback.
        #[arg(long)]
        full: bool,
    },
    /// Approve a worker's confirmation prompt once ("1"), if it still asks about <fragment>.
    Approve {
        name: String,
        /// Part of what the prompt asks about (a command, a file), as `zag screen` showed it.
        fragment: String,
    },
    /// Cancel a worker's confirmation prompt (Esc); the message, if any, is queued for it.
    Deny {
        name: String,
        message: Option<String>,
    },
    /// List the profiles agents can be started with, after merging the config layers.
    Profiles,
    /// Manage zag's config file.
    Config {
        #[command(subcommand)]
        cmd: ConfigCmd,
    },
    /// Print this pane's identity.
    Whoami,
    #[command(name = "_env", hide = true)]
    Inherit {
        socket: String,
        #[arg(last = true, required = true)]
        args: Vec<String>,
    },
    #[command(name = "_run", hide = true)]
    Run {
        name: String,
        #[arg(long)]
        launch_socket: Option<String>,
        /// The resolved profile, as JSON.
        #[arg(long)]
        profile: String,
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
    let cli = Cli::parse();
    match cli.cmd.unwrap_or(Cmd::Up(cli.up)) {
        Cmd::Up(UpArgs { opts, no_focus }) => {
            let cfg = config::Config::load(&std::env::current_dir()?)?;
            let profile = cfg.resolve(&cfg.boss, &opts.overrides())?;
            flow::up(no_focus, &profile, &cfg.pass_env)
        }
        Cmd::Inherit { socket, args } => flow::inherit(&socket, args),
        Cmd::Run {
            name,
            launch_socket,
            profile,
            role,
            boss,
            base,
            repo,
            prompt,
        } => {
            let profile = serde_json::from_str(&profile).context("_run --profile")?;
            flow::run_agent(flow::RunArgs {
                name,
                launch_socket,
                profile,
                role,
                boss,
                base,
                repo,
                prompt,
            })
        }
        Cmd::Profiles => {
            print!(
                "{}",
                config::Config::load(&std::env::current_dir()?)?.describe()
            );
            Ok(())
        }
        Cmd::Config {
            cmd: ConfigCmd::Init { project },
        } => config::init(project),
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
            println!(
                "{}",
                plugin::call(
                    session,
                    "send",
                    &json!({ "from": me, "to": to, "body": body }).to_string()
                )?
            );
        }
        Cmd::Ls => {
            plugin::sync(session, store)?;
            print!("{}", plugin::call(session, "ls", "{}")?);
        }
        Cmd::New {
            name,
            opts,
            base,
            prompt,
        } => {
            let cfg = config::Config::load(&std::env::current_dir()?)?;
            let profile = cfg.resolve(&cfg.worker, &opts.overrides())?;
            flow::new(store, session, me, &name, &profile, &base, &prompt)?
        }
        Cmd::Diff { name } => flow::diff(store, &name)?,
        Cmd::Merge { name } => flow::merge(store, &name)?,
        Cmd::Rm { name, force } => flow::rm(store, session, &name, force)?,
        Cmd::Screen { name, full } => approve::screen(store, session, &name, full)?,
        Cmd::Approve { name, fragment } => approve::approve(store, session, me, &name, &fragment)?,
        Cmd::Deny { name, message } => {
            approve::deny(store, session, me, &name, message.as_deref())?
        }
        Cmd::Up(_) | Cmd::Inherit { .. } | Cmd::Run { .. } | Cmd::Profiles | Cmd::Config { .. } => {
            unreachable!()
        }
    }
    Ok(())
}
