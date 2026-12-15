//! The workbench flows: open the boss tab, launch agents in panes, dispatch / diff / merge / remove workers.

use crate::store::Store;
use crate::{plugin, prompts, zellij};
use anyhow::{Context, Result, bail};
use std::io::Write;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

/// Absolute path of this binary: panes zellij spawns may not have it on PATH.
pub fn zag_bin() -> String {
    std::env::current_exe().map(|p| p.display().to_string()).unwrap_or_else(|_| "zag".into())
}

/// Commands zellij spawns get the zellij server's environment, whose PATH may be much thinner than
/// ours (e.g. no ~/.cargo/bin). Every pane zag starts runs `env PATH=<ours> zag ...`.
fn via_zag(args: &[&str]) -> Vec<String> {
    let mut v = vec!["env".to_string(), format!("PATH={}", std::env::var("PATH").unwrap_or_default()), zag_bin()];
    v.extend(args.iter().map(|s| s.to_string()));
    v
}

pub fn git(dir: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&git_bytes(dir, args)?).trim_end().to_string())
}

/// `git`, stdout byte-for-byte (patches may hold binary hunks and non-UTF-8 text).
fn git_bytes(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    let out = Command::new("git").arg("--no-optional-locks").arg("-C").arg(dir).args(args).output()?;
    if !out.status.success() {
        bail!("git {} failed: {}", args.join(" "), String::from_utf8_lossy(&out.stderr).trim());
    }
    Ok(out.stdout)
}

fn repo_top() -> Result<(PathBuf, String)> {
    let top = PathBuf::from(git(Path::new("."), &["rev-parse", "--show-toplevel"]).context("run zag inside a git repo")?);
    let name = top.file_name().context("repo has no name")?.to_string_lossy().to_string();
    Ok((top, name))
}

/// `zag` with no arguments: open a tab running the boss for the current repo.
/// It is an ordinary tab (the user's own tab template, bars included); workers get a tab of their own.
pub fn up(no_focus: bool) -> Result<()> {
    let (top, repo) = repo_top()?;
    let top_s = top.display().to_string();
    let tab = format!("zag:{repo}");
    let boss = via_zag(&["_run", "boss", "claude", "--role", "boss"]);

    if let Some((session, _)) = zellij::me() {
        zellij::new_tab_cmd(&session, &tab, &top_s, &boss, no_focus)?;
        println!("opened tab {tab}");
        return Ok(());
    }
    // Not inside zellij: a session of its own, created in the background, then attached.
    let session = format!("zag-{repo}");
    let exists = Command::new("zellij")
        .args(["list-sessions", "--short", "--no-formatting"])
        .output()
        .map(|o| String::from_utf8_lossy(&o.stdout).lines().any(|l| l.trim() == session))
        .unwrap_or(false);
    if !exists {
        let ok = Command::new("zellij").args(["attach", "--create-background", &session]).status()?.success();
        if !ok {
            bail!("could not create zellij session {session}");
        }
        zellij::new_tab_cmd(&session, &tab, &top_s, &boss, false)?;
    }
    Err(Command::new("zellij").args(["attach", &session]).exec()).context("attaching to zellij")
}

pub struct RunArgs {
    pub name: String,
    pub agent: String,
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
    let cwd = std::env::current_dir()?.canonicalize()?.display().to_string();
    {
        let _lock = store.lock()?;
        store.set_alias(&me, &a.name)?;
        let mut rec = store.pane(&me)?;
        rec.kind = Some(a.agent.clone());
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
        plugin::call(&session, "register", &plugin::agent_json(&me, &a.name, &a.role, a.boss.as_deref(), worktree))
    });
    if let Err(e) = registered {
        eprintln!("zag: warning: {e:#}");
        std::thread::sleep(std::time::Duration::from_secs(3));
    }

    let zag = zag_bin();
    let branch = format!("zag/{}", a.name);
    let mut cmd = match (a.agent.as_str(), a.role.as_str()) {
        ("claude", role) => {
            let rules = if role == "boss" { prompts::boss(&zag) } else { prompts::worker(&a.name, &cwd, &branch) };
            let mut c = Command::new("claude");
            c.arg("--append-system-prompt").arg(rules);
            c.arg("-n").arg(&a.name);
            if role == "worker" {
                c.args(["--permission-mode", "auto"]);
            }
            c.args(a.prompt.iter());
            c
        }
        ("agy", "worker") => {
            // agy has no system-prompt flag: the rules ride along in the first prompt.
            let rules = prompts::worker(&a.name, &cwd, &branch);
            let prompt = format!("{}\n\n---\n{rules}", a.prompt.as_deref().unwrap_or(""));
            // Trust is exact-path in agy; grant it for this session only, nothing is saved.
            let settings = serde_json::json!({ "trustedWorkspaces": [cwd] }).to_string();
            let mut c = Command::new("agy");
            c.args(["--settings", &settings, "--mode", "auto", "-i", &prompt]);
            c
        }
        (agent, role) => bail!("unsupported: {agent} as {role}"),
    };
    let err = cmd.exec();
    eprintln!("zag: failed to start {}: {err}", a.agent);
    std::thread::sleep(std::time::Duration::from_secs(3600));
    Ok(())
}

/// Start a worker. Workers live in a background tab of their own, stacked; the first one opens it.
pub fn new(store: &Store, session: &str, me: &str, name: &str, agent: &str, base: &str, prompt: &str) -> Result<()> {
    let live: Vec<String> = zellij::list_panes(session)?.iter().filter(|p| !p.exited).map(|p| p.key()).collect();
    let stale = match store.by_alias(name) {
        Ok((key, _)) if live.contains(&key) => bail!("{name:?} is already taken by a live pane"),
        Ok((key, _)) => Some(key),
        Err(_) => None,
    };
    let (top, repo) = repo_top()?;
    let top_s = top.display().to_string();
    let wt = top.parent().context("repo has no parent")?.join(format!("{repo}.wt")).join(name);
    let wt_s = wt.display().to_string();
    let base_sha = git(&top, &["rev-parse", base])?;
    git(&top, &["worktree", "add", "-b", &format!("zag/{name}"), &wt_s, &base_sha])?;
    // Only now drop the dead pane's record: if the worktree could not be made (its old worktree or
    // branch is still there), the record is what `zag merge` / `zag rm` need to deal with them.
    if let Some(key) = stale {
        store.remove_pane(&key)?;
    }

    let cmd = via_zag(&[
        "_run", name, agent, "--role", "worker", "--boss", me, "--base", &base_sha, "--repo", &top_s, "--", prompt,
    ]);
    // A live worker of this boss to stack onto, if any.
    let sibling = store
        .panes()?
        .into_iter()
        .find(|(k, r)| live.contains(k) && r.role.as_deref() == Some("worker") && r.boss.as_deref() == Some(me))
        .map(|(k, _)| k);
    let key = match sibling {
        Some(sib) => zellij::new_pane_stacked(session, &sib, name, &wt_s, &cmd)?,
        None => zellij::new_tab_pane(session, &format!("zag-workers:{repo}"), name, &wt_s, &cmd)?,
    };
    println!("{name}: {agent} worker in {key}, worktree {wt_s}");
    Ok(())
}

fn worker(store: &Store, name: &str) -> Result<(String, crate::store::PaneRecord, PathBuf, PathBuf, String)> {
    let (key, rec) = store.by_alias(name)?;
    if rec.role.as_deref() != Some("worker") {
        bail!("{name:?} is not a worker");
    }
    let wt = PathBuf::from(rec.worktree.clone().context("worker has no worktree")?);
    let repo = PathBuf::from(rec.repo.clone().context("worker has no repo")?);
    let base = rec.base.clone().context("worker has no base")?;
    Ok((key, rec, wt, repo, base))
}

/// The worker's whole change vs. where it branched: committed, uncommitted and new files,
/// minus its report file.
fn worker_patch(wt: &Path, base: &str) -> Result<Vec<u8>> {
    git(wt, &["add", "--all", "--intent-to-add"])?;
    git_bytes(wt, &["diff", "--binary", "--color=never", base, "--", ".", ":(exclude).zag-report.md"])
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

/// `git apply --3way` in `repo` (against `index` instead of the real index, if given).
/// Returns success and git's output.
fn apply(repo: &Path, patch: &[u8], index: Option<&Path>) -> Result<(bool, String)> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).args(["apply", "--3way", "--whitespace=nowarn"]);
    if let Some(index) = index {
        cmd.arg("--cached").env("GIT_INDEX_FILE", index);
    }
    let mut child = cmd.stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    // If git quits early its own error says why; a broken pipe here would only hide that.
    let wrote = child.stdin.take().context("git apply stdin")?.write_all(patch);
    let out = child.wait_with_output()?;
    let msg = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
    if out.status.success() {
        wrote.context("feeding the patch to git apply")?;
    }
    Ok((out.status.success(), msg.trim().to_string()))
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
    // A conflicting `git apply --3way` writes the clean files and conflict markers into the main
    // checkout. Try it first on a copy of the index, so a conflict leaves the main checkout alone.
    let index = PathBuf::from(git(&repo, &["rev-parse", "--path-format=absolute", "--git-path", "index"])?);
    let trial = std::env::temp_dir().join(format!("zag-merge-index-{}", std::process::id()));
    let _ = std::fs::remove_file(&trial);
    if index.exists() {
        std::fs::copy(&index, &trial).context("copying the index for a trial merge")?;
    }
    let tried = apply(&repo, &patch, Some(&trial));
    let _ = std::fs::remove_file(&trial);
    let (ok, msg) = tried?;
    if !ok {
        bail!("merge of {name} into {} had conflicts or failed; nothing was applied:\n{msg}", repo.display());
    }
    let (ok, msg) = apply(&repo, &patch, None)?;
    if !ok {
        bail!("merge of {name} into {} failed:\n{msg}", repo.display());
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
                    bail!("{name} has unmerged changes; `zag merge {name}` first, or `zag rm --force {name}`")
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
        git(&repo, &["worktree", "remove", "--force", &wt.display().to_string()])?;
    } else {
        // The directory was deleted by hand: git still counts the branch as checked out there
        // and refuses to delete it until the stale worktree entry is pruned.
        let _ = git(&repo, &["worktree", "prune"]);
    }
    if let Err(e) = git(&repo, &["branch", "-D", rec.branch.as_deref().unwrap_or(&format!("zag/{name}"))]) {
        eprintln!("zag: warning: {e:#}");
    }
    store.remove_pane(&key)?;
    println!("removed {name}");
    Ok(())
}
