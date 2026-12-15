//! Agent hooks: the Stop hook handler (delivery path B) and hook config helpers.

use crate::store::Store;
use crate::zellij;
use anyhow::{Context, Result};
use serde_json::{Value, json};
use std::io::Read;
use std::path::Path;

/// Stop hook. Never fails loudly: any error is logged and the agent stops normally.
pub fn stop(agent: &str) -> Result<()> {
    let Some((session, me)) = zellij::me() else { return Ok(()) };
    let store = Store::open(&session)?;
    if let Err(e) = stop_inner(&store, &me, agent) {
        store.log(&format!("hook stop {me} ({agent}) error: {e:#}"));
    }
    Ok(())
}

fn stop_inner(store: &Store, me: &str, agent: &str) -> Result<()> {
    let mut input = String::new();
    std::io::stdin().read_to_string(&mut input)?;
    let payload: Value = serde_json::from_str(&input).unwrap_or(Value::Null);
    let field = |names: &[&str]| names.iter().find_map(|n| payload.get(*n)?.as_str().map(String::from));

    let _lock = store.lock()?;
    let mut rec = store.pane(me)?;
    rec.kind.get_or_insert_with(|| agent.to_string());
    if let Some(id) = field(&["session_id", "conversation_id", "conversationId"]) {
        rec.agent_session_id = Some(id);
    }
    if let Some(msg) = field(&["last_assistant_message"]) {
        rec.last_message = Some(msg);
    }
    store.save_pane(me, &rec)?;

    let mut mails = store.unread(me)?;
    store.log(&format!(
        "hook stop {me} ({agent}) unread={} stop_hook_active={}",
        mails.len(),
        payload.get("stop_hook_active").and_then(Value::as_bool).unwrap_or(false)
    ));
    if mails.is_empty() {
        return Ok(());
    }
    let mut reason = format!("[zag] 你有 {} 封新消息：\n", mails.len());
    for m in &mut mails {
        reason.push_str(&m.render());
        reason.push_str("\n\n");
        m.read = true;
        store.update(m)?;
    }
    reason.push_str(&format!("请处理以上消息。回复用 `{} send --to <发件人> \"...\"`。", crate::zag_bin()));
    // Same shape for every agent on purpose: whether codex / agy honor it is what we are testing.
    println!("{}", json!({ "decision": "block", "reason": reason }));
    Ok(())
}

fn hook_command(agent: &str) -> Result<String> {
    let exe = std::env::current_exe()?;
    Ok(format!("{} hook stop --agent {agent}", exe.display()))
}

/// Add zag's Stop hook to `<dir>/.claude/settings.local.json`, keeping whatever is there.
pub fn install_claude(dir: &Path) -> Result<()> {
    let path = dir.join(".claude/settings.local.json");
    let mut cfg: Value = match std::fs::read(&path) {
        Ok(b) => serde_json::from_slice(&b).with_context(|| format!("parsing {}", path.display()))?,
        Err(_) => json!({}),
    };
    let cmd = hook_command("claude")?;
    let stop = cfg
        .as_object_mut()
        .context("settings is not an object")?
        .entry("hooks")
        .or_insert_with(|| json!({}))
        .as_object_mut()
        .context("hooks is not an object")?
        .entry("Stop")
        .or_insert_with(|| json!([]))
        .as_array_mut()
        .context("hooks.Stop is not an array")?;
    let already = stop.iter().any(|d| d.to_string().contains("hook stop --agent claude"));
    if !already {
        stop.push(json!({ "hooks": [{ "type": "command", "command": cmd, "timeout": 10 }] }));
    }
    std::fs::create_dir_all(path.parent().unwrap())?;
    std::fs::write(&path, serde_json::to_vec_pretty(&cfg)?)?;
    println!("{} {}", if already { "already in" } else { "installed into" }, path.display());
    Ok(())
}

/// Codex and agy only read hooks from global files; print the snippet instead of editing them.
pub fn print(agent: &str) -> Result<()> {
    let cmd = hook_command(agent)?;
    match agent {
        "codex" => {
            println!("# merge into ~/.codex/hooks.json (codex will ask you to review/trust it on next start)");
            let v = json!({ "hooks": { "Stop": [{ "hooks": [{ "type": "command", "command": cmd, "timeout": 10 }] }] } });
            println!("{}", serde_json::to_string_pretty(&v)?);
        }
        "agy" => {
            println!("# merge into ~/.gemini/config/hooks.json");
            let v = json!({ "zag": { "Stop": [{ "type": "command", "command": cmd, "timeout": 10 }] } });
            println!("{}", serde_json::to_string_pretty(&v)?);
        }
        "claude" => println!("use `zag hooks install` (writes .claude/settings.local.json)"),
        other => anyhow::bail!("unknown agent {other}"),
    }
    println!("# the hook is a no-op outside zellij or when there is no mail");
    Ok(())
}
