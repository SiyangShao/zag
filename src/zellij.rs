//! Thin wrapper over `zellij action ...`.

use anyhow::{Context, Result, bail};
use serde::Deserialize;
use std::process::Command;

/// Who am I: the zellij session and this pane's key (`terminal_<id>`).
pub fn me() -> Option<(String, String)> {
    let session = std::env::var("ZELLIJ_SESSION_NAME").ok()?;
    let pane = std::env::var("ZELLIJ_PANE_ID").ok()?;
    Some((session, pane_key(&pane)?))
}

/// Normalize `3`, `terminal_3` to `terminal_3`. Plugin panes are never agents.
pub fn pane_key(s: &str) -> Option<String> {
    let id = s.strip_prefix("terminal_").unwrap_or(s);
    id.parse::<u32>().ok().map(|n| format!("terminal_{n}"))
}

#[derive(Debug, Deserialize)]
pub struct Pane {
    pub id: u32,
    pub is_plugin: bool,
    #[serde(default)]
    pub exited: bool,
    #[serde(default)]
    pub tab_id: Option<u64>,
    pub terminal_command: Option<String>,
}

impl Pane {
    // Zellij 0.46 PaneInfo.terminal_command is RunCommand::to_string()
    // for the original command. pane_command can already be the agent.
    pub fn launched_via(&self, socket: &str) -> bool {
        self.terminal_command
            .as_deref()
            .and_then(|cmd| cmd.split_once(" _env "))
            .and_then(|(_, args)| args.split_once(" -- "))
            .is_some_and(|(path, _)| path == socket)
    }

    pub fn key(&self) -> String {
        format!("terminal_{}", self.id)
    }
}

fn action(session: &str, args: &[&str]) -> Result<String> {
    action_as(session, None, args)
}

/// Run an action as if from pane `as_pane` (zellij reads ZELLIJ_PANE_ID for "current pane").
fn action_as(session: &str, as_pane: Option<&str>, args: &[&str]) -> Result<String> {
    let mut cmd = Command::new("zellij");
    cmd.arg("--session").arg(session).arg("action").args(args);
    if let Some(p) = as_pane {
        cmd.env("ZELLIJ_PANE_ID", p.strip_prefix("terminal_").unwrap_or(p));
    }
    let out = cmd.output().context("running zellij")?;
    if !out.status.success() {
        bail!(
            "zellij action {} failed: {}",
            args.first().unwrap_or(&""),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn list_panes(session: &str) -> Result<Vec<Pane>> {
    let json = action(session, &["list-panes", "--json", "--all"])?;
    let panes: Vec<Pane> = serde_json::from_str(&json).context("parsing list-panes json")?;
    Ok(panes.into_iter().filter(|p| !p.is_plugin).collect())
}

pub fn find_pane(session: &str, key: &str) -> Result<Option<Pane>> {
    Ok(list_panes(session)?
        .into_iter()
        .find(|p| p.key() == key && !p.exited))
}

fn parse_pane_key(out: &str) -> Result<String> {
    pane_key(out.trim()).with_context(|| format!("unexpected new-pane output: {out:?}"))
}

/// Open a pane stacked onto pane `anchor` (an existing worker), without stealing focus.
pub fn new_pane_stacked(
    session: &str,
    anchor: &str,
    name: &str,
    cwd: &str,
    cmd: &[String],
) -> Result<String> {
    let mut args: Vec<&str> = vec![
        "new-pane",
        "--stacked",
        "--near-current-pane",
        "--no-focus",
        "--name",
        name,
        "--cwd",
        cwd,
        "--",
    ];
    args.extend(cmd.iter().map(String::as_str));
    parse_pane_key(&action_as(session, Some(anchor), &args)?)
}

/// Open a tab running `cmd`; returns the tab id.
pub fn new_tab_cmd(
    session: &str,
    tab: &str,
    cwd: &str,
    cmd: &[String],
    no_focus: bool,
) -> Result<u64> {
    let mut args: Vec<&str> = vec!["new-tab", "--name", tab, "--cwd", cwd];
    if no_focus {
        args.push("--no-focus");
    }
    args.push("--");
    args.extend(cmd.iter().map(String::as_str));
    action(session, &args)?
        .trim()
        .parse()
        .context("unexpected new-tab output")
}

pub fn rename_initial_tab(session: &str, name: &str) -> Result<()> {
    action(session, &["rename-tab", "--tab-id", "0", name])?;
    Ok(())
}

/// Name the worker pane only after its environment handoff has completed.
pub fn name_tab_pane(session: &str, tab_id: u64, pane_name: &str, socket: &str) -> Result<String> {
    for _ in 0..20 {
        if let Some(p) = list_panes(session)?
            .into_iter()
            .find(|p| !p.exited && p.tab_id == Some(tab_id) && p.launched_via(socket))
        {
            let key = p.key();
            if let Err(e) = action(session, &["rename-pane", "--pane-id", &key, pane_name]) {
                eprintln!("zag: warning: could not rename {key}: {e:#}");
            }
            return Ok(key);
        }
        std::thread::sleep(std::time::Duration::from_millis(150));
    }
    bail!("new tab's pane did not show up")
}

pub fn close(session: &str, key: &str) -> Result<()> {
    action(session, &["close-pane", "--pane-id", key])?;
    Ok(())
}

/// What pane `key` shows now (`full`: with its scrollback), as plain text.
pub fn dump_screen(session: &str, key: &str, full: bool) -> Result<String> {
    let mut args = vec!["dump-screen", "--pane-id", key];
    if full {
        args.push("--full");
    }
    action(session, &args)
}

/// Type `chars` into pane `key`, as if from the keyboard.
pub fn write_chars(session: &str, key: &str, chars: &str) -> Result<()> {
    action(session, &["write-chars", "--pane-id", key, chars])?;
    Ok(())
}

/// Write raw bytes to pane `key` (e.g. 27 for Esc).
pub fn write_bytes(session: &str, key: &str, bytes: &[u8]) -> Result<()> {
    let bytes: Vec<String> = bytes.iter().map(u8::to_string).collect();
    let mut args = vec!["write", "--pane-id", key];
    args.extend(bytes.iter().map(String::as_str));
    action(session, &args)?;
    Ok(())
}
