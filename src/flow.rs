//! The workbench flows: open the boss tab, launch agents in panes, dispatch / diff / merge / remove workers.

use crate::config::{Config, Profile, toml_str};
use crate::store::Store;
use crate::{env_wire, plugin, prompts, zellij};
use anyhow::{Context, Result, bail};
use std::collections::HashSet;
use std::ffi::OsStr;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Absolute path of this binary: panes zellij spawns may not have it on PATH.
pub fn zag_bin() -> String {
    std::env::current_exe()
        .map(|p| p.display().to_string())
        .unwrap_or_else(|_| "zag".into())
}

/// Zellij launches commands in the server's environment. Keep the caller's environment
/// out of pane command lines and saved layouts, which can be visible to other processes.
fn via_zag<T>(
    name: &str,
    args: &[&str],
    pass_env: &[String],
    launch: impl FnOnce(&[String]) -> Result<T>,
) -> Result<T> {
    // The CLI and the pane need to agree on the config, state and plugin directories.
    let paths = [
        "HOME",
        "XDG_CONFIG_HOME",
        "XDG_STATE_HOME",
        "XDG_DATA_HOME",
        "CODEX_HOME",
    ];
    let vars = paths
        .into_iter()
        .chain(
            pass_env
                .iter()
                .map(String::as_str)
                .filter(|k| !paths.contains(k)),
        )
        .filter_map(|key| std::env::var_os(key).map(|value| (key, value)))
        .filter(|(key, value)| {
            !key.starts_with("XDG_") || !paths.contains(key) || Path::new(value).is_absolute()
        })
        .map(|(key, value)| {
            let value = if matches!(key, "CODEX_HOME" | "HOME") && !value.is_empty() {
                std::path::absolute(value)?.into_os_string()
            } else {
                value
            };
            Ok((key.into(), value))
        })
        .collect::<Result<Vec<_>>>()?;
    env_wire::send(vars.into_iter(), |socket| {
        let mut cmd = vec![
            zag_bin(),
            "_env".into(),
            socket.into(),
            "--".into(),
            name.into(),
        ];
        cmd.extend(args.iter().map(|s| s.to_string()));
        launch(&cmd)
    })
}

fn pane_var(key: &OsStr) -> bool {
    let key = key.as_bytes();
    matches!(
        key,
        b"ZELLIJ"
            | b"ZELLIJ_PANE_ID"
            | b"ZELLIJ_SESSION_NAME"
            | b"ZELLIJ_SESSION_ID"
            | b"ZELLIJ_SOCKET_DIR"
            | b"ZELLIJ_CONFIG_DIR"
            | b"ZELLIJ_CONFIG_FILE"
            | b"TERM"
            | b"COLORTERM"
            | b"LINES"
            | b"COLUMNS"
            | b"SHLVL"
            | b"_"
    )
}

// A newly created server inherited the entire calling shell. Copying that environment
// wholesale here would bypass pass_env, even though the socket carries only selected keys.
fn session_var(key: &OsStr) -> bool {
    pane_var(key)
        || matches!(
            key.as_bytes(),
            b"PATH"
                | b"USER"
                | b"LOGNAME"
                | b"SHELL"
                | b"LANG"
                | b"LANGUAGE"
                | b"LC_ALL"
                | b"LC_ADDRESS"
                | b"LC_COLLATE"
                | b"LC_CTYPE"
                | b"LC_IDENTIFICATION"
                | b"LC_MEASUREMENT"
                | b"LC_MESSAGES"
                | b"LC_MONETARY"
                | b"LC_NAME"
                | b"LC_NUMERIC"
                | b"LC_PAPER"
                | b"LC_TELEPHONE"
                | b"LC_TIME"
                | b"TZ"
                | b"TMPDIR"
                | b"TERMINFO"
                | b"TERMINFO_DIRS"
                | b"TERM_PROGRAM"
                | b"TERM_PROGRAM_VERSION"
                | b"XDG_RUNTIME_DIR"
                | b"XDG_CACHE_HOME" // Zellij resolves session names via its cache.
                | b"XDG_SESSION_TYPE"
                | b"SSH_AUTH_SOCK"
                | b"DISPLAY"
                | b"WAYLAND_DISPLAY"
                | b"XAUTHORITY"
                | b"DBUS_SESSION_BUS_ADDRESS"
        )
}

/// Re-exec before _run opens the store, looks up tools or reads configuration.
pub fn inherit(socket: &str, args: Vec<String>) -> Result<()> {
    let caller = env_wire::receive(socket)
        .context("could not receive the launch environment; open a fresh pane with zag")?;
    let mut cmd = Command::new(std::env::current_exe()?);
    cmd.arg("_run")
        .args(args)
        .env_clear()
        .envs(std::env::vars_os().filter(|(k, _)| session_var(k)))
        .envs(caller.into_iter().filter(|(k, _)| !pane_var(k)))
        .env("PWD", std::env::current_dir()?);
    // The new agent has its own terminal, session and checkout.
    for key in [
        "OLDPWD",
        "TTY",
        "GPG_TTY",
        "CLAUDECODE",
        "CLAUDE_CODE_ENTRYPOINT",
        "CODEX_THREAD_ID",
        "CODEX_SESSION_ID",
        "CODEX_TOOL_CALL_ID",
        "GIT_DIR",
        "GIT_WORK_TREE",
        "GIT_INDEX_FILE",
        "GIT_COMMON_DIR",
        "GIT_PREFIX",
        "GIT_OBJECT_DIRECTORY",
        "GIT_ALTERNATE_OBJECT_DIRECTORIES",
    ] {
        cmd.env_remove(key);
    }
    Err(cmd.exec()).context("starting zag in the new pane")
}

pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&git_bytes(dir, args)?)
        .trim_end()
        .to_string())
}

/// `git`, stdout byte-for-byte (patches may hold binary hunks and non-UTF-8 text).
fn git_bytes(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(dir)
        .args(args)
        .output()?;
    if !out.status.success() {
        bail!(
            "git {} failed: {}",
            args.join(" "),
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    Ok(out.stdout)
}

fn repo_top() -> Result<(PathBuf, String)> {
    let top = PathBuf::from(
        git(Path::new("."), &["rev-parse", "--show-toplevel"])
            .context("run zag inside a git repo")?,
    );
    let name = top
        .file_name()
        .context("repo has no name")?
        .to_string_lossy()
        .to_string();
    Ok((top, name))
}

/// `zag` with no arguments: open a tab running the boss for the current repo.
/// It is an ordinary tab (the user's own tab template, bars included); workers get a tab of their own.
pub fn up(no_focus: bool, profile: &Profile, pass_env: &[String]) -> Result<()> {
    let (top, repo) = repo_top()?;
    let top_s = top.display().to_string();
    let tab = format!("zag:{repo}");
    let profile_json = serde_json::to_string(profile)?;
    let boss_args = ["--profile", &profile_json, "--role", "boss"];

    if let Some((session, _)) = zellij::me() {
        // One session may hold the bosses of several repos; each needs a name of its own, or the
        // second would take `boss` away from the first (aliases are unique per session).
        let store = Store::open(&session)?;
        let live: Vec<String> = zellij::list_panes(&session)?
            .iter()
            .filter(|p| !p.exited)
            .map(|p| p.key())
            .collect();
        let taken = |n: &str| store.by_alias(n).is_ok_and(|(k, _)| live.contains(&k));
        let name = ["boss".to_string(), format!("boss-{repo}")]
            .into_iter()
            .find(|n| !taken(n))
            .with_context(|| {
                format!("both `boss` and `boss-{repo}` are open in this session (see `zag ls`)")
            })?;
        profile.prepare_codex_effort()?;
        via_zag(&name, &boss_args, pass_env, |cmd| {
            zellij::new_tab_cmd(&session, &tab, &top_s, cmd, no_focus)
        })?;
        println!("opened tab {tab}: {name} {}", profile.label());
        return Ok(());
    }
    // Not inside zellij: a session of its own, created in the background, then attached.
    let session = format!("zag-{repo}");
    let exists = Command::new("zellij")
        .args(["list-sessions", "--short", "--no-formatting"])
        .output()
        .map(|o| {
            String::from_utf8_lossy(&o.stdout)
                .lines()
                .any(|l| l.trim() == session)
        })
        .unwrap_or(false);
    if !exists {
        profile.prepare_codex_effort()?;
        // A detached server can defer a new tab until a client attaches. Start
        // the boss as the initial command so the handoff can finish before exec.
        via_zag("boss", &boss_args, pass_env, |cmd| {
            let ok = Command::new("zellij")
                .current_dir(&top)
                .args(["attach", "--create-background", &session, "--"])
                .args(cmd)
                .status()?
                .success();
            if !ok {
                bail!("could not create zellij session {session}");
            }
            Ok(())
        })?;
        let _ = zellij::rename_initial_tab(&session, &tab);
    }
    Err(Command::new("zellij").args(["attach", &session]).exec()).context("attaching to zellij")
}

pub struct RunArgs {
    pub name: String,
    pub profile: Profile,
    pub role: String,
    pub boss: Option<String>,
    pub base: Option<String>,
    pub repo: Option<String>,
    pub prompt: Option<String>,
}

/// `zag _run`: the first thing in every agent pane. Registers the pane, then becomes the agent.
pub fn run_agent(a: RunArgs) -> Result<()> {
    let (session, me) = zellij::me().context("not inside a zellij pane")?;
    let store = Store::open(&session)?;
    let cwd = std::env::current_dir()?
        .canonicalize()?
        .display()
        .to_string();
    {
        let _lock = store.lock()?;
        store.set_alias(&me, &a.name)?;
        let mut rec = store.pane(&me)?;
        rec.kind = Some(a.profile.agent.clone());
        rec.profile = Some(a.profile.label());
        rec.role = Some(a.role.clone());
        if a.role == "worker" {
            rec.worktree = Some(cwd.clone());
            rec.branch = Some(format!("zag/{}", a.name));
            rec.boss = a.boss.clone();
            rec.base = a.base.clone();
            rec.repo = a.repo.clone();
        }
        store.save_pane(&me, &rec)?;
    }
    // Load the plugin (the boss pane is where the first-time permission prompt shows) and register.
    let registered = plugin::ensure(&session).and_then(|_| {
        let worktree = (a.role == "worker").then_some(cwd.as_str());
        plugin::call(
            &session,
            "register",
            &plugin::agent_json(
                &me,
                &a.name,
                &a.role,
                a.boss.as_deref(),
                worktree,
                Some(&a.profile.label()),
            ),
        )
    });
    if let Err(e) = registered {
        eprintln!("zag: warning: {e:#}");
        std::thread::sleep(std::time::Duration::from_secs(3));
    }

    let zag = zag_bin();
    let branch = format!("zag/{}", a.name);
    // The plugin labels messages with the sender's first alias, else its pane key; match that.
    let boss = a
        .boss
        .as_deref()
        .map(|b| store.alias_of(b).unwrap_or_else(|| b.to_string()))
        .unwrap_or_else(|| "boss".into());
    let p = &a.profile;
    let rules = if a.role == "boss" {
        // Read now, from the boss's checkout: the profiles it can hand out.
        let cfg = Config::load(Path::new(&cwd));
        if let Err(e) = &cfg {
            eprintln!("zag: warning: {e:#}");
        }
        prompts::boss(&zag, &p.agent, cfg.as_ref().map_err(|e| format!("{e:#}")))
    } else {
        prompts::worker(&a.name, &boss, &cwd, &branch, &p.agent)
    };
    let mut cmd = match (p.agent.as_str(), a.role.as_str()) {
        ("claude", role) => {
            let mut c = Command::new("claude");
            c.arg("--append-system-prompt").arg(rules);
            c.arg("-n").arg(&a.name);
            if role == "worker" {
                c.args(["--permission-mode", "auto"]);
            }
            c.args(p.launch_args());
            c.args(a.prompt.iter());
            c
        }
        ("agy", "worker") => {
            let prompt_dir = store.write_prompt(&me, &rules)?.display().to_string();
            let git_common = git_common_dir(Path::new(&cwd)).context("resolving git common dir")?;
            let mut c = Command::new("agy");
            c.args(agy_worker_args(
                p,
                &cwd,
                &git_common,
                &prompt_dir,
                a.prompt.as_deref(),
            ));
            c
        }
        ("agy", "boss") => {
            let prompt_dir = store.write_prompt(&me, &rules)?.display().to_string();
            let mut c = Command::new("agy");
            c.args(agy_boss_args(p, &cwd, &prompt_dir, &zag));
            c
        }
        ("codex", _) => {
            p.prepare_codex_effort()?;
            let mut c = Command::new("codex");
            c.args(codex_args(p, &cwd, &rules, a.prompt.as_deref()));
            c
        }
        (agent, role) => bail!("unsupported: {agent} as {role}"),
    };
    let err = cmd.exec();
    eprintln!("zag: failed to start {}: {err}", p.agent);
    std::thread::sleep(std::time::Duration::from_secs(3600));
    Ok(())
}

/// Absolute path to the repo's git common dir (the main repo's `.git`), for linked worktrees.
fn git_common_dir(dir: &Path) -> Result<String> {
    let raw = git(
        dir,
        &["rev-parse", "--path-format=absolute", "--git-common-dir"],
    )?;
    let p = PathBuf::from(&raw);
    Ok(p.canonicalize().unwrap_or(p).display().to_string())
}

/// Launch arguments for an `agy` worker.
/// Rules enter system instructions via `--add-dir <prompt_dir>` (`GEMINI.md`); the main repo's
/// `.git` common dir is added so git works inside the linked-worktree sandbox without exposing the
/// main checkout. Trust is granted for this session only, nothing is saved.
fn agy_worker_args(
    p: &Profile,
    worktree: &str,
    git_common_dir: &str,
    prompt_dir: &str,
    prompt: Option<&str>,
) -> Vec<String> {
    let settings = serde_json::json!({
        "trustedWorkspaces": [worktree, git_common_dir, prompt_dir],
    })
    .to_string();
    let mut args = vec![
        "--settings".to_string(),
        settings,
        "--add-dir".to_string(),
        prompt_dir.to_string(),
        "--add-dir".to_string(),
        git_common_dir.to_string(),
        "--mode".to_string(),
        "auto".to_string(),
    ];
    args.extend(p.launch_args());
    if let Some(prompt) = prompt {
        args.push("-i".to_string());
        args.push(prompt.to_string());
    }
    args
}

/// Launch arguments for `agy` as boss.
/// Rules enter system instructions via `--add-dir <prompt_dir>` (`GEMINI.md`), so no `-i` is
/// passed and the boss waits directly for user input. No `--mode`: the boss asks the user, except
/// `zag` itself is allowed so it can run outside the sandbox without confirmation.
fn agy_boss_args(p: &Profile, cwd: &str, prompt_dir: &str, zag_bin: &str) -> Vec<String> {
    let mut allow = vec!["command(zag)".to_string()];
    if zag_bin != "zag" {
        allow.push(format!("command({zag_bin})"));
    }
    let settings = serde_json::json!({
        "trustedWorkspaces": [cwd, prompt_dir],
        "permissions": { "allow": allow },
    })
    .to_string();
    let mut args = vec![
        "--settings".to_string(),
        settings,
        "--add-dir".to_string(),
        prompt_dir.to_string(),
    ];
    args.extend(p.launch_args());
    args
}

/// Keep the sandbox and automatic reviewer overridable by existing profile args.
/// --approve-for-me combines those settings and takes precedence over -c overrides.
fn custom_codex_permissions(args: &[String]) -> bool {
    args.iter().any(|arg| {
        let key = arg
            .strip_prefix("--config=")
            .or_else(|| arg.strip_prefix("-c"))
            .unwrap_or(arg);
        matches!(
            key.split(['=', '.']).next().unwrap().trim(),
            "sandbox_mode"
                | "approval_policy"
                | "approvals_reviewer"
                | "--sandbox"
                | "--ask-for-approval"
        ) || arg.starts_with("-s")
            || arg.starts_with("-a")
    })
}

/// The pane owns its Codex process. Rules, project trust and update checks are
/// scoped to this launch so a background worker can start unattended.
fn codex_args(p: &Profile, cwd: &str, rules: &str, prompt: Option<&str>) -> Vec<String> {
    let mut args = Vec::new();
    if !p.args.iter().any(|a| a == "--no-daemon") {
        args.push("--no-daemon".to_string());
    }
    let explicit_policy = p.has_codex_profile()
        || p.args.iter().any(|a| {
            matches!(
                a.as_str(),
                "--approve-for-me"
                    | "--full-auto"
                    | "--dangerously-bypass-approvals-and-sandbox"
                    | "--yolo"
            )
        });
    if !explicit_policy {
        if custom_codex_permissions(&p.args) {
            for setting in [
                r#"sandbox_mode="workspace-write""#,
                r#"approval_policy="on-request""#,
                r#"approvals_reviewer="auto_review""#,
            ] {
                args.extend(["-c".into(), setting.into()]);
            }
        } else {
            args.push("--approve-for-me".into());
        }
    }
    for c in [
        format!("developer_instructions={}", toml_str(rules)),
        format!("projects={{{}={{trust_level=\"trusted\"}}}}", toml_str(cwd)),
        "check_for_update_on_startup=false".to_string(),
    ] {
        args.extend(["-c".to_string(), c]);
    }
    args.extend(p.launch_args());
    if let Some(prompt) = prompt {
        args.extend(["--".to_string(), prompt.to_string()]);
    }
    args
}

/// Start a worker. Workers live in a background tab of their own, stacked; the first one opens it.
pub fn new(
    store: &Store,
    session: &str,
    me: &str,
    name: &str,
    profile: &Profile,
    base: &str,
    prompt: &str,
) -> Result<()> {
    let live: Vec<String> = zellij::list_panes(session)?
        .iter()
        .filter(|p| !p.exited)
        .map(|p| p.key())
        .collect();
    let stale = match store.by_alias(name) {
        Ok((key, _)) if live.contains(&key) => bail!("{name:?} is already taken by a live pane"),
        Ok((key, _)) => Some(key),
        Err(_) => None,
    };
    let (top, repo) = repo_top()?;
    let top_s = top.display().to_string();
    let wt = top
        .parent()
        .context("repo has no parent")?
        .join(format!("{repo}.wt"))
        .join(name);
    let wt_s = wt.display().to_string();
    let base_sha = git(
        &top,
        &[
            "rev-parse",
            "--verify",
            "--end-of-options",
            &format!("{base}^{{commit}}"),
        ],
    )?;
    let branch = format!("zag/{name}");
    let cfg = Config::load(&top)?;
    profile.prepare_codex_effort()?;
    let profile_json = serde_json::to_string(profile)?;
    let sibling = store
        .panes()?
        .into_iter()
        .find(|(k, r)| {
            live.contains(k) && r.role.as_deref() == Some("worker") && r.boss.as_deref() == Some(me)
        })
        .map(|(k, _)| k);
    git(&top, &["worktree", "add", "-b", &branch, &wt_s, &base_sha])?;
    let seeded = if cfg.clone == "off" {
        String::new()
    } else {
        seed_caches(&top, &wt, &base_sha, &cfg.clone_exclude, cow_copy)
    };
    // Only now drop the dead pane's record: if the worktree could not be made (its old worktree or
    // branch is still there), the record is what `zag merge` / `zag rm` need to deal with them.
    if let Some(key) = stale {
        store.remove_pane(&key)?;
    }

    let args = [
        "--profile",
        &profile_json,
        "--role",
        "worker",
        "--boss",
        me,
        "--base",
        &base_sha,
        "--repo",
        &top_s,
        "--",
        prompt,
    ];
    enum Target {
        Stacked(String),
        Tab(u64),
    }
    let launch = via_zag(name, &args, &cfg.pass_env, |cmd| match sibling {
        Some(sib) => zellij::new_pane_stacked(session, &sib, name, &wt_s, cmd).map(Target::Stacked),
        None => zellij::new_tab_cmd(session, &format!("zag-workers:{repo}"), &wt_s, cmd, true)
            .map(Target::Tab),
    });
    // Only a completed environment transfer can start _run. On failure let Git
    // refuse a dirty checkout, and never delete a branch that advanced.
    let pane = launch.inspect_err(|_| {
        if let Err(e) = git(&top, &["worktree", "remove", &wt_s]).and_then(|_| {
            git(
                &top,
                &[
                    "update-ref",
                    "-d",
                    &format!("refs/heads/{branch}"),
                    &base_sha,
                ],
            )
        }) {
            eprintln!("zag: could not roll back {wt_s} ({branch}): {e:#}");
        }
    })?;
    let key = match pane {
        Target::Stacked(key) => key,
        Target::Tab(tab) => zellij::name_tab_pane(session, tab, name)?,
    };
    println!(
        "{name}: {} worker in {key}, worktree {wt_s}{seeded}",
        profile.label()
    );
    Ok(())
}

/// `git` output split at NULs (from `-z`), empty pieces dropped.
fn nul_split(out: &[u8]) -> impl Iterator<Item = &[u8]> {
    out.split(|&b| b == 0).filter(|s| !s.is_empty())
}

fn rel_path(rel: &[u8]) -> &Path {
    Path::new(OsStr::from_bytes(rel))
}

/// Give `wt` the gitignored files of the checkout `top` (build caches, dependencies), copied with
/// `copy` (a copy-on-write clone, keeping mtimes), then give its tracked files that are the same
/// as in `top` the mtimes they have there, so builds in `wt` find their caches as fresh as in
/// `top`. `wt` is a plain worktree just checked out at `base_sha`. Best-effort: anything that goes
/// wrong is a warning, never a failure. Returns a note for `zag new`'s output, or "".
fn seed_caches(
    top: &Path,
    wt: &Path,
    base_sha: &str,
    exclude: &[String],
    copy: impl Fn(&Path, &Path) -> Result<()>,
) -> String {
    let copied = match copy_ignored(top, wt, exclude, &copy) {
        Ok(n) => n,
        Err(e) => {
            eprintln!("zag: warning: build caches not copied: {e:#}");
            return String::new();
        }
    };
    if copied == 0 {
        return String::new();
    }
    if let Err(e) = carry_mtimes(top, wt, base_sha) {
        eprintln!(
            "zag: warning: build caches copied, but tracked files keep fresh mtimes (builds may redo work): {e:#}"
        );
    }
    format!(
        " (build caches: {copied} {} CoW-cloned)",
        if copied == 1 { "entry" } else { "entries" }
    )
}

/// Copy what `git ls-files -o -i --directory` lists in `top`, minus `exclude` and what `wt`'s own
/// ignore rules do not ignore, into `wt`. Returns how many entries were copied.
fn copy_ignored(
    top: &Path,
    wt: &Path,
    exclude: &[String],
    copy: &impl Fn(&Path, &Path) -> Result<()>,
) -> Result<usize> {
    let listed = git_bytes(
        top,
        &[
            "ls-files",
            "-z",
            "-o",
            "-i",
            "--exclude-standard",
            "--directory",
        ],
    )?;
    let tracked_out = git_bytes(wt, &["ls-files", "-z"])?;
    let tracked: HashSet<&[u8]> = nul_split(&tracked_out).collect();
    let tracked_dirs: HashSet<&[u8]> = tracked.iter().flat_map(|p| dir_prefixes(p)).collect();
    // (path without the trailing `/`, whether it is a directory)
    let mut entries: Vec<(&[u8], bool)> = vec![];
    for e in nul_split(&listed) {
        let (rel, dir) = match e.strip_suffix(b"/") {
            Some(r) => (r, true),
            None => (e, false),
        };
        // Before check-ignore, which dies on a path beyond a symlink or inside a submodule.
        if !rel.is_empty()
            && !crate::config::excluded(exclude, rel)
            && slot_free(wt, rel, &tracked, &tracked_dirs)
        {
            entries.push((rel, dir));
        }
    }
    if entries.is_empty() {
        return Ok(0);
    }
    // Only what the base ignores too: the checkout's .gitignore may have uncommitted rules, or the
    // base may be older. Anything else would show up in the worktree as untracked, and in its diff.
    // A directory goes with its `/`: `target/` does not match a `target` that is not there.
    // Each path goes with a leading `./`, or a name starting with `:` would be pathspec magic.
    let mut input = vec![];
    for (rel, dir) in &entries {
        input.extend_from_slice(b"./");
        input.extend_from_slice(rel);
        if *dir {
            input.push(b'/');
        }
        input.push(0);
    }
    let ignored_out = check_ignore(wt, input)?;
    let ignored: HashSet<&[u8]> = nul_split(&ignored_out)
        .map(|p| p.strip_prefix(b"./").unwrap_or(p))
        .collect();
    entries.retain(|(rel, dir)| {
        let key = if *dir {
            [*rel, b"/"].concat()
        } else {
            rel.to_vec()
        };
        ignored.contains(key.as_slice())
    });
    if entries.is_empty() {
        return Ok(0);
    }

    // A non-empty tracked file: where cloning is not supported, finding out on one small file is
    // quick, and an empty file may "clone" even where nothing else can.
    let top_tracked = git_bytes(top, &["ls-files", "-z"])?;
    let probe = nul_split(&top_tracked)
        .map(|p| top.join(rel_path(p)))
        .find(|p| std::fs::symlink_metadata(p).is_ok_and(|m| m.is_file() && m.len() > 0));
    if let Some(src) = probe {
        let dst = wt.join(format!(".zag-cow-probe-{}", std::process::id()));
        let res = copy(&src, &dst);
        let _ = std::fs::remove_file(&dst);
        if let Err(e) = res {
            eprintln!(
                "zag: no CoW clone on this filesystem ({e:#}); worker starts without build caches"
            );
            return Ok(0);
        }
    }

    let mut copied = 0;
    for (rel, _) in entries {
        let rel = rel_path(rel);
        let dst = wt.join(rel);
        // Missing ancestors, deepest first: to take away again if this entry fails.
        let mut created = vec![];
        let mut a = dst.parent().unwrap_or(wt);
        while a != wt
            && matches!(std::fs::symlink_metadata(a), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
        {
            created.push(a.to_path_buf());
            a = a.parent().unwrap_or(wt);
        }
        let res = (|| {
            if let Some(d) = created.first() {
                std::fs::create_dir_all(d)?;
            }
            copy(&top.join(rel), &dst)
        })();
        match res {
            Ok(()) => copied += 1,
            Err(e) => {
                // `dst` was not there before (slot_free): whatever is there now is this copy's.
                if let Ok(m) = std::fs::symlink_metadata(&dst) {
                    if m.is_dir() {
                        make_writable(&dst);
                        let _ = std::fs::remove_dir_all(&dst);
                    } else {
                        let _ = std::fs::remove_file(&dst);
                    }
                }
                for d in &created {
                    let _ = std::fs::remove_dir(d);
                }
                eprintln!("zag: warning: not copying {}: {e:#}", rel.display());
            }
        }
    }
    // A copied directory may hold files the base does not ignore after all (`dir/**` with
    // `!dir/keep` there, all of `dir/` here): they would be untracked, and in the worker's diff.
    // The worktree was just checked out, so nothing untracked in it is anyone else's.
    if copied > 0
        && let Err(e) = git(wt, &["clean", "-ffdq"])
    {
        eprintln!("zag: warning: {e:#}");
    }
    Ok(copied)
}

/// The strict directory prefixes of `rel`: `a`, `a/b` for `a/b/c`.
fn dir_prefixes(rel: &[u8]) -> impl Iterator<Item = &[u8]> {
    rel.iter()
        .enumerate()
        .filter(|(_, b)| **b == b'/')
        .map(|(i, _)| &rel[..i])
}

/// Whether `rel` can be copied into `wt` as a new entry: the base tracks nothing at or under it
/// (a sparse checkout leaves tracked paths off the disk, and check-ignore may still call them
/// ignored), nothing is there yet, and every ancestor that is there is a real directory, not a
/// symlink, a file or a submodule.
fn slot_free(
    wt: &Path,
    rel: &[u8],
    tracked: &HashSet<&[u8]>,
    tracked_dirs: &HashSet<&[u8]>,
) -> bool {
    if tracked.contains(rel) || tracked_dirs.contains(rel) {
        return false;
    }
    for a in dir_prefixes(rel) {
        if tracked.contains(a) {
            return false;
        }
        match std::fs::symlink_metadata(wt.join(rel_path(a))) {
            Ok(m) if m.is_dir() => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => break,
            _ => return false,
        }
    }
    matches!(std::fs::symlink_metadata(wt.join(rel_path(rel))), Err(e) if e.kind() == std::io::ErrorKind::NotFound)
}

/// `git -C wt check-ignore -z --stdin` on the NUL-terminated paths in `input`: the ignored ones.
fn check_ignore(wt: &Path, input: Vec<u8>) -> Result<Vec<u8>> {
    let mut child = Command::new("git")
        .arg("--no-optional-locks")
        .arg("-C")
        .arg(wt)
        .args(["check-ignore", "-z", "--stdin"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().context("git stdin")?;
    // From another thread: git answers as it reads, and could fill its stdout pipe first.
    let writer = std::thread::spawn(move || stdin.write_all(&input));
    let out = child.wait_with_output()?;
    // 1: none of them is ignored.
    if !matches!(out.status.code(), Some(0 | 1)) {
        bail!(
            "git check-ignore failed: {}",
            String::from_utf8_lossy(&out.stderr).trim()
        );
    }
    if !matches!(writer.join(), Ok(Ok(()))) {
        bail!("feeding git check-ignore failed");
    }
    Ok(out.stdout)
}

/// Give each tracked file of `wt` that `top` has unchanged from `base_sha` the mtime it has in
/// `top`. Same content, same mtime: a build tool judges its caches in `wt` as it would in `top`.
/// Files `top` changed keep their fresh mtimes, so what depends on them is rebuilt. Never follows
/// a symlink; a file that fails is left as it is.
fn carry_mtimes(top: &Path, wt: &Path, base_sha: &str) -> Result<()> {
    // `git diff` refreshes the index and writes it back, even with --no-optional-locks: give it a
    // copy of the checkout's, so the checkout is left exactly as it was.
    let index_of = |dir: &Path| {
        git(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        )
        .map(PathBuf::from)
    };
    let tmp =
        TempIndex(index_of(wt)?.with_file_name(format!("zag-seed-index-{}", std::process::id())));
    let _ = std::fs::remove_file(&tmp.0);
    let index = index_of(top)?;
    // No index (say a `--no-checkout` worktree): git starts from an empty one, everything counts
    // as changed, and no mtime is carried over.
    if index.exists() {
        std::fs::copy(&index, &tmp.0).context("copying the checkout's index")?;
        // With the original's mtime: git trusts an entry's stat data only if it is older than
        // the index, and checks the content of the rest ("racy git").
        let mtime = std::fs::metadata(&index)?.modified()?;
        std::fs::File::options()
            .write(true)
            .open(&tmp.0)?
            .set_modified(mtime)?;
    }
    let (ok, changed_out, msg) = git_run(
        top,
        &["diff", "-z", "--name-only", "--no-renames", base_sha, "--"],
        Some(&tmp.0),
        None,
    )?;
    if !ok {
        bail!("git diff failed: {msg}");
    }
    let changed: HashSet<&[u8]> = nul_split(&changed_out).collect();
    let tracked = git_bytes(wt, &["ls-files", "-z"])?;
    for p in nul_split(&tracked).filter(|p| !changed.contains(p)) {
        let (t, w) = (top.join(rel_path(p)), wt.join(rel_path(p)));
        let (Ok(tm), Ok(wm)) = (std::fs::symlink_metadata(&t), std::fs::symlink_metadata(&w))
        else {
            continue;
        };
        // The size check catches what the diff cannot see (skip-worktree, assume-unchanged).
        if !tm.is_file() || !wm.is_file() || tm.len() != wm.len() {
            continue;
        }
        if let Ok(m) = tm.modified() {
            let _ = std::fs::File::open(&w).and_then(|f| f.set_modified(m));
        }
    }
    Ok(())
}

/// Give every directory under `p` (and `p`) rwx for its owner, so the tree can be deleted: cloned
/// caches may hold read-only directories. Never follows a symlink. Best-effort.
fn make_writable(p: &Path) {
    use std::os::unix::fs::PermissionsExt;
    let Ok(m) = std::fs::symlink_metadata(p) else {
        return;
    };
    if !m.is_dir() {
        return;
    }
    let mode = m.permissions().mode() & 0o7777;
    if mode & 0o700 != 0o700 {
        let _ = std::fs::set_permissions(p, std::fs::Permissions::from_mode(mode | 0o700));
    }
    let Ok(rd) = std::fs::read_dir(p) else { return };
    for e in rd.flatten() {
        make_writable(&e.path());
    }
}

/// `git worktree remove --force`; if read-only directories (from cloned caches) stopped it,
/// `make_writable` and finish the job by hand. Not by running git again: it got as far as
/// deleting the worktree's `.git` file, and no longer counts the directory as a worktree.
/// Only for a linked worktree git has on record: a stale record could name a directory that is
/// something else by now.
fn remove_worktree(repo: &Path, wt: &Path) -> Result<()> {
    if !is_linked_worktree(repo, wt)? {
        bail!(
            "{} is not a linked worktree of {}; not touching it",
            wt.display(),
            repo.display()
        );
    }
    let Err(e) = git(
        repo,
        &["worktree", "remove", "--force", &wt.display().to_string()],
    ) else {
        return Ok(());
    };
    make_writable(wt);
    std::fs::remove_dir_all(wt)
        .with_context(|| format!("{e:#}; then removing {}", wt.display()))?;
    git(repo, &["worktree", "prune"]).map(drop)
}

/// Whether `wt` is one of `repo`'s linked worktrees (not its main checkout), going by
/// `git worktree list`, paths compared canonicalized.
fn is_linked_worktree(repo: &Path, wt: &Path) -> Result<bool> {
    let want = wt
        .canonicalize()
        .with_context(|| format!("resolving {}", wt.display()))?;
    let list = git_bytes(repo, &["worktree", "list", "--porcelain", "-z"])?;
    Ok(nul_split(&list)
        .filter_map(|f| f.strip_prefix(b"worktree "))
        .skip(1) // the main checkout comes first
        .any(|p| {
            Path::new(OsStr::from_bytes(p))
                .canonicalize()
                .is_ok_and(|c| c == want)
        }))
}

/// Copy-on-write copy of `src` (a file, a symlink or a whole directory) to `dst`, which must not
/// exist, keeping mtimes, modes and symlinks. Fails where the filesystem cannot clone.
#[cfg(target_os = "linux")]
fn cow_copy(src: &Path, dst: &Path) -> Result<()> {
    let out = Command::new("cp")
        .arg("-a")
        .arg("--reflink=always")
        .arg("--")
        .arg(src)
        .arg(dst)
        .output()?;
    if !out.status.success() {
        let err = String::from_utf8_lossy(&out.stderr);
        bail!("{}", err.lines().next().unwrap_or("cp failed").trim());
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn cow_copy(src: &Path, dst: &Path) -> Result<()> {
    use std::ffi::{CString, c_char, c_int};
    use std::os::unix::ffi::OsStrExt;
    unsafe extern "C" {
        fn clonefile(src: *const c_char, dst: *const c_char, flags: u32) -> c_int;
    }
    const CLONE_NOFOLLOW: u32 = 1;
    let (s, d) = (
        CString::new(src.as_os_str().as_bytes())?,
        CString::new(dst.as_os_str().as_bytes())?,
    );
    // SAFETY: both are NUL-terminated strings that outlive the call. A directory is cloned whole.
    if unsafe { clonefile(s.as_ptr(), d.as_ptr(), CLONE_NOFOLLOW) } != 0 {
        bail!(
            "clonefile {}: {}",
            src.display(),
            std::io::Error::last_os_error()
        );
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn cow_copy(_: &Path, _: &Path) -> Result<()> {
    bail!("not supported on this system")
}

fn worker(
    store: &Store,
    name: &str,
) -> Result<(String, crate::store::PaneRecord, PathBuf, PathBuf, String)> {
    let (key, rec) = store.by_alias(name)?;
    if rec.role.as_deref() != Some("worker") {
        bail!("{name:?} is not a worker");
    }
    let wt = PathBuf::from(rec.worktree.clone().context("worker has no worktree")?);
    let repo = PathBuf::from(rec.repo.clone().context("worker has no repo")?);
    let base = rec.base.clone().context("worker has no base")?;
    Ok((key, rec, wt, repo, base))
}

/// `git diff` flags for a patch that `git apply` takes back whatever the user's config says
/// (`diff.noprefix` would make apply's -p1 strip a real directory; external diffs and textconv
/// would produce text that is not the file).
const PATCH_FLAGS: &[&str] = &[
    "--binary",
    "--color=never",
    "--no-ext-diff",
    "--no-textconv",
    "--src-prefix=a/",
    "--dst-prefix=b/",
];

/// The worker's whole change vs. where it branched: committed, uncommitted and new files,
/// minus its report file.
fn worker_patch(wt: &Path, base: &str) -> Result<Vec<u8>> {
    git(wt, &["add", "--all", "--intent-to-add"])?;
    let mut args = vec!["diff"];
    args.extend_from_slice(PATCH_FLAGS);
    args.extend_from_slice(&[base, "--", ".", ":(exclude).zag-report.md"]);
    git_bytes(wt, &args)
}

pub fn diff(store: &Store, name: &str) -> Result<()> {
    let (_, _, wt, _, base) = worker(store, name)?;
    let patch = worker_patch(&wt, &base)?;
    if patch.is_empty() {
        println!("(no changes)");
    } else {
        std::io::stdout().write_all(&patch)?;
    }
    Ok(())
}

/// Run `git -C repo args`, optionally against another index file and with `input` on stdin.
/// Returns success, stdout, and stdout+stderr for messages.
fn git_run(
    repo: &Path,
    args: &[&str],
    index: Option<&Path>,
    input: Option<&[u8]>,
) -> Result<(bool, Vec<u8>, String)> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).args(args);
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    let stdin = if input.is_some() {
        Stdio::piped()
    } else {
        Stdio::null()
    };
    let mut child = cmd
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    // If git quits early its own error says why; a broken pipe here would only hide that.
    let wrote = match input {
        Some(input) => child.stdin.take().context("git stdin")?.write_all(input),
        None => Ok(()),
    };
    let out = child.wait_with_output()?;
    let msg = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    if out.status.success() {
        wrote.with_context(|| format!("feeding git {}", args.join(" ")))?;
    }
    Ok((out.status.success(), out.stdout, msg.trim().to_string()))
}

/// Removes the temporary index file however `apply_to_checkout` exits.
struct TempIndex(PathBuf);
impl Drop for TempIndex {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
        let _ = std::fs::remove_file(self.0.with_extension("lock"));
    }
}

/// 3-way-apply `patch` to the working tree of `repo`, on top of whatever uncommitted (staged or
/// not) changes are there, leaving the real index untouched. All or nothing: on a conflict or any
/// other failure the working tree is left as it was. Returns git's message on failure.
///
/// `git apply --3way` alone won't do: it works on the index (whose entries are often HEAD's, not
/// the working tree's) and refuses files whose working copy differs from the index. So:
/// 1. a temporary index gets a snapshot W of the working tree (`git add --all`);
/// 2. the patch is 3-way-applied to that index only (`--cached`): conflicts stay in the temp file;
/// 3. the merged result M is written out, and the plain diff W..M is applied to the working tree,
///    which matches W, so it applies cleanly (and atomically) without touching the real index.
fn apply_to_checkout(repo: &Path, patch: &[u8]) -> Result<std::result::Result<(), String>> {
    let index = PathBuf::from(git(
        repo,
        &["rev-parse", "--path-format=absolute", "--git-path", "index"],
    )?);
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp =
        TempIndex(index.with_file_name(format!("zag-merge-index-{}-{seq}", std::process::id())));
    let _ = std::fs::remove_file(&tmp.0);
    if index.exists() {
        // Starting from the real index keeps its stat cache, so `add --all` only hashes changed files.
        std::fs::copy(&index, &tmp.0).context("copying the index for a trial merge")?;
    }
    let t = Some(tmp.0.as_path());
    let step =
        |args: &[&str], input: Option<&[u8]>| -> Result<std::result::Result<String, String>> {
            let (ok, out, msg) = git_run(repo, args, t, input)?;
            Ok(if ok {
                Ok(String::from_utf8_lossy(&out).trim().to_string())
            } else {
                Err(msg)
            })
        };
    if let Err(m) = step(&["add", "--all", "--", ":/"], None)? {
        bail!("snapshotting the working tree failed: {m}");
    }
    let before = match step(&["write-tree"], None)? {
        Ok(t) => t,
        Err(m) => bail!("snapshotting the working tree failed: {m}"),
    };
    if let Err(m) = step(
        &["apply", "--cached", "--3way", "--whitespace=nowarn"],
        Some(patch),
    )? {
        return Ok(Err(m));
    }
    let after = match step(&["write-tree"], None)? {
        Ok(t) => t,
        Err(m) => return Ok(Err(m)),
    };
    let mut args = vec!["diff", "--no-renames"];
    args.extend_from_slice(PATCH_FLAGS);
    args.extend_from_slice(&[&before, &after]);
    let (ok, change, msg) = git_run(repo, &args, t, None)?;
    if !ok {
        return Ok(Err(msg));
    }
    if change.is_empty() {
        return Ok(Ok(()));
    }
    // No --index/--cached: only the working tree is written, never the real index.
    let (ok, _, msg) = git_run(repo, &["apply", "--whitespace=nowarn"], None, Some(&change))?;
    Ok(if ok { Ok(()) } else { Err(msg) })
}

/// Stable for a given zag build; a rebuild between merge and rm at worst makes rm ask for --force.
fn patch_hash(patch: &[u8]) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    patch.hash(&mut h);
    h.finish()
}

/// Apply the worker's change to the main checkout, uncommitted: the user commits (and signs) it.
pub fn merge(store: &Store, name: &str) -> Result<()> {
    let (key, mut rec, wt, repo, base) = worker(store, name)?;
    let patch = worker_patch(&wt, &base)?;
    if patch.is_empty() {
        bail!("{name} has no changes to merge");
    }
    if let Err(msg) = apply_to_checkout(&repo, &patch)? {
        bail!(
            "merge of {name} into {} had conflicts or failed; nothing was applied:\n{msg}",
            repo.display()
        );
    }
    rec.merged = true;
    rec.merged_patch = Some(patch_hash(&patch));
    store.save_pane(&key, &rec)?;
    println!("merged {name} into {} (uncommitted):", repo.display());
    println!("{}", git(&repo, &["status", "--short"])?);
    Ok(())
}

pub fn rm(store: &Store, session: &str, name: &str, force: bool) -> Result<()> {
    let (key, rec, wt, repo, base) = worker(store, name)?;
    if !force && wt.exists() {
        let patch = worker_patch(&wt, &base)?;
        if !patch.is_empty() {
            match rec.merged_patch {
                None if !rec.merged => {
                    bail!(
                        "{name} has unmerged changes; `zag merge {name}` first, or `zag rm --force {name}`"
                    )
                }
                Some(h) if h != patch_hash(&patch) => bail!(
                    "{name} changed since it was merged; review `zag diff {name}` against your checkout, \
                     or `zag rm --force {name}` to drop the later changes"
                ),
                _ => {}
            }
        }
    }
    // Forget first: otherwise the plugin sees the pane vanish and reports the worker as gone.
    let _ = plugin::call(session, "forget", name);
    if zellij::find_pane(session, &key)?.is_some() {
        let _ = zellij::close(session, &key);
    }
    if wt.exists() {
        remove_worktree(&repo, &wt)?;
    } else {
        // The directory was deleted by hand: git still counts the branch as checked out there
        // and refuses to delete it until the stale worktree entry is pruned.
        let _ = git(&repo, &["worktree", "prune"]);
    }
    if let Err(e) = git(
        &repo,
        &[
            "branch",
            "-D",
            rec.branch.as_deref().unwrap_or(&format!("zag/{name}")),
        ],
    ) {
        eprintln!("zag: warning: {e:#}");
    }
    store.remove_pane(&key)?;
    println!("removed {name}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A throwaway repo: base commit with a.txt (10 lines), b.txt and img.bin; a worktree-free
    /// "worker" is simulated by building patches with `git diff` between commits of the same repo.
    struct Repo(PathBuf);
    impl Drop for Repo {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }
    impl Repo {
        fn new(tag: &str) -> Repo {
            let dir = std::env::temp_dir().join(format!("zag-test-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).unwrap();
            let r = Repo(dir);
            r.git(&["init", "-q", "-b", "main"]);
            r.git(&["config", "user.email", "t@t"]);
            r.git(&["config", "user.name", "t"]);
            r.git(&["config", "commit.gpgsign", "false"]);
            r.write("a.txt", &lines(|_| None));
            r.write("b.txt", "bee\n");
            std::fs::write(r.0.join("img.bin"), [0u8, 1, 2, 255, 0, 7]).unwrap();
            r.git(&["add", "-A"]);
            r.git(&["commit", "-qm", "base"]);
            r
        }
        fn git(&self, args: &[&str]) -> String {
            git(&self.0, args).unwrap()
        }
        fn write(&self, f: &str, s: &str) {
            std::fs::write(self.0.join(f), s).unwrap();
        }
        fn read(&self, f: &str) -> Option<String> {
            std::fs::read_to_string(self.0.join(f)).ok()
        }
        /// Make a worker patch from HEAD: run `edit` on a scratch branch, diff, and come back,
        /// leaving the working tree and index exactly as they were.
        fn patch(&self, edit: impl Fn(&Repo)) -> Vec<u8> {
            let stash = self.git(&["stash", "create"]);
            let base = if stash.is_empty() {
                self.git(&["rev-parse", "HEAD"])
            } else {
                stash
            };
            let wt = self.0.with_extension("wt");
            let _ = std::fs::remove_dir_all(&wt);
            self.git(&[
                "worktree",
                "add",
                "-q",
                "--detach",
                &wt.display().to_string(),
                &base,
            ]);
            let w = Repo(wt);
            edit(&w);
            w.git(&["add", "-A", "--intent-to-add"]);
            let p = git_bytes(&w.0, &["diff", "--binary", "--color=never", &base]).unwrap();
            self.git(&["worktree", "remove", "--force", &w.0.display().to_string()]);
            std::mem::forget(w);
            p
        }
        /// Working tree + index fingerprint.
        fn state(&self) -> (String, String, Vec<(String, Option<String>)>) {
            let files = ["a.txt", "b.txt", "c.txt", "new.txt"]
                .iter()
                .map(|f| (f.to_string(), self.read(f)))
                .collect();
            (
                self.git(&["status", "--porcelain=v2", "--untracked-files=all"]),
                self.git(&["ls-files", "-s"]),
                files,
            )
        }
    }
    fn lines(f: impl Fn(usize) -> Option<&'static str>) -> String {
        (0..10)
            .map(|i| {
                format!(
                    "{}\n",
                    f(i).map(String::from).unwrap_or(format!("line {i}"))
                )
            })
            .collect()
    }

    #[test]
    fn unstaged_change_same_file_other_hunk() {
        let r = Repo::new("a");
        r.write("a.txt", &lines(|i| (i == 1).then_some("user")));
        let index_before = r.git(&["ls-files", "-s"]);
        // Base includes the user's edit (as when a worker is started with `--base $(git stash create)`),
        // so here the checkout equals the base; the 3-way case is `three_way_when_checkout_moved_on`.
        let p = r.patch(|w| {
            w.write(
                "a.txt",
                &lines(|i| match i {
                    1 => Some("user"),
                    8 => Some("worker"),
                    _ => None,
                }),
            )
        });
        apply_to_checkout(&r.0, &p).unwrap().unwrap();
        assert_eq!(
            r.read("a.txt").unwrap(),
            lines(|i| match i {
                1 => Some("user"),
                8 => Some("worker"),
                _ => None,
            })
        );
        assert_eq!(r.git(&["ls-files", "-s"]), index_before);
    }

    #[test]
    fn three_way_when_checkout_moved_on() {
        let r = Repo::new("b");
        let p = r.patch(|w| w.write("a.txt", &lines(|i| (i == 8).then_some("worker"))));
        // The user edits after the worker branched off.
        r.write("a.txt", &lines(|i| (i == 1).then_some("user")));
        apply_to_checkout(&r.0, &p).unwrap().unwrap();
        assert_eq!(
            r.read("a.txt").unwrap(),
            lines(|i| match i {
                1 => Some("user"),
                8 => Some("worker"),
                _ => None,
            })
        );
        assert!(r.git(&["diff", "--cached"]).is_empty());
    }

    #[test]
    fn conflict_changes_nothing() {
        let r = Repo::new("c");
        let p = r.patch(|w| {
            w.write("a.txt", &lines(|i| (i == 4).then_some("worker")));
            w.write("b.txt", "worker bee\n");
            w.write("new.txt", "new\n");
        });
        r.write("a.txt", &lines(|i| (i == 4).then_some("user")));
        r.git(&["add", "a.txt"]);
        r.write("a.txt", &lines(|i| (i == 4).then_some("user, again")));
        let before = r.state();
        let err = apply_to_checkout(&r.0, &p).unwrap().unwrap_err();
        assert!(err.contains("conflict"), "{err}");
        assert_eq!(r.state(), before);
    }

    #[test]
    fn staged_changes_kept() {
        let r = Repo::new("d");
        r.write("a.txt", &lines(|i| (i == 1).then_some("staged")));
        r.git(&["add", "a.txt"]);
        r.write("b.txt", "unstaged bee\n");
        let index_before = r.git(&["ls-files", "-s"]);
        let p = r.patch(|w| {
            w.write(
                "a.txt",
                &lines(|i| match i {
                    1 => Some("staged"),
                    8 => Some("worker"),
                    _ => None,
                }),
            );
            w.write("b.txt", "unstaged bee\nworker bee\n");
        });
        apply_to_checkout(&r.0, &p).unwrap().unwrap();
        assert_eq!(r.git(&["ls-files", "-s"]), index_before);
        assert_eq!(
            r.read("a.txt").unwrap(),
            lines(|i| match i {
                1 => Some("staged"),
                8 => Some("worker"),
                _ => None,
            })
        );
        assert_eq!(r.read("b.txt").unwrap(), "unstaged bee\nworker bee\n");
        // The staged version is still what's staged.
        assert_eq!(
            r.git(&["show", ":a.txt"]) + "\n",
            lines(|i| (i == 1).then_some("staged"))
        );
    }

    #[test]
    fn new_deleted_and_binary_files() {
        let r = Repo::new("e");
        r.write("c.txt", "untracked user file\n");
        let index_before = r.git(&["ls-files", "-s"]);
        let p = r.patch(|w| {
            w.write("new.txt", "new\n");
            std::fs::remove_file(w.0.join("b.txt")).unwrap();
            std::fs::write(w.0.join("img.bin"), [9u8, 0, 8, 255, 0]).unwrap();
        });
        apply_to_checkout(&r.0, &p).unwrap().unwrap();
        assert_eq!(r.read("new.txt").unwrap(), "new\n");
        assert!(r.read("b.txt").is_none());
        assert_eq!(
            std::fs::read(r.0.join("img.bin")).unwrap(),
            [9u8, 0, 8, 255, 0]
        );
        assert_eq!(r.read("c.txt").unwrap(), "untracked user file\n");
        assert_eq!(r.git(&["ls-files", "-s"]), index_before);
    }

    #[test]
    fn new_file_clashing_with_untracked_fails_cleanly() {
        let r = Repo::new("f");
        let p = r.patch(|w| {
            w.write("new.txt", "worker\n");
            w.write("b.txt", "worker bee\n");
        });
        r.write("new.txt", "user's own\n");
        let before = r.state();
        assert!(apply_to_checkout(&r.0, &p).unwrap().is_err());
        assert_eq!(r.state(), before);
    }

    fn mtime(p: &Path) -> std::time::SystemTime {
        std::fs::symlink_metadata(p).unwrap().modified().unwrap()
    }
    fn set_mtime(p: &Path, t: std::time::SystemTime) {
        std::fs::File::open(p).unwrap().set_modified(t).unwrap();
    }
    const OLD: std::time::Duration = std::time::Duration::from_secs(1_000_000_000);
    /// Plain `cp -a`: tmpfs cannot reflink, and what is under test is everything around the copy.
    fn cp(src: &Path, dst: &Path) -> Result<()> {
        if !Command::new("cp")
            .arg("-a")
            .arg("--")
            .arg(src)
            .arg(dst)
            .status()?
            .success()
        {
            bail!("cp failed");
        }
        Ok(())
    }
    fn default_exclude() -> Vec<String> {
        Config::from_layers(&[("built-in".into(), Some(crate::config::DEFAULT.into()))])
            .unwrap()
            .clone_exclude
    }
    /// A plain worktree of `r` at `base`, as `zag new` makes it (removed with `r`'s drop... or by hand).
    fn worktree(r: &Repo, base: &str) -> Repo {
        let wt = r.0.with_extension("cow");
        let _ = std::fs::remove_dir_all(&wt);
        r.git(&[
            "worktree",
            "add",
            "-q",
            "-b",
            "zag/t",
            &wt.display().to_string(),
            base,
        ]);
        Repo(wt)
    }
    /// Everything about the checkout `seed_caches` must not change: status, index (bytes), and the
    /// contents and mtimes of the given files.
    type FileState = (Option<Vec<u8>>, Option<std::time::SystemTime>);
    fn snapshot(r: &Repo, files: &[&str]) -> (String, Vec<u8>, Vec<FileState>) {
        let st = r.git(&[
            "status",
            "--porcelain=v2",
            "--untracked-files=all",
            "--ignored",
        ]);
        let index = std::fs::read(r.0.join(".git/index")).unwrap();
        let files = files
            .iter()
            .map(|f| {
                (
                    std::fs::read(r.0.join(f)).ok(),
                    std::fs::symlink_metadata(r.0.join(f))
                        .ok()
                        .map(|m| m.modified().unwrap()),
                )
            })
            .collect();
        (st, index, files)
    }

    #[test]
    fn seed_copies_ignored_and_carries_mtimes() {
        let r = Repo::new("g");
        r.write(".gitignore", "target/\n.env\n*.log\n");
        r.git(&["add", ".gitignore"]);
        r.git(&["commit", "-qm", "ignore"]);
        let base = r.git(&["rev-parse", "HEAD"]);
        let old = std::time::UNIX_EPOCH + OLD;
        r.write("a.txt", "user's edit\n");
        r.write("c.txt", "untracked\n");
        r.write(".env", "SECRET=1\n");
        r.write("debug.log", "log\n");
        std::fs::create_dir(r.0.join("target")).unwrap();
        r.write("target/x", "cache\n");
        for f in ["a.txt", "b.txt", "target/x"] {
            set_mtime(&r.0.join(f), old);
        }
        let files = ["a.txt", "b.txt", "c.txt", ".env", "target/x", "img.bin"];
        let before = snapshot(&r, &files);
        let w = worktree(&r, &base);
        let note = seed_caches(&r.0, &w.0, &base, &default_exclude(), cp);
        assert_eq!(note, " (build caches: 2 entries CoW-cloned)");
        assert_eq!(w.read("target/x").unwrap(), "cache\n");
        assert_eq!(w.read("debug.log").unwrap(), "log\n");
        assert_eq!(mtime(&w.0.join("target/x")), old);
        // Unchanged in the checkout: its mtime. Changed: the base's content, with a fresh mtime.
        assert_eq!(mtime(&w.0.join("b.txt")), old);
        assert_eq!(w.read("a.txt").unwrap(), lines(|_| None));
        assert!(
            mtime(&w.0.join("a.txt"))
                > std::time::SystemTime::now() - std::time::Duration::from_secs(3600)
        );
        assert!(w.read(".env").is_none());
        assert!(w.read("c.txt").is_none());
        assert!(
            !w.0.join(format!(".zag-cow-probe-{}", std::process::id()))
                .exists()
        );
        let gd = PathBuf::from(w.git(&["rev-parse", "--path-format=absolute", "--git-dir"]));
        assert!(std::fs::read_dir(gd).unwrap().all(|e| {
            !e.unwrap()
                .file_name()
                .to_string_lossy()
                .starts_with("zag-seed-index")
        }));
        assert_eq!(
            w.git(&["status", "--porcelain", "--untracked-files=all"]),
            ""
        );
        assert_eq!(snapshot(&r, &files), before);
        r.git(&["worktree", "remove", "--force", &w.0.display().to_string()]);
    }

    #[test]
    fn seed_skips_what_the_base_tracks() {
        // The base tracks foo/foo (force-added past its own `foo/` rule); the checkout has since
        // dropped it, and has an ignored foo/ign on disk.
        let r = Repo::new("h");
        r.write(".gitignore", "foo/\ntarget/\n");
        std::fs::create_dir(r.0.join("foo")).unwrap();
        r.write("foo/foo", "tracked\n");
        r.git(&["add", "-f", ".gitignore", "foo/foo"]);
        r.git(&["commit", "-qm", "foo"]);
        let base = r.git(&["rev-parse", "HEAD"]);
        r.git(&["rm", "-q", "-r", "foo"]);
        r.git(&["commit", "-qm", "no foo"]);
        std::fs::create_dir(r.0.join("foo")).unwrap();
        r.write("foo/ign", "ignored\n");
        std::fs::create_dir(r.0.join("target")).unwrap();
        r.write("target/x", "cache\n");
        let w = worktree(&r, &base);
        let note = seed_caches(&r.0, &w.0, &base, &default_exclude(), cp);
        assert_eq!(note, " (build caches: 1 entry CoW-cloned)");
        assert_eq!(w.read("foo/foo").unwrap(), "tracked\n");
        assert!(!w.0.join("foo/ign").exists());
        assert!(!w.0.join("foo/foo/foo").exists());
        assert_eq!(w.read("target/x").unwrap(), "cache\n");
        assert_eq!(
            w.git(&["status", "--porcelain", "--untracked-files=all"]),
            ""
        );
        r.git(&["worktree", "remove", "--force", &w.0.display().to_string()]);
    }

    #[test]
    fn seed_uses_the_bases_ignore_rules() {
        let r = Repo::new("i");
        r.write(".gitignore", "target/\n");
        r.git(&["add", ".gitignore"]);
        r.git(&["commit", "-qm", "ignore"]);
        let base = r.git(&["rev-parse", "HEAD"]);
        r.write(".gitignore", "target/\nscratch/\n");
        for d in ["target", "scratch"] {
            std::fs::create_dir(r.0.join(d)).unwrap();
            r.write(&format!("{d}/x"), "x\n");
        }
        let w = worktree(&r, &base);
        assert_eq!(
            seed_caches(&r.0, &w.0, &base, &[], cp),
            " (build caches: 1 entry CoW-cloned)"
        );
        assert!(w.0.join("target/x").exists());
        assert!(!w.0.join("scratch").exists());
        assert_eq!(
            w.git(&["status", "--porcelain", "--untracked-files=all"]),
            ""
        );
        r.git(&["worktree", "remove", "--force", &w.0.display().to_string()]);
    }

    #[test]
    fn seed_never_follows_symlinks() {
        let r = Repo::new("j");
        let outside = r.0.with_extension("outside");
        std::fs::write(&outside, "outside\n").unwrap();
        let old = std::time::UNIX_EPOCH + OLD;
        set_mtime(&outside, old);
        std::os::unix::fs::symlink(&outside, r.0.join("ext")).unwrap();
        r.write(".gitignore", "target/\n");
        r.git(&["add", ".gitignore", "ext"]);
        r.git(&["commit", "-qm", "ext"]);
        let base = r.git(&["rev-parse", "HEAD"]);
        std::fs::create_dir(r.0.join("target")).unwrap();
        r.write("target/x", "cache\n");
        // A newer mtime in the checkout's link: carried over, it would land on `outside`.
        let w = worktree(&r, &base);
        assert_eq!(
            seed_caches(&r.0, &w.0, &base, &[], cp),
            " (build caches: 1 entry CoW-cloned)"
        );
        assert_eq!(mtime(&outside), old);
        assert!(
            std::fs::symlink_metadata(w.0.join("ext"))
                .unwrap()
                .is_symlink()
        );
        r.git(&["worktree", "remove", "--force", &w.0.display().to_string()]);
        let _ = std::fs::remove_file(&outside);
    }

    #[test]
    fn seed_without_cow_copies_nothing() {
        let r = Repo::new("k");
        r.write(".gitignore", "target/\n");
        r.git(&["add", ".gitignore"]);
        r.git(&["commit", "-qm", "ignore"]);
        let base = r.git(&["rev-parse", "HEAD"]);
        std::fs::create_dir(r.0.join("target")).unwrap();
        r.write("target/x", "cache\n");
        set_mtime(&r.0.join("b.txt"), std::time::UNIX_EPOCH + OLD);
        let w = worktree(&r, &base);
        let wt_mtime = mtime(&w.0.join("b.txt"));
        // Fails, after leaving something behind.
        let fail = |_: &Path, dst: &Path| -> Result<()> {
            std::fs::write(dst, "half")?;
            bail!("Operation not supported")
        };
        assert_eq!(seed_caches(&r.0, &w.0, &base, &[], fail), "");
        assert!(!w.0.join("target").exists());
        assert_eq!(mtime(&w.0.join("b.txt")), wt_mtime);
        assert_eq!(
            w.git(&["status", "--porcelain", "--untracked-files=all"]),
            ""
        );
        r.git(&["worktree", "remove", "--force", &w.0.display().to_string()]);
    }

    #[test]
    fn seed_cleans_up_a_failed_entry() {
        let r = Repo::new("l");
        r.write(".gitignore", "target/\nnew/\n");
        r.git(&["add", ".gitignore"]);
        r.git(&["commit", "-qm", "ignore"]);
        let base = r.git(&["rev-parse", "HEAD"]);
        for d in ["target", "deps/new"] {
            std::fs::create_dir_all(r.0.join(d)).unwrap();
            r.write(&format!("{d}/x"), "x\n");
        }
        let w = worktree(&r, &base);
        // deps/new fails half-way: it and the deps/ made for it go; target/ is copied.
        let copy = |src: &Path, dst: &Path| -> Result<()> {
            if src.ends_with("deps/new") {
                std::fs::create_dir(dst)?;
                std::fs::write(dst.join("x"), "half")?;
                bail!("disk full");
            }
            cp(src, dst)
        };
        assert_eq!(
            seed_caches(&r.0, &w.0, &base, &[], copy),
            " (build caches: 1 entry CoW-cloned)"
        );
        assert!(w.0.join("target/x").exists());
        assert!(!w.0.join("deps").exists());
        r.git(&["worktree", "remove", "--force", &w.0.display().to_string()]);
    }

    #[test]
    fn seed_skips_paths_a_sparse_base_tracks() {
        // The base tracks sp/a and t.log (force-added past its own rules); the checkout has since
        // untracked them, so it lists sp/ and t.log as ignored. The worktree is sparse: neither
        // is on its disk, yet both are the base's.
        let r = Repo::new("o");
        r.write(".gitignore", "sp/\n*.log\ntarget/\n");
        std::fs::create_dir(r.0.join("sp")).unwrap();
        r.write("sp/a", "tracked\n");
        r.write("t.log", "tracked\n");
        r.git(&["add", "-f", ".gitignore", "sp/a", "t.log"]);
        r.git(&["commit", "-qm", "sp"]);
        let base = r.git(&["rev-parse", "HEAD"]);
        r.git(&["rm", "-q", "-r", "--cached", "sp", "t.log"]);
        r.git(&["commit", "-qm", "untrack"]);
        r.write("sp/ign", "ignored\n");
        std::fs::create_dir(r.0.join("target")).unwrap();
        r.write("target/x", "cache\n");
        let w = worktree(&r, &base);
        w.git(&[
            "sparse-checkout",
            "set",
            "--no-cone",
            "/*",
            "!/sp/",
            "!/t.log",
        ]);
        assert!(!w.0.join("sp").exists() && !w.0.join("t.log").exists());
        // git's check-ignore already declines these; slot_free does not count on that.
        let out = git_bytes(&w.0, &["ls-files", "-z"]).unwrap();
        let tracked: HashSet<&[u8]> = nul_split(&out).collect();
        let dirs: HashSet<&[u8]> = tracked.iter().flat_map(|p| dir_prefixes(p)).collect();
        for rel in ["sp", "sp/a", "t.log"] {
            assert!(!slot_free(&w.0, rel.as_bytes(), &tracked, &dirs), "{rel}");
        }
        assert!(slot_free(&w.0, b"spx", &tracked, &dirs));
        assert_eq!(
            seed_caches(&r.0, &w.0, &base, &[], cp),
            " (build caches: 1 entry CoW-cloned)"
        );
        assert!(!w.0.join("sp").exists());
        assert!(!w.0.join("t.log").exists());
        assert!(w.0.join("target/x").exists());
        assert_eq!(
            w.git(&["status", "--porcelain", "--untracked-files=all"]),
            ""
        );
        r.git(&["worktree", "remove", "--force", &w.0.display().to_string()]);
    }

    #[test]
    fn seed_takes_names_that_look_like_pathspec_magic() {
        let r = Repo::new("p");
        r.write(".gitignore", "*.log\ntarget/\n");
        r.git(&["add", ".gitignore"]);
        r.git(&["commit", "-qm", "ignore"]);
        let base = r.git(&["rev-parse", "HEAD"]);
        r.write(":!a.log", "x\n");
        std::fs::create_dir(r.0.join("target")).unwrap();
        r.write("target/x", "cache\n");
        let w = worktree(&r, &base);
        assert_eq!(
            seed_caches(&r.0, &w.0, &base, &[], cp),
            " (build caches: 2 entries CoW-cloned)"
        );
        assert_eq!(w.read(":!a.log").unwrap(), "x\n");
        assert_eq!(
            w.git(&["status", "--porcelain", "--untracked-files=all"]),
            ""
        );
        r.git(&["worktree", "remove", "--force", &w.0.display().to_string()]);
    }

    #[test]
    fn seed_cleans_files_the_base_does_not_ignore() {
        // The base ignores what is in dir/ but dir/keep; the checkout, all of dir/.
        let r = Repo::new("q");
        r.write(".gitignore", "dir/**\n!dir/keep\n");
        r.git(&["add", ".gitignore"]);
        r.git(&["commit", "-qm", "ignore"]);
        let base = r.git(&["rev-parse", "HEAD"]);
        r.write(".gitignore", "dir/\n");
        std::fs::create_dir(r.0.join("dir")).unwrap();
        r.write("dir/keep", "keep\n");
        r.write("dir/x", "x\n");
        let w = worktree(&r, &base);
        assert_eq!(
            seed_caches(&r.0, &w.0, &base, &[], cp),
            " (build caches: 1 entry CoW-cloned)"
        );
        assert!(w.0.join("dir/x").exists());
        assert!(!w.0.join("dir/keep").exists());
        assert_eq!(
            w.git(&["status", "--porcelain", "--untracked-files=all"]),
            ""
        );
        assert_eq!(r.read("dir/keep").unwrap(), "keep\n");
        r.git(&["worktree", "remove", "--force", &w.0.display().to_string()]);
    }

    #[test]
    fn seed_keeps_racy_git_working() {
        let r = Repo::new("r");
        // ctime cannot be set back; without this it alone would give the change away.
        r.git(&["config", "core.trustctime", "false"]);
        r.write(".gitignore", "target/\n");
        r.git(&["add", ".gitignore"]);
        r.git(&["commit", "-qm", "ignore"]);
        let base = r.git(&["rev-parse", "HEAD"]);
        std::fs::create_dir(r.0.join("target")).unwrap();
        r.write("target/x", "cache\n");
        // b.txt changed in place, same size and mtime, so its index entry's stat data still
        // matches; the index is no newer than the entry, so git must look at the content. An old
        // mtime: git may compare whole seconds, and a fresh copy of the index must be newer.
        let t = std::time::UNIX_EPOCH + OLD;
        set_mtime(&r.0.join("b.txt"), t);
        r.git(&["update-index", "--refresh"]);
        assert!(
            r.git(&["ls-files", "--debug", "b.txt"])
                .contains("mtime: 1000000000:")
        );
        r.write("b.txt", "BEE\n");
        set_mtime(&r.0.join("b.txt"), t);
        set_mtime(&r.0.join(".git/index"), t);
        let w = worktree(&r, &base);
        assert_eq!(
            seed_caches(&r.0, &w.0, &base, &[], cp),
            " (build caches: 1 entry CoW-cloned)"
        );
        assert_eq!(w.read("b.txt").unwrap(), "bee\n");
        assert_ne!(mtime(&w.0.join("b.txt")), t);
        r.git(&["worktree", "remove", "--force", &w.0.display().to_string()]);
    }

    #[test]
    fn seed_without_an_index_in_the_checkout() {
        let r = Repo::new("s");
        r.write(".gitignore", "target/\n");
        r.git(&["add", ".gitignore"]);
        r.git(&["commit", "-qm", "ignore"]);
        let base = r.git(&["rev-parse", "HEAD"]);
        std::fs::create_dir(r.0.join("target")).unwrap();
        r.write("target/x", "cache\n");
        set_mtime(&r.0.join("b.txt"), std::time::UNIX_EPOCH + OLD);
        let w = worktree(&r, &base);
        let wt_mtime = mtime(&w.0.join("b.txt"));
        std::fs::remove_file(r.0.join(".git/index")).unwrap();
        carry_mtimes(&r.0, &w.0, &base).unwrap();
        assert_eq!(mtime(&w.0.join("b.txt")), wt_mtime);
        assert_eq!(
            seed_caches(&r.0, &w.0, &base, &[], cp),
            " (build caches: 1 entry CoW-cloned)"
        );
        assert!(!r.0.join(".git/index").exists());
        r.git(&["worktree", "remove", "--force", &w.0.display().to_string()]);
    }

    #[test]
    fn remove_worktree_leaves_unregistered_dirs_alone() {
        let r = Repo::new("n");
        // A directory where a stale record says a worktree was: never git's to remove.
        let other = r.0.with_extension("other");
        std::fs::create_dir_all(other.join("d")).unwrap();
        std::fs::write(
            other.join("d/f"),
            "mine
",
        )
        .unwrap();
        let e = remove_worktree(&r.0, &other).unwrap_err().to_string();
        assert!(e.contains("not a linked worktree"), "{e}");
        assert_eq!(
            std::fs::read_to_string(other.join("d/f")).unwrap(),
            "mine\n"
        );
        // Nor is the main checkout, nor a path that is not there.
        assert!(remove_worktree(&r.0, &r.0).is_err());
        assert!(r.read("b.txt").is_some());
        assert!(remove_worktree(&r.0, &r.0.with_extension("missing")).is_err());
        std::fs::remove_dir_all(&other).unwrap();
    }

    #[test]
    fn remove_worktree_with_read_only_dirs() {
        use std::os::unix::fs::PermissionsExt;
        let r = Repo::new("m");
        let base = r.git(&["rev-parse", "HEAD"]);
        let w = worktree(&r, &base);
        std::fs::create_dir_all(w.0.join("cache/ro/deeper")).unwrap();
        w.write("cache/ro/deeper/f", "f\n");
        w.write("cache/ro/g", "g\n");
        std::os::unix::fs::symlink("/", w.0.join("cache/ro/root")).unwrap();
        for d in ["cache/ro/deeper", "cache/ro"] {
            std::fs::set_permissions(w.0.join(d), std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        // Through another spelling of the same path.
        remove_worktree(
            &r.0,
            &w.0.parent()
                .unwrap()
                .join(".")
                .join(w.0.file_name().unwrap()),
        )
        .unwrap();
        assert!(!w.0.exists());
        assert!(!r.git(&["worktree", "list", "--porcelain"]).contains(".cow"));
        // make_writable alone, on a plain tree.
        let t = r.0.join("t");
        std::fs::create_dir_all(t.join("a/b")).unwrap();
        std::fs::write(t.join("a/b/f"), "f").unwrap();
        for d in ["a/b", "a", ""] {
            std::fs::set_permissions(t.join(d), std::fs::Permissions::from_mode(0o555)).unwrap();
        }
        make_writable(&t);
        assert_eq!(
            std::fs::metadata(t.join("a/b"))
                .unwrap()
                .permissions()
                .mode()
                & 0o777,
            0o755
        );
        std::fs::remove_dir_all(&t).unwrap();
        r.git(&["branch", "-D", "zag/t"]);
    }

    #[test]
    fn codex_launch_argv() {
        let p = Profile {
            name: "astra".into(),
            agent: "codex".into(),
            model: Some("gpt-6.3-astra".into()),
            effort: Some("high".into()),
            args: vec!["--search".into()],
            ..Default::default()
        };
        let rules = "say \"hi\"\n\t规则 \\ end";
        let argv = codex_args(&p, "/a \"b\"/w.1", rules, Some("--fix bug"));
        assert_eq!(argv[..3], ["--no-daemon", "--approve-for-me", "-c"]);
        // Both must read back as the TOML values codex is to see.
        let t: toml::Table = toml::from_str(&argv[3]).unwrap();
        assert_eq!(t["developer_instructions"].as_str(), Some(rules));
        let t: toml::Table = toml::from_str(&argv[5]).unwrap();
        assert_eq!(
            t["projects"]["/a \"b\"/w.1"]["trust_level"].as_str(),
            Some("trusted")
        );
        assert_eq!(
            argv[6..],
            [
                "-c",
                "check_for_update_on_startup=false",
                "--model",
                "gpt-6.3-astra",
                "--profile",
                "zag-effort-high",
                "--search",
                "--",
                "--fix bug",
            ]
        );
        // The boss: no prompt.
        assert_eq!(
            codex_args(&p, "/r", rules, None).last().unwrap(),
            "--search"
        );
    }

    #[test]
    fn codex_custom_permissions_still_override_defaults() {
        let mut p = Profile {
            agent: "codex".into(),
            args: vec!["-c".into(), "approvals_reviewer=\"user\"".into()],
            ..Default::default()
        };
        let args = codex_args(&p, "/r", "", None);
        assert!(!args.iter().any(|a| a == "--approve-for-me"));
        assert!(args.ends_with(&p.args));
        p.args = vec!["--approve-for-me".into()];
        let args = codex_args(&p, "/r", "", None);
        assert_eq!(args.iter().filter(|a| *a == "--approve-for-me").count(), 1);
        for flag in [
            "--profile=mine",
            "--yolo",
            "--dangerously-bypass-approvals-and-sandbox",
        ] {
            p.args = vec!["--no-daemon".into(), flag.into()];
            let args = codex_args(&p, "/r", "", None);
            assert_eq!(args.iter().filter(|a| *a == "--no-daemon").count(), 1);
            assert!(
                !args
                    .iter()
                    .any(|a| a == "--approve-for-me" || a.starts_with("sandbox_mode="))
            );
        }
        assert!(custom_codex_permissions(&[
            "-c".into(),
            "approval_policy.reject.sandbox_approval=true".into()
        ]));
    }

    #[test]
    fn agy_worker_launch_argv() {
        let p = Profile {
            name: "neon".into(),
            agent: "agy".into(),
            model: Some("gemini-4-neon".into()),
            effort: Some("high".into()),
            args: vec!["--extra".into(), "val".into()],
            ..Default::default()
        };
        let argv = agy_worker_args(
            &p,
            "/repo.wt/w1",
            "/repo/.git",
            "/state/prompts/terminal_2",
            Some("fix bug"),
        );
        assert_eq!(argv[0], "--settings");
        let settings: serde_json::Value = serde_json::from_str(&argv[1]).unwrap();
        assert_eq!(
            settings,
            serde_json::json!({ "trustedWorkspaces": ["/repo.wt/w1", "/repo/.git", "/state/prompts/terminal_2"] })
        );
        assert_eq!(
            &argv[2..],
            &[
                "--add-dir",
                "/state/prompts/terminal_2",
                "--add-dir",
                "/repo/.git",
                "--mode",
                "auto",
                "--model",
                "gemini-4-neon",
                "--effort",
                "high",
                "--extra",
                "val",
                "-i",
                "fix bug",
            ]
        );

        let minimal = Profile {
            name: "agy".into(),
            agent: "agy".into(),
            ..Default::default()
        };
        let argv = agy_worker_args(&minimal, "/wt", "/repo/.git", "/prompts/t", None);
        assert_eq!(
            &argv[2..],
            &[
                "--add-dir",
                "/prompts/t",
                "--add-dir",
                "/repo/.git",
                "--mode",
                "auto"
            ]
        );
    }

    #[test]
    fn agy_boss_launch_argv() {
        let p = Profile {
            name: "neon".into(),
            agent: "agy".into(),
            model: Some("gemini-4-neon".into()),
            effort: Some("high".into()),
            args: vec!["--verbose".into()],
            ..Default::default()
        };
        let argv = agy_boss_args(
            &p,
            "/repo",
            "/state/prompts/terminal_1",
            "/home/u/.cargo/bin/zag",
        );
        assert_eq!(argv[0], "--settings");
        let settings: serde_json::Value = serde_json::from_str(&argv[1]).unwrap();
        assert_eq!(
            settings,
            serde_json::json!({
                "trustedWorkspaces": ["/repo", "/state/prompts/terminal_1"],
                "permissions": { "allow": ["command(zag)", "command(/home/u/.cargo/bin/zag)"] }
            })
        );
        assert_eq!(
            &argv[2..],
            &[
                "--add-dir",
                "/state/prompts/terminal_1",
                "--model",
                "gemini-4-neon",
                "--effort",
                "high",
                "--verbose",
            ]
        );
        assert!(!argv.iter().any(|a| a == "-i" || a == "--mode"));

        // Fallback when zag_bin is literally "zag": no duplicate allow rule.
        let minimal = Profile {
            name: "agy".into(),
            agent: "agy".into(),
            ..Default::default()
        };
        let argv = agy_boss_args(&minimal, "/repo", "/prompts/t", "zag");
        let settings: serde_json::Value = serde_json::from_str(&argv[1]).unwrap();
        assert_eq!(
            settings["permissions"]["allow"],
            serde_json::json!(["command(zag)"])
        );
        assert_eq!(&argv[2..], &["--add-dir", "/prompts/t"]);
    }

    #[test]
    fn git_common_dir_in_linked_worktree() {
        let r = Repo::new("gcommon");
        let wt = r.0.with_extension("wt");
        let _ = std::fs::remove_dir_all(&wt);
        r.git(&[
            "worktree",
            "add",
            "-q",
            "--detach",
            &wt.display().to_string(),
            "HEAD",
        ]);
        let common = git_common_dir(&wt).unwrap();
        assert_eq!(
            PathBuf::from(&common),
            r.0.join(".git").canonicalize().unwrap()
        );
        r.git(&["worktree", "remove", "--force", &wt.display().to_string()]);
    }
}

#[cfg(test)]
mod review_tests {
    use super::*;

    fn sh(dir: &Path, args: &[&str]) -> String {
        git(dir, args).unwrap()
    }
    fn repo(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("zag-rtest-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub/deep")).unwrap();
        sh(&dir, &["init", "-q", "-b", "main"]);
        sh(&dir, &["config", "user.email", "t@t"]);
        sh(&dir, &["config", "user.name", "t"]);
        sh(&dir, &["config", "commit.gpgsign", "false"]);
        let body: String = (0..10).map(|i| format!("line {i}\n")).collect();
        std::fs::write(dir.join("sub/deep/x.txt"), &body).unwrap();
        std::fs::write(dir.join("sub/y.txt"), "why\n").unwrap();
        sh(&dir, &["add", "-A"]);
        sh(&dir, &["commit", "-qm", "base"]);
        dir
    }
    /// Worker patch: a linked worktree off HEAD, edited, diffed like `worker_patch`.
    fn patch(dir: &Path, edit: impl Fn(&Path)) -> Vec<u8> {
        let wt = dir.with_extension("wt");
        let _ = std::fs::remove_dir_all(&wt);
        sh(
            dir,
            &[
                "worktree",
                "add",
                "-q",
                "--detach",
                &wt.display().to_string(),
                "HEAD",
            ],
        );
        edit(&wt);
        let base = sh(dir, &["rev-parse", "HEAD"]);
        let p = worker_patch(&wt, &base).unwrap();
        sh(
            dir,
            &["worktree", "remove", "--force", &wt.display().to_string()],
        );
        p
    }
    fn leftovers(dir: &Path) -> Vec<String> {
        let gd = PathBuf::from(sh(
            dir,
            &["rev-parse", "--path-format=absolute", "--git-dir"],
        ));
        std::fs::read_dir(gd)
            .unwrap()
            .filter_map(|e| {
                let n = e.unwrap().file_name().to_string_lossy().to_string();
                n.starts_with("zag-merge-index").then_some(n)
            })
            .collect()
    }

    #[test]
    fn subdir_rename_and_cleanup() {
        let dir = repo("ren");
        let p = patch(&dir, |w| {
            std::fs::rename(w.join("sub/deep/x.txt"), w.join("sub/moved.txt")).unwrap();
            std::fs::write(w.join("sub/deep/new.txt"), "n\n").unwrap();
        });
        assert!(
            String::from_utf8_lossy(&p).contains("rename from"),
            "{}",
            String::from_utf8_lossy(&p)
        );
        // User edits the renamed file meanwhile, unstaged.
        let body: String = (0..10)
            .map(|i| {
                if i == 2 {
                    "user\n".into()
                } else {
                    format!("line {i}\n")
                }
            })
            .collect();
        std::fs::write(dir.join("sub/deep/x.txt"), &body).unwrap();
        let idx = sh(&dir, &["ls-files", "-s"]);
        apply_to_checkout(&dir, &p).unwrap().unwrap();
        assert!(!dir.join("sub/deep/x.txt").exists());
        assert_eq!(
            std::fs::read_to_string(dir.join("sub/moved.txt")).unwrap(),
            body
        );
        assert_eq!(
            std::fs::read_to_string(dir.join("sub/deep/new.txt")).unwrap(),
            "n\n"
        );
        assert_eq!(sh(&dir, &["ls-files", "-s"]), idx);
        assert!(leftovers(&dir).is_empty());
        // Conflict path cleans up too.
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_noprefix_config() {
        let dir = repo("nopfx");
        sh(&dir, &["config", "diff.noprefix", "true"]);
        let p = patch(&dir, |w| {
            std::fs::write(w.join("sub/deep/added.txt"), "a\n").unwrap()
        });
        let r = apply_to_checkout(&dir, &p).unwrap();
        let ok = dir.join("sub/deep/added.txt").exists();
        let wrong = dir.join("deep/added.txt").exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(
            r.is_ok() && ok && !wrong,
            "result {r:?}, right place {ok}, wrong place {wrong}"
        );
    }

    #[test]
    fn checkout_is_linked_worktree() {
        let dir = repo("lwt");
        let main = dir.with_extension("main");
        let _ = std::fs::remove_dir_all(&main);
        sh(
            &dir,
            &[
                "worktree",
                "add",
                "-q",
                "-b",
                "m",
                &main.display().to_string(),
            ],
        );
        std::fs::write(main.join("sub/y.txt"), "why\nuser\n").unwrap();
        sh(&main, &["add", "sub/y.txt"]);
        let idx = sh(&main, &["ls-files", "-s"]);
        let p = patch(&main, |w| {
            std::fs::write(w.join("sub/deep/x.txt"), "worker\n").unwrap()
        });
        apply_to_checkout(&main, &p).unwrap().unwrap();
        assert_eq!(
            std::fs::read_to_string(main.join("sub/deep/x.txt")).unwrap(),
            "worker\n"
        );
        assert_eq!(sh(&main, &["ls-files", "-s"]), idx);
        assert!(leftovers(&main).is_empty());
        sh(
            &dir,
            &["worktree", "remove", "--force", &main.display().to_string()],
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn already_applied_is_ok_and_conflict_cleans_up() {
        let dir = repo("again");
        let p = patch(&dir, |w| {
            std::fs::write(w.join("sub/y.txt"), "worker\n").unwrap()
        });
        apply_to_checkout(&dir, &p).unwrap().unwrap();
        apply_to_checkout(&dir, &p).unwrap().unwrap();
        assert_eq!(
            std::fs::read_to_string(dir.join("sub/y.txt")).unwrap(),
            "worker\n"
        );
        std::fs::write(dir.join("sub/y.txt"), "user\n").unwrap();
        assert!(apply_to_checkout(&dir, &p).unwrap().is_err());
        assert!(leftovers(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
