//! The CLI side of zag's zellij plugin: ship it, load it, talk to it over `zellij pipe`.

use crate::store::Store;
use anyhow::{Context, Result, bail};
use nix::errno::Errno;
use nix::poll::{PollFd, PollFlags, PollTimeout, poll};
use serde_json::json;
use std::os::fd::{AsFd, AsRawFd};
use std::path::PathBuf;
use std::process::{Child, Command, Output, Stdio};
use std::sync::OnceLock;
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

fn url() -> Result<&'static str> {
    // A CLI invocation can poll many times. Verify the embedded WASM once
    // per invocation and leave failed installations retryable.
    static URL: OnceLock<String> = OnceLock::new();
    if let Some(url) = URL.get() {
        return Ok(url);
    }
    let path = path()?;
    Ok(URL.get_or_init(|| format!("file:{}", path.display())))
}

/// One request to the plugin. `zellij pipe` blocks until the plugin answers; never wait forever.
pub fn call(session: &str, name: &str, payload: &str) -> Result<String> {
    let mut child = Command::new("zellij")
        .args([
            "--session",
            session,
            "pipe",
            "--plugin",
            url()?,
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
    pipe_response(&mut child, name, Duration::from_secs(8))
}

fn pipe_response(child: &mut Child, name: &str, timeout: Duration) -> Result<String> {
    let output = wait_pipe(child, timeout).inspect_err(|_| {
        let _ = child.kill();
        let _ = child.wait();
    })?;
    let status = output.status;
    if !status.success() {
        // e.g. no such session: without this the caller would take "" for an answer.
        let err = String::from_utf8_lossy(&output.stderr);
        bail!("zellij pipe {name} failed ({status}): {}", err.trim());
    }
    let out = String::from_utf8(output.stdout)?;
    let out = out.trim();
    if let Some(e) = out.strip_prefix("error: ") {
        bail!("{e}");
    }
    if out.is_empty() && !matches!(name, "ls" | "sync") {
        bail!("zag plugin returned no reply to {name}");
    }
    Ok(out.to_owned())
}

// Drain both pipes as the command runs. Keep the deadline even if a descendant
// inherits a writer, or the command closes both pipes before exiting.
fn wait_pipe(child: &mut Child, timeout: Duration) -> Result<Output> {
    let start = Instant::now();
    let out = child.stdout.take().unwrap();
    let err = child.stderr.take().unwrap();
    let mut fds = vec![
        PollFd::new(out.as_fd(), PollFlags::POLLIN),
        PollFd::new(err.as_fd(), PollFlags::POLLIN),
    ];
    let (mut stdout, mut stderr) = (Vec::new(), Vec::new());
    let mut buf = [0; 16 * 1024];
    loop {
        if fds.is_empty()
            && let Some(status) = child.try_wait()?
        {
            return Ok(Output {
                status,
                stdout,
                stderr,
            });
        }
        let left = timeout.saturating_sub(start.elapsed());
        if left.is_zero() {
            bail!(
                "zag plugin did not answer (still waiting for permission? run `zag` in a zellij tab to grant it)"
            );
        }
        if fds.is_empty() {
            std::thread::sleep(left.min(Duration::from_millis(30)));
            continue;
        }
        match poll(&mut fds, PollTimeout::try_from(left)?) {
            Err(Errno::EINTR) => continue,
            result => result?,
        };
        for i in (0..fds.len()).rev() {
            let fd = &fds[i];
            if fd.any() != Some(true) {
                continue;
            }
            match nix::unistd::read(fd, &mut buf) {
                Ok(0) => {
                    fds.remove(i);
                }
                Ok(n) if fd.as_fd().as_raw_fd() == out.as_raw_fd() => {
                    stdout.extend_from_slice(&buf[..n])
                }
                Ok(n) => stderr.extend_from_slice(&buf[..n]),
                Err(Errno::EINTR) => continue,
                Err(e) => return Err(e.into()),
            }
        }
    }
}

fn has_cached_permissions(session: &str) -> bool {
    // A freshly started instance answers before zellij has handed it its cached permissions, so
    // give it a moment: only a permission the user never granted should open the prompt.
    let start = Instant::now();
    loop {
        match call(session, "ping", "{}") {
            Ok(s) if s.starts_with("granted=true") => return true,
            Ok(s) if s.starts_with("granted=false") => return false,
            _ if start.elapsed() > Duration::from_secs(2) => return false,
            _ => std::thread::sleep(Duration::from_millis(100)),
        }
    }
}

/// Load the plugin and make sure it may work. The first time, zellij asks the user for permission
/// in a floating pane; wait for that.
pub fn ensure(session: &str) -> Result<()> {
    if has_cached_permissions(session) {
        return Ok(());
    }
    // The first pipe created a pane slot. Focus that same slot so the
    // user can answer its permission request. The plugin hides it on grant.
    let out = Command::new("zellij")
        .args([
            "--session",
            session,
            "action",
            "launch-or-focus-plugin",
            "--floating",
            url()?,
        ])
        .output()?;
    if !out.status.success() {
        bail!(
            "loading zag plugin: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    eprintln!("zag: 第一次使用，请在浮动窗口里给 zag 插件授权（按 y）。");
    let start = Instant::now();
    while start.elapsed() < Duration::from_secs(120) {
        if call(session, "ping", "{}").is_ok_and(|s| s.starts_with("granted=true")) {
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
    let payload = serde_json::Value::Array(agents).to_string();
    let mut reply = call(session, "sync", &payload)?;
    // After a Zellij restart even cached grants are delivered asynchronously.
    // Only retry this idempotent operation, never a message or a keystroke.
    if reply.is_empty() && has_cached_permissions(session) {
        reply = call(session, "sync", &payload)?;
    }
    if reply != "ok" {
        bail!("zag plugin did not acknowledge sync; check its permissions");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mock_pipe(script: &str) -> Child {
        Command::new("sh")
            .args(["-c", script])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap()
    }

    #[test]
    fn drains_both_pipes_and_uses_the_right_stream() {
        let timeout = Duration::from_secs(3);
        let large = "0".repeat(1024 * 1024);
        let mut ok = mock_pipe("printf '%01048576d' 0 >&2; printf ' reply%01048576d ' 0");
        let reply = pipe_response(&mut ok, "test", timeout).unwrap();
        assert!(reply == format!("reply{large}"));

        let mut failed =
            mock_pipe("printf '%01048576d' 0; printf ' reason%01048576d ' 0 >&2; exit 7");
        let err = pipe_response(&mut failed, "test", timeout).unwrap_err();
        assert!(
            err.to_string() == format!("zellij pipe test failed (exit status: 7): reason{large}")
        );
    }

    #[test]
    fn missing_send_reply_is_never_success() {
        let mut child = mock_pipe("exit 0");
        assert!(pipe_response(&mut child, "send", Duration::from_secs(3)).is_err());
    }

    #[test]
    fn propagates_plugin_error() {
        let mut child = mock_pipe("echo ' error: bad request '");
        let err = pipe_response(&mut child, "test", Duration::from_secs(3)).unwrap_err();
        assert_eq!(err.to_string(), "bad request");
    }

    fn assert_timeout(child: &mut Child) {
        let start = Instant::now();
        let err = pipe_response(child, "test", Duration::from_millis(100)).unwrap_err();
        assert!(err.to_string().starts_with("zag plugin did not answer"));
        assert!(start.elapsed() < Duration::from_secs(2));
        #[cfg(target_os = "linux")]
        assert!(!std::path::Path::new(&format!("/proc/{}", child.id())).exists());
    }

    #[test]
    fn timeout_kills_and_reaps_with_open_or_closed_pipes() {
        for script in ["exec sleep 3", "exec sleep 3 >&- 2>&-"] {
            let mut child = mock_pipe(script);
            assert_timeout(&mut child);
            assert!(!child.try_wait().unwrap().unwrap().success());
        }
    }

    #[test]
    fn timeout_also_bounds_reads_after_exit() {
        // Simulate an inherited writer without orphaning a background process.
        let mut writer = mock_pipe("exec sleep 3");
        let mut child = mock_pipe("exit 0");
        assert!(child.wait().unwrap().success());
        child.stdout = writer.stdout.take();
        assert_timeout(&mut child);
        let _ = writer.kill();
        writer.wait().unwrap();
    }
}
