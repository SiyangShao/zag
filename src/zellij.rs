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
    pub title: String,
    #[serde(default)]
    pub exited: bool,
    #[serde(default)]
    pub tab_id: Option<u64>,
    #[serde(default)]
    pub program_status: Vec<ProgramStatus>,
}

#[derive(Debug, Deserialize)]
pub struct ProgramStatus {
    pub state: Option<String>,
    pub kind: Option<String>,
    pub app: Option<String>,
    pub msg: Option<String>,
}

impl Pane {
    pub fn key(&self) -> String {
        format!("terminal_{}", self.id)
    }

    /// The pane's own top-level program status (first record without a child id).
    pub fn status(&self) -> Option<&ProgramStatus> {
        self.program_status.first()
    }

    /// `state[:kind]`, or `-` when the program reports nothing.
    pub fn status_label(&self) -> String {
        match self.status() {
            Some(ProgramStatus { state: Some(s), kind: Some(k), .. }) => format!("{s}:{k}"),
            Some(ProgramStatus { state: Some(s), .. }) => s.clone(),
            _ => "-".into(),
        }
    }

    /// Safe to type into: the program says it is waiting at its prompt.
    /// Working / Blocked (permission, question) / no report at all => not safe.
    pub fn is_idle(&self) -> bool {
        matches!(
            self.status().and_then(|s| s.state.as_deref()).map(str::to_ascii_lowercase).as_deref(),
            Some("idle" | "done" | "error")
        )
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
        bail!("zellij action {} failed: {}", args.first().unwrap_or(&""), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn list_panes(session: &str) -> Result<Vec<Pane>> {
    let json = action(session, &["list-panes", "--json", "--all"])?;
    let panes: Vec<Pane> = serde_json::from_str(&json).context("parsing list-panes json")?;
    Ok(panes.into_iter().filter(|p| !p.is_plugin).collect())
}

pub fn find_pane(session: &str, key: &str) -> Result<Option<Pane>> {
    Ok(list_panes(session)?.into_iter().find(|p| p.key() == key && !p.exited))
}


/// Submit one line of text into a pane's prompt.
/// `ZAG_INJECT=chars` switches from bracketed paste to plain typing (for testing).
pub fn inject_line(session: &str, key: &str, text: &str) -> Result<()> {
    let method = std::env::var("ZAG_INJECT").unwrap_or_else(|_| "paste".into());
    let verb = if method == "chars" { "write-chars" } else { "paste" };
    action(session, &[verb, "--pane-id", key, text])?;
    // Give the TUI a moment to finish handling the paste before Enter arrives.
    std::thread::sleep(std::time::Duration::from_millis(150));
    action(session, &["send-keys", "--pane-id", key, "Enter"])?;
    Ok(())
}

fn parse_pane_key(out: &str) -> Result<String> {
    pane_key(out.trim()).with_context(|| format!("unexpected new-pane output: {out:?}"))
}

/// Open a pane stacked onto pane `anchor` (an existing worker), without stealing focus.
pub fn new_pane_stacked(session: &str, anchor: &str, name: &str, cwd: &str, cmd: &[String]) -> Result<String> {
    let mut args: Vec<&str> =
        vec!["new-pane", "--stacked", "--near-current-pane", "--no-focus", "--name", name, "--cwd", cwd, "--"];
    args.extend(cmd.iter().map(String::as_str));
    parse_pane_key(&action_as(session, Some(anchor), &args)?)
}

/// Open a tab running `cmd`; returns the tab id.
pub fn new_tab_cmd(session: &str, tab: &str, cwd: &str, cmd: &[String], no_focus: bool) -> Result<u64> {
    let mut args: Vec<&str> = vec!["new-tab", "--name", tab, "--cwd", cwd];
    if no_focus {
        args.push("--no-focus");
    }
    args.push("--");
    args.extend(cmd.iter().map(String::as_str));
    action(session, &args)?.trim().parse().context("unexpected new-tab output")
}

/// A background tab whose only pane runs `cmd`; the pane gets `pane_name`. Returns the pane key.
pub fn new_tab_pane(session: &str, tab: &str, pane_name: &str, cwd: &str, cmd: &[String]) -> Result<String> {
    let tab_id = new_tab_cmd(session, tab, cwd, cmd, true)?;
    for _ in 0..20 {
        if let Some(p) = list_panes(session)?.into_iter().find(|p| p.tab_id == Some(tab_id)) {
            let key = p.key();
            action(session, &["rename-pane", "--pane-id", &key, pane_name])?;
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
