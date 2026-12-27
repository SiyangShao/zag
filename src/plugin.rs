//! The CLI side of zag's zellij plugin: ship it, load it, talk to it over `zellij pipe`.

use crate::store::Store;
use anyhow::{Context, Result, bail};
use serde_json::json;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// Built by `build.sh` before the CLI; shipped inside the zag binary.
const WASM: &[u8] = include_bytes!(concat!(
    env!("CARGO_MANIFEST_DIR"),
    "/plugin/target/wasm32-wasip1/release/zag-plugin.wasm"
));

/// Where the plugin lives on disk (rewritten when this binary carries a different build).
fn path() -> Result<PathBuf> {
    let base = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))
        .context("no HOME")?;
    let p = base.join("zag").join("zag-plugin.wasm");
    if std::fs::read(&p).ok().as_deref() != Some(WASM) {
        std::fs::create_dir_all(p.parent().unwrap())?;
        // Write aside and rename: zellij (or another zag) may be reading the file right now.
        let tmp = p.with_extension(format!("wasm.{}", std::process::id()));
        std::fs::write(&tmp, WASM)?;
        std::fs::rename(&tmp, &p)?;
    }
    Ok(p)
}

fn url() -> Result<String> {
    Ok(format!("file:{}", path()?.display()))
}

/// One request to the plugin. `zellij pipe` blocks until the plugin answers; never wait forever.
pub fn call(session: &str, name: &str, payload: &str) -> Result<String> {
    let mut child = Command::new("zellij")
        .args([
            "--session",
            session,
            "pipe",
            "--plugin",
            &url()?,
            "--name",
            name,
            "--",
            payload,
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .context("running zellij pipe")?;
    let start = Instant::now();
    loop {
        if let Some(status) = child.try_wait()? {
            if !status.success() {
                // e.g. no such session: without this the caller would take "" for an answer.
                let mut err = String::new();
                let _ = child.stderr.take().unwrap().read_to_string(&mut err);
                bail!("zellij pipe {name} failed ({status}): {}", err.trim());
            }
            break;
        }
        if start.elapsed() > Duration::from_secs(8) {
            let _ = child.kill();
            bail!(
                "zag plugin did not answer (still waiting for permission? run `zag` in a zellij tab to grant it)"
            );
        }
        std::thread::sleep(Duration::from_millis(30));
    }
    let mut out = String::new();
    child.stdout.take().unwrap().read_to_string(&mut out)?;
    let out = out.trim().to_string();
    if let Some(e) = out.strip_prefix("error: ") {
        bail!("{e}");
    }
    Ok(out)
}

/// Load the plugin and make sure it may work. The first time, zellij asks the user for permission
/// in a floating pane; wait for that.
pub fn ensure(session: &str) -> Result<()> {
    // A freshly started instance answers before zellij has handed it its cached permissions, so
    // give it a moment: only a permission the user never granted should open the prompt.
    let start = Instant::now();
    loop {
        match call(session, "ping", "{}") {
            Ok(s) if s.starts_with("granted=true") => return Ok(()),
            Ok(s) if s.starts_with("granted=false") => break,
            _ if start.elapsed() > Duration::from_secs(2) => break,
            _ => std::thread::sleep(Duration::from_millis(100)),
        }
    }
    // The ping above already started the session's shared instance, waiting for a permission
    // prompt the user cannot see. Show the prompt in a floating slot of that same instance, then
    // close the slot again; the instance keeps running in its background slot.
    let out = Command::new("zellij")
        .args([
            "--session",
            session,
            "action",
            "launch-plugin",
            "--floating",
            &url()?,
        ])
        .output()?;
    if !out.status.success() {
        bail!(
            "loading zag plugin: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    let floating = String::from_utf8_lossy(&out.stdout).trim().to_string();
    eprintln!("zag: 第一次使用，请在浮动窗口里给 zag 插件授权（按 y）。");
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(120) {
        if call(session, "ping", "{}").is_ok_and(|s| s.starts_with("granted=true")) {
            let _ = Command::new("zellij")
                .args([
                    "--session",
                    session,
                    "action",
                    "close-pane",
                    "--pane-id",
                    &floating,
                ])
                .output();
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
    bail!("zag plugin was not granted permission")
}

pub fn agent_json(
    key: &str,
    name: &str,
    role: &str,
    boss: Option<&str>,
    worktree: Option<&str>,
    profile: Option<&str>,
) -> String {
    json!({ "pane": key, "name": name, "role": role, "boss": boss, "worktree": worktree, "profile": profile }).to_string()
}

/// Re-teach the plugin our agents (it forgets them if zellij restarts); it keeps what it has.
pub fn sync(session: &str, store: &Store) -> Result<()> {
    let agents: Vec<serde_json::Value> = store
        .panes()?
        .into_iter()
        .filter_map(|(key, r)| {
            let name = r.aliases.first()?.clone();
            Some(json!({
                "pane": key, "name": name, "role": r.role?, "boss": r.boss, "worktree": r.worktree, "profile": r.profile,
            }))
        })
        .collect();
    call(
        session,
        "sync",
        &serde_json::Value::Array(agents).to_string(),
    )?;
    Ok(())
}
