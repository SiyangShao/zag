//! The workbench flows: open the boss tab, launch agents in panes, dispatch / diff / merge / remove workers.

use crate::config::{Config, Profile};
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
pub fn up(no_focus: bool, profile: &Profile) -> Result<()> {
    let (top, repo) = repo_top()?;
    let top_s = top.display().to_string();
    let tab = format!("zag:{repo}");
    let profile_json = serde_json::to_string(profile)?;
    let boss_cmd = |name: &str| via_zag(&["_run", name, "--profile", &profile_json, "--role", "boss"]);

    if let Some((session, _)) = zellij::me() {
        // One session may hold the bosses of several repos; each needs a name of its own, or the
        // second would take `boss` away from the first (aliases are unique per session).
        let store = Store::open(&session)?;
        let live: Vec<String> = zellij::list_panes(&session)?.iter().filter(|p| !p.exited).map(|p| p.key()).collect();
        let taken = |n: &str| store.by_alias(n).is_ok_and(|(k, _)| live.contains(&k));
        let name = ["boss".to_string(), format!("boss-{repo}")]
            .into_iter()
            .find(|n| !taken(n))
            .with_context(|| format!("both `boss` and `boss-{repo}` are open in this session (see `zag ls`)"))?;
        zellij::new_tab_cmd(&session, &tab, &top_s, &boss_cmd(&name), no_focus)?;
        println!("opened tab {tab}: {name} {}", profile.label());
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
        zellij::new_tab_cmd(&session, &tab, &top_s, &boss_cmd("boss"), false)?;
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
    let cwd = std::env::current_dir()?.canonicalize()?.display().to_string();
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
        plugin::call(&session, "register", &plugin::agent_json(&me, &a.name, &a.role, a.boss.as_deref(), worktree, Some(&a.profile.label())))
    });
    if let Err(e) = registered {
        eprintln!("zag: warning: {e:#}");
        std::thread::sleep(std::time::Duration::from_secs(3));
    }

    let zag = zag_bin();
    let branch = format!("zag/{}", a.name);
    // The plugin labels messages with the sender's first alias, else its pane key; match that.
    let boss = a.boss.as_deref().map(|b| store.alias_of(b).unwrap_or_else(|| b.to_string())).unwrap_or_else(|| "boss".into());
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
            c.args(agy_worker_args(p, &cwd, &git_common, &prompt_dir, a.prompt.as_deref()));
            c
        }
        ("agy", "boss") => {
            let prompt_dir = store.write_prompt(&me, &rules)?.display().to_string();
            let mut c = Command::new("agy");
            c.args(agy_boss_args(p, &cwd, &prompt_dir, &zag));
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
    let raw = git(dir, &["rev-parse", "--path-format=absolute", "--git-common-dir"])?;
    let p = PathBuf::from(&raw);
    Ok(p.canonicalize().unwrap_or(p).display().to_string())
}

/// Launch arguments for an `agy` worker.
/// Rules enter system instructions via `--add-dir <prompt_dir>` (`GEMINI.md`); the main repo's
/// `.git` common dir is added so git works inside the linked-worktree sandbox without exposing the
/// main checkout. Trust is granted for this session only, nothing is saved.
fn agy_worker_args(p: &Profile, worktree: &str, git_common_dir: &str, prompt_dir: &str, prompt: Option<&str>) -> Vec<String> {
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

/// Start a worker. Workers live in a background tab of their own, stacked; the first one opens it.
pub fn new(store: &Store, session: &str, me: &str, name: &str, profile: &Profile, base: &str, prompt: &str) -> Result<()> {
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
    let branch = format!("zag/{name}");
    let cloned = if Config::load(&top)?.clone == "off" {
        git(&top, &["worktree", "add", "-b", &branch, &wt_s, &base_sha])?;
        false
    } else {
        git(&top, &["worktree", "add", "--no-checkout", "-b", &branch, &wt_s, &base_sha])?;
        match clone_checkout(&top, &wt, cow_copy) {
            Ok(cloned) => cloned,
            Err(e) => {
                // Nothing is in it yet: take it away, so the same name can be tried again.
                let _ = git(&top, &["worktree", "remove", "--force", &wt_s]);
                let _ = git(&top, &["branch", "-D", &branch]);
                return Err(e);
            }
        }
    };
    // Only now drop the dead pane's record: if the worktree could not be made (its old worktree or
    // branch is still there), the record is what `zag merge` / `zag rm` need to deal with them.
    if let Some(key) = stale {
        store.remove_pane(&key)?;
    }

    let profile_json = serde_json::to_string(profile)?;
    let cmd = via_zag(&[
        "_run", name, "--profile", &profile_json, "--role", "worker", "--boss", me, "--base", &base_sha, "--repo", &top_s, "--", prompt,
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
    let how = if cloned { format!(" (CoW clone of {top_s}, gitignored files included)") } else { String::new() };
    println!("{name}: {} worker in {key}, worktree {wt_s}{how}", profile.label());
    Ok(())
}

/// Fill `wt`, a worktree just added with `--no-checkout`, from the checkout `top`: copy every
/// top-level entry but `.git` with `copy` (a copy-on-write clone, keeping mtimes), then make the
/// tracked files the worktree's HEAD and drop untracked files that are not ignored. What is left
/// of `top` is its gitignored files, build caches among them, with their mtimes, so builds in `wt`
/// start warm. Submodules are left empty, as a plain checkout leaves them. If `copy` fails, falls
/// back to a plain checkout. Returns whether it cloned.
fn clone_checkout(top: &Path, wt: &Path, copy: impl Fn(&Path, &Path) -> Result<()>) -> Result<bool> {
    let copied = (|| -> Result<()> {
        let mut entries = vec![];
        for entry in std::fs::read_dir(top)? {
            let entry = entry?;
            if entry.file_name() != ".git" {
                entries.push((entry.file_type()?.is_dir(), entry.file_name()));
            }
        }
        // Files first: where cloning is not supported, `cp -r` still walks a whole directory
        // (all of target/) failing file by file; a small file fails at once.
        entries.sort();
        for (_, name) in entries {
            copy(&top.join(&name), &wt.join(&name))?;
        }
        Ok(())
    })();
    if let Err(e) = copied {
        eprintln!("zag: warning: CoW clone unavailable ({e:#}), using a plain checkout");
        git(wt, &["clean", "-ffdxq"])?;
        git(wt, &["reset", "-q", "--hard"])?;
        return Ok(false);
    }
    // Not `reset --hard`: that would rewrite every file and lose its mtime. A mixed reset builds
    // the index and refreshes it, so files the same as HEAD are left alone; checkout then restores
    // only the ones `top` had changed or deleted.
    git(wt, &["reset", "-q"])?;
    // A copied submodule's `.git` file points at `../.git/modules/...`, which in a worktree is
    // not there. Pointing it back at the main repo's would share the submodule's index and HEAD
    // with the checkout; leave it empty instead, like a plain checkout does.
    for entry in git_bytes(wt, &["ls-files", "-z", "--stage"])?.split(|&b| b == 0) {
        let entry = String::from_utf8_lossy(entry);
        if let Some((meta, path)) = entry.split_once('\t')
            && meta.starts_with("160000 ")
        {
            let dir = wt.join(path);
            match std::fs::symlink_metadata(&dir) {
                Ok(m) if m.is_dir() => std::fs::remove_dir_all(&dir)?,
                Ok(_) => std::fs::remove_file(&dir)?,
                Err(_) => {}
            }
            std::fs::create_dir_all(&dir)?;
        }
    }
    git(wt, &["checkout", "-q", "--", "."])?;
    // -ff: also untracked nested repos. Ignored ones stay (no -x).
    git(wt, &["clean", "-ffdq"])?;
    Ok(true)
}

/// Copy-on-write copy of `src` (a file, a symlink or a whole directory) to `dst`, which must not
/// exist, keeping mtimes, modes and symlinks. Fails where the filesystem cannot clone.
#[cfg(target_os = "linux")]
fn cow_copy(src: &Path, dst: &Path) -> Result<()> {
    let out = Command::new("cp").arg("-a").arg("--reflink=always").arg("--").arg(src).arg(dst).output()?;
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
    let (s, d) = (CString::new(src.as_os_str().as_bytes())?, CString::new(dst.as_os_str().as_bytes())?);
    // SAFETY: both are NUL-terminated strings that outlive the call. A directory is cloned whole.
    if unsafe { clonefile(s.as_ptr(), d.as_ptr(), CLONE_NOFOLLOW) } != 0 {
        bail!("clonefile {}: {}", src.display(), std::io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(target_os = "linux", target_os = "macos")))]
fn cow_copy(_: &Path, _: &Path) -> Result<()> {
    bail!("not supported on this system")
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

/// `git diff` flags for a patch that `git apply` takes back whatever the user's config says
/// (`diff.noprefix` would make apply's -p1 strip a real directory; external diffs and textconv
/// would produce text that is not the file).
const PATCH_FLAGS: &[&str] = &["--binary", "--color=never", "--no-ext-diff", "--no-textconv", "--src-prefix=a/", "--dst-prefix=b/"];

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
fn git_run(repo: &Path, args: &[&str], index: Option<&Path>, input: Option<&[u8]>) -> Result<(bool, Vec<u8>, String)> {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(repo).args(args);
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    let stdin = if input.is_some() { Stdio::piped() } else { Stdio::null() };
    let mut child = cmd.stdin(stdin).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn()?;
    // If git quits early its own error says why; a broken pipe here would only hide that.
    let wrote = match input {
        Some(input) => child.stdin.take().context("git stdin")?.write_all(input),
        None => Ok(()),
    };
    let out = child.wait_with_output()?;
    let msg = format!("{}{}", String::from_utf8_lossy(&out.stdout), String::from_utf8_lossy(&out.stderr));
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
    let index = PathBuf::from(git(repo, &["rev-parse", "--path-format=absolute", "--git-path", "index"])?);
    static SEQ: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
    let seq = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = TempIndex(index.with_file_name(format!("zag-merge-index-{}-{seq}", std::process::id())));
    let _ = std::fs::remove_file(&tmp.0);
    if index.exists() {
        // Starting from the real index keeps its stat cache, so `add --all` only hashes changed files.
        std::fs::copy(&index, &tmp.0).context("copying the index for a trial merge")?;
    }
    let t = Some(tmp.0.as_path());
    let step = |args: &[&str], input: Option<&[u8]>| -> Result<std::result::Result<String, String>> {
        let (ok, out, msg) = git_run(repo, args, t, input)?;
        Ok(if ok { Ok(String::from_utf8_lossy(&out).trim().to_string()) } else { Err(msg) })
    };
    if let Err(m) = step(&["add", "--all", "--", ":/"], None)? {
        bail!("snapshotting the working tree failed: {m}");
    }
    let before = match step(&["write-tree"], None)? {
        Ok(t) => t,
        Err(m) => bail!("snapshotting the working tree failed: {m}"),
    };
    if let Err(m) = step(&["apply", "--cached", "--3way", "--whitespace=nowarn"], Some(patch))? {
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
        bail!("merge of {name} into {} had conflicts or failed; nothing was applied:\n{msg}", repo.display());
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
            let base = if stash.is_empty() { self.git(&["rev-parse", "HEAD"]) } else { stash };
            let wt = self.0.with_extension("wt");
            let _ = std::fs::remove_dir_all(&wt);
            self.git(&["worktree", "add", "-q", "--detach", &wt.display().to_string(), &base]);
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
            (self.git(&["status", "--porcelain=v2", "--untracked-files=all"]), self.git(&["ls-files", "-s"]), files)
        }
    }
    fn lines(f: impl Fn(usize) -> Option<&'static str>) -> String {
        (0..10).map(|i| format!("{}\n", f(i).map(String::from).unwrap_or(format!("line {i}")))).collect()
    }

    #[test]
    fn unstaged_change_same_file_other_hunk() {
        let r = Repo::new("a");
        r.write("a.txt", &lines(|i| (i == 1).then_some("user")));
        let index_before = r.git(&["ls-files", "-s"]);
        // Base includes the user's edit (as when a worker is started with `--base $(git stash create)`),
        // so here the checkout equals the base; the 3-way case is `three_way_when_checkout_moved_on`.
        let p = r.patch(|w| w.write("a.txt", &lines(|i| match i { 1 => Some("user"), 8 => Some("worker"), _ => None })));
        apply_to_checkout(&r.0, &p).unwrap().unwrap();
        assert_eq!(r.read("a.txt").unwrap(), lines(|i| match i { 1 => Some("user"), 8 => Some("worker"), _ => None }));
        assert_eq!(r.git(&["ls-files", "-s"]), index_before);
    }

    #[test]
    fn three_way_when_checkout_moved_on() {
        let r = Repo::new("b");
        let p = r.patch(|w| w.write("a.txt", &lines(|i| (i == 8).then_some("worker"))));
        // The user edits after the worker branched off.
        r.write("a.txt", &lines(|i| (i == 1).then_some("user")));
        apply_to_checkout(&r.0, &p).unwrap().unwrap();
        assert_eq!(r.read("a.txt").unwrap(), lines(|i| match i { 1 => Some("user"), 8 => Some("worker"), _ => None }));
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
            w.write("a.txt", &lines(|i| match i { 1 => Some("staged"), 8 => Some("worker"), _ => None }));
            w.write("b.txt", "unstaged bee\nworker bee\n");
        });
        apply_to_checkout(&r.0, &p).unwrap().unwrap();
        assert_eq!(r.git(&["ls-files", "-s"]), index_before);
        assert_eq!(r.read("a.txt").unwrap(), lines(|i| match i { 1 => Some("staged"), 8 => Some("worker"), _ => None }));
        assert_eq!(r.read("b.txt").unwrap(), "unstaged bee\nworker bee\n");
        // The staged version is still what's staged.
        assert_eq!(r.git(&["show", ":a.txt"]) + "\n", lines(|i| (i == 1).then_some("staged")));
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
        assert_eq!(std::fs::read(r.0.join("img.bin")).unwrap(), [9u8, 0, 8, 255, 0]);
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

    /// A repo with a committed .gitignore (target/), then a checkout that has moved on from it:
    /// a.txt changed, img.bin deleted, c.txt untracked, target/x ignored, b.txt untouched but old,
    /// an untracked nested repo (nested/) and an ignored one (target/repo/). The base also has a
    /// submodule, checked out in sub/.
    /// Returns the repo, its base commit and a `--no-checkout` worktree of it (removed on drop).
    fn clone_setup(tag: &str) -> (Repo, String, Repo) {
        let r = Repo::new(tag);
        r.write(".gitignore", "target/\n");
        let sub = Repo::new(&format!("{tag}-sub"));
        r.git(&["-c", "protocol.file.allow=always", "submodule", "add", "-q", &sub.0.display().to_string(), "sub"]);
        drop(sub);
        r.git(&["add", ".gitignore"]);
        r.git(&["commit", "-qm", "ignore, sub"]);
        let base = r.git(&["rev-parse", "HEAD"]);
        r.write("a.txt", "user's edit\n");
        std::fs::remove_file(r.0.join("img.bin")).unwrap();
        r.write("c.txt", "untracked\n");
        std::fs::create_dir(r.0.join("target")).unwrap();
        r.write("target/x", "cache\n");
        for d in ["nested", "target/repo"] {
            std::fs::create_dir(r.0.join(d)).unwrap();
            git(&r.0.join(d), &["init", "-q"]).unwrap();
            r.write(&format!("{d}/f"), "nested\n");
        }
        for f in ["b.txt", "target/x"] {
            let old = std::time::UNIX_EPOCH + std::time::Duration::from_secs(1_000_000_000);
            std::fs::File::options().write(true).open(r.0.join(f)).unwrap().set_modified(old).unwrap();
        }
        let wt = r.0.with_extension("cow");
        let _ = std::fs::remove_dir_all(&wt);
        r.git(&["worktree", "add", "-q", "--no-checkout", "-b", "zag/t", &wt.display().to_string(), &base]);
        (r, base, Repo(wt))
    }

    fn mtime(p: &Path) -> std::time::SystemTime {
        std::fs::metadata(p).unwrap().modified().unwrap()
    }

    /// `w`'s files are exactly the base commit's, whatever else is (or is not) there.
    fn assert_base(w: &Repo, base: &str) {
        assert_eq!(w.git(&["rev-parse", "HEAD"]), base);
        assert_eq!(w.read("a.txt").unwrap(), lines(|_| None));
        assert_eq!(w.read("b.txt").unwrap(), "bee\n");
        assert_eq!(std::fs::read(w.0.join("img.bin")).unwrap(), [0u8, 1, 2, 255, 0, 7]);
        assert_eq!(w.read(".gitignore").unwrap(), "target/\n");
        assert!(w.read("c.txt").is_none());
        assert!(!w.0.join("nested").exists());
        assert_eq!(std::fs::read_dir(w.0.join("sub")).unwrap().count(), 0);
        assert_eq!(w.git(&["status", "--porcelain", "--untracked-files=all"]), "");
    }

    #[test]
    fn clone_checkout_keeps_ignored_files_and_mtimes() {
        let (r, base, w) = clone_setup("g");
        let before = (r.git(&["status", "--porcelain=v2", "--untracked-files=all", "--ignored"]), r.git(&["ls-files", "-s"]));
        let main_mtimes = (mtime(&r.0.join("b.txt")), mtime(&r.0.join("target/x")));
        // Plain `cp -a`: tmpfs cannot reflink, and what is under test is everything around the copy.
        let cp = |src: &Path, dst: &Path| -> Result<()> {
            let ok = Command::new("cp").arg("-a").arg(src).arg(dst).status()?.success();
            if !ok {
                bail!("cp failed");
            }
            Ok(())
        };
        assert!(clone_checkout(&r.0, &w.0, cp).unwrap());
        assert_base(&w, &base);
        assert_eq!(w.read("target/x").unwrap(), "cache\n");
        assert_eq!(w.read("target/repo/f").unwrap(), "nested\n");
        // The checkout's submodule is untouched.
        assert_eq!(r.read("sub/b.txt").unwrap(), "bee\n");
        assert!(r.read("nested/f").is_some());
        assert_eq!((mtime(&w.0.join("b.txt")), mtime(&w.0.join("target/x"))), main_mtimes);
        // The worktree still has its own .git file, and the checkout is as it was.
        assert!(std::fs::read_to_string(w.0.join(".git")).unwrap().starts_with("gitdir:"));
        assert_eq!(r.git(&["status", "--porcelain=v2", "--untracked-files=all", "--ignored"]), before.0);
        assert_eq!(r.git(&["ls-files", "-s"]), before.1);
        assert_eq!(r.read("a.txt").unwrap(), "user's edit\n");
        assert_eq!(r.read("c.txt").unwrap(), "untracked\n");
        assert_eq!(r.read("target/x").unwrap(), "cache\n");
        assert!(r.read("img.bin").is_none());
        r.git(&["worktree", "remove", "--force", &w.0.display().to_string()]);
    }

    #[test]
    fn clone_checkout_falls_back_to_plain_checkout() {
        let (r, base, w) = clone_setup("h");
        // Fails part-way, after copying something.
        let copy = |src: &Path, dst: &Path| -> Result<()> {
            if src.ends_with("target") {
                std::fs::create_dir(dst)?;
                std::fs::write(dst.join("x"), "half\n")?;
                bail!("no reflink here");
            }
            Ok(())
        };
        assert!(!clone_checkout(&r.0, &w.0, copy).unwrap());
        assert_base(&w, &base);
        assert!(!w.0.join("target").exists());
        r.git(&["worktree", "remove", "--force", &w.0.display().to_string()]);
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
        let argv = agy_worker_args(&p, "/repo.wt/w1", "/repo/.git", "/state/prompts/terminal_2", Some("fix bug"));
        assert_eq!(argv[0], "--settings");
        let settings: serde_json::Value = serde_json::from_str(&argv[1]).unwrap();
        assert_eq!(
            settings,
            serde_json::json!({ "trustedWorkspaces": ["/repo.wt/w1", "/repo/.git", "/state/prompts/terminal_2"] })
        );
        assert_eq!(
            &argv[2..],
            &[
                "--add-dir", "/state/prompts/terminal_2",
                "--add-dir", "/repo/.git",
                "--mode", "auto",
                "--model", "gemini-4-neon",
                "--effort", "high",
                "--extra", "val",
                "-i", "fix bug",
            ]
        );

        let minimal = Profile { name: "agy".into(), agent: "agy".into(), ..Default::default() };
        let argv = agy_worker_args(&minimal, "/wt", "/repo/.git", "/prompts/t", None);
        assert_eq!(&argv[2..], &["--add-dir", "/prompts/t", "--add-dir", "/repo/.git", "--mode", "auto"]);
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
        let argv = agy_boss_args(&p, "/repo", "/state/prompts/terminal_1", "/home/u/.cargo/bin/zag");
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
                "--add-dir", "/state/prompts/terminal_1",
                "--model", "gemini-4-neon",
                "--effort", "high",
                "--verbose",
            ]
        );
        assert!(!argv.iter().any(|a| a == "-i" || a == "--mode"));

        // Fallback when zag_bin is literally "zag": no duplicate allow rule.
        let minimal = Profile { name: "agy".into(), agent: "agy".into(), ..Default::default() };
        let argv = agy_boss_args(&minimal, "/repo", "/prompts/t", "zag");
        let settings: serde_json::Value = serde_json::from_str(&argv[1]).unwrap();
        assert_eq!(settings["permissions"]["allow"], serde_json::json!(["command(zag)"]));
        assert_eq!(&argv[2..], &["--add-dir", "/prompts/t"]);
    }

    #[test]
    fn git_common_dir_in_linked_worktree() {
        let r = Repo::new("gcommon");
        let wt = r.0.with_extension("wt");
        let _ = std::fs::remove_dir_all(&wt);
        r.git(&["worktree", "add", "-q", "--detach", &wt.display().to_string(), "HEAD"]);
        let common = git_common_dir(&wt).unwrap();
        assert_eq!(PathBuf::from(&common), r.0.join(".git").canonicalize().unwrap());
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
        sh(dir, &["worktree", "add", "-q", "--detach", &wt.display().to_string(), "HEAD"]);
        edit(&wt);
        let base = sh(dir, &["rev-parse", "HEAD"]);
        let p = worker_patch(&wt, &base).unwrap();
        sh(dir, &["worktree", "remove", "--force", &wt.display().to_string()]);
        p
    }
    fn leftovers(dir: &Path) -> Vec<String> {
        let gd = PathBuf::from(sh(dir, &["rev-parse", "--path-format=absolute", "--git-dir"]));
        std::fs::read_dir(gd).unwrap().filter_map(|e| {
            let n = e.unwrap().file_name().to_string_lossy().to_string();
            n.starts_with("zag-merge-index").then_some(n)
        }).collect()
    }

    #[test]
    fn subdir_rename_and_cleanup() {
        let dir = repo("ren");
        let p = patch(&dir, |w| {
            std::fs::rename(w.join("sub/deep/x.txt"), w.join("sub/moved.txt")).unwrap();
            std::fs::write(w.join("sub/deep/new.txt"), "n\n").unwrap();
        });
        assert!(String::from_utf8_lossy(&p).contains("rename from"), "{}", String::from_utf8_lossy(&p));
        // User edits the renamed file meanwhile, unstaged.
        let body: String = (0..10).map(|i| if i == 2 { "user\n".into() } else { format!("line {i}\n") }).collect();
        std::fs::write(dir.join("sub/deep/x.txt"), &body).unwrap();
        let idx = sh(&dir, &["ls-files", "-s"]);
        apply_to_checkout(&dir, &p).unwrap().unwrap();
        assert!(!dir.join("sub/deep/x.txt").exists());
        assert_eq!(std::fs::read_to_string(dir.join("sub/moved.txt")).unwrap(), body);
        assert_eq!(std::fs::read_to_string(dir.join("sub/deep/new.txt")).unwrap(), "n\n");
        assert_eq!(sh(&dir, &["ls-files", "-s"]), idx);
        assert!(leftovers(&dir).is_empty());
        // Conflict path cleans up too.
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn diff_noprefix_config() {
        let dir = repo("nopfx");
        sh(&dir, &["config", "diff.noprefix", "true"]);
        let p = patch(&dir, |w| std::fs::write(w.join("sub/deep/added.txt"), "a\n").unwrap());
        let r = apply_to_checkout(&dir, &p).unwrap();
        let ok = dir.join("sub/deep/added.txt").exists();
        let wrong = dir.join("deep/added.txt").exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(r.is_ok() && ok && !wrong, "result {r:?}, right place {ok}, wrong place {wrong}");
    }

    #[test]
    fn checkout_is_linked_worktree() {
        let dir = repo("lwt");
        let main = dir.with_extension("main");
        let _ = std::fs::remove_dir_all(&main);
        sh(&dir, &["worktree", "add", "-q", "-b", "m", &main.display().to_string()]);
        std::fs::write(main.join("sub/y.txt"), "why\nuser\n").unwrap();
        sh(&main, &["add", "sub/y.txt"]);
        let idx = sh(&main, &["ls-files", "-s"]);
        let p = patch(&main, |w| std::fs::write(w.join("sub/deep/x.txt"), "worker\n").unwrap());
        apply_to_checkout(&main, &p).unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(main.join("sub/deep/x.txt")).unwrap(), "worker\n");
        assert_eq!(sh(&main, &["ls-files", "-s"]), idx);
        assert!(leftovers(&main).is_empty());
        sh(&dir, &["worktree", "remove", "--force", &main.display().to_string()]);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn already_applied_is_ok_and_conflict_cleans_up() {
        let dir = repo("again");
        let p = patch(&dir, |w| std::fs::write(w.join("sub/y.txt"), "worker\n").unwrap());
        apply_to_checkout(&dir, &p).unwrap().unwrap();
        apply_to_checkout(&dir, &p).unwrap().unwrap();
        assert_eq!(std::fs::read_to_string(dir.join("sub/y.txt")).unwrap(), "worker\n");
        std::fs::write(dir.join("sub/y.txt"), "user\n").unwrap();
        assert!(apply_to_checkout(&dir, &p).unwrap().is_err());
        assert!(leftovers(&dir).is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
