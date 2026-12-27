//! Git subprocesses and private copies of the index used for snapshots.

use anyhow::{Context, Result, bail};
use std::fs::{self, File};
use std::io::{self, Write};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};

// Git hooks and parent agents can export locations belonging to another worktree.
pub(super) fn clear_repo_env(cmd: &mut Command) {
    for key in [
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
}

pub(super) fn git(dir: &Path, args: &[&str]) -> Result<String> {
    Ok(String::from_utf8_lossy(&git_bytes(dir, args)?)
        .trim_end()
        .to_string())
}

pub(super) fn git_bytes(dir: &Path, args: &[&str]) -> Result<Vec<u8>> {
    run(dir, args, None, None)
}

fn output(dir: &Path, args: &[&str], index: Option<&Path>, input: Option<&[u8]>) -> Result<Output> {
    let mut cmd = Command::new("git");
    clear_repo_env(&mut cmd);
    cmd.arg("--no-optional-locks").arg("-C").arg(dir).args(args);
    if let Some(index) = index {
        cmd.env("GIT_INDEX_FILE", index);
    }
    let Some(input) = input else {
        return Ok(cmd.output()?);
    };
    let mut child = cmd
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdin = child.stdin.take().context("git stdin")?;
    // Git can fill its output pipes while still consuming paths or a large patch.
    std::thread::scope(|scope| {
        let writer = scope.spawn(move || stdin.write_all(input));
        let out = child.wait_with_output()?;
        let written = writer.join().expect("git stdin writer panicked");
        // If Git quit early, preserve its diagnostic instead of a broken pipe.
        if out.status.success()
            || (args.first() == Some(&"check-ignore") && out.status.code() == Some(1))
        {
            written.with_context(|| format!("feeding git {}", args.join(" ")))?;
        }
        Ok(out)
    })
}

fn checked(out: Output, args: &[&str]) -> Result<Vec<u8>> {
    if !out.status.success() {
        let msg = format!(
            "{}{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
        bail!("git {} failed: {}", args.join(" "), msg.trim());
    }
    Ok(out.stdout)
}

fn run(dir: &Path, args: &[&str], index: Option<&Path>, input: Option<&[u8]>) -> Result<Vec<u8>> {
    checked(output(dir, args, index, input)?, args)
}

pub(super) fn check_ignore(wt: &Path, input: &[u8]) -> Result<Vec<u8>> {
    let args = &["check-ignore", "-z", "--stdin"];
    let out = output(wt, args, None, Some(input))?;
    if out.status.code() == Some(1) {
        return Ok(Vec::new()); // No paths were ignored.
    }
    checked(out, args)
}

// A private directory also covers index.lock and the case of an absent index.
struct TempIndex<'a> {
    repo: &'a Path,
    dir: PathBuf,
}

impl Drop for TempIndex<'_> {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.dir);
    }
}

impl<'a> TempIndex<'a> {
    fn new(repo: &'a Path, purpose: &str) -> Result<Self> {
        let index = PathBuf::from(git(
            repo,
            &["rev-parse", "--path-format=absolute", "--git-path", "index"],
        )?);
        let template = index.with_file_name(format!("zag-{purpose}-index-XXXXXX"));
        let tmp = Self {
            repo,
            dir: nix::unistd::mkdtemp(&template)?,
        };
        // Read the bytes and timestamp from the same open file, even if Git replaces it.
        let mut original = match File::open(&index) {
            Ok(f) => f,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(tmp),
            Err(e) => return Err(e).context("opening the Git index"),
        };
        let mut copy = File::create(tmp.dir.join("index"))?;
        io::copy(&mut original, &mut copy).context("copying the Git index")?;
        // Git rechecks entries as new as the index ("racy Git"). A fresh timestamp
        // could make a same-size, same-mtime edit disappear from the snapshot.
        copy.set_modified(original.metadata()?.modified()?)?;
        Ok(tmp)
    }

    fn run(&self, args: &[&str], input: Option<&[u8]>) -> Result<Vec<u8>> {
        run(self.repo, args, Some(&self.dir.join("index")), input)
    }

    // A worker can mark edited files assume-unchanged or skip-worktree.
    // Unmask them only in the copy, leaving absent sparse paths alone.
    fn include_hidden_edits(&self) -> Result<()> {
        let listed = self.run(&["ls-files", "-v", "-z"], None)?;
        let mut assumed = Vec::new();
        let mut skipped = Vec::new();
        for entry in listed.split(|&b| b == 0).filter(|e| e.len() > 2) {
            let path = &entry[2..];
            if entry[0].is_ascii_lowercase() {
                assumed.extend_from_slice(path);
                assumed.push(0);
            }
            if matches!(entry[0], b's' | b'S') {
                let file = self.repo.join(std::ffi::OsStr::from_bytes(path));
                if !matches!(fs::symlink_metadata(file), Err(e) if e.kind() == io::ErrorKind::NotFound)
                {
                    skipped.extend_from_slice(path);
                    skipped.push(0);
                }
            }
        }
        for (flag, paths) in [
            ("--no-assume-unchanged", assumed),
            ("--no-skip-worktree", skipped),
        ] {
            if !paths.is_empty() {
                self.run(&["update-index", flag, "-z", "--stdin"], Some(&paths))?;
            }
        }
        Ok(())
    }

    fn tree(&self) -> Result<String> {
        Ok(String::from_utf8(self.run(&["write-tree"], None)?)?
            .trim()
            .to_owned())
    }
}

pub(super) fn changed_paths(top: &Path, base: &str) -> Result<Vec<u8>> {
    TempIndex::new(top, "seed")?.run(
        &["diff", "-z", "--name-only", "--no-renames", base, "--"],
        None,
    )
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

/// Include untracked files without changing the worker's staging area. Gitlinks
/// can be displayed, but their contents cannot be carried by a superproject patch.
pub(super) fn worker_diff(wt: &Path, base: &str, for_display: bool) -> Result<Vec<u8>> {
    let tmp = TempIndex::new(wt, "review")?;
    tmp.include_hidden_edits()?;
    tmp.run(&["add", "--all", "--intent-to-add"], None)?;
    let paths = [
        "--ignore-submodules=none",
        base,
        "--",
        ".",
        ":(exclude).zag-report.md",
    ];
    if !for_display {
        let mut raw = vec!["diff", "--raw", "-z", "--no-renames"];
        raw.extend_from_slice(&paths);
        let changes = tmp.run(&raw, None)?;
        // Without renames, each raw record is a header and a single path.
        for header in changes.split(|&b| b == 0).step_by(2) {
            if header.strip_prefix(b":").is_some_and(|fields| {
                fields
                    .split(|&b| b == b' ')
                    .take(2)
                    .any(|mode| mode == b"160000")
            }) {
                bail!(
                    "submodule or embedded repository changes cannot be merged by zag; review them separately"
                );
            }
        }
    }
    let mut args = vec!["diff"];
    args.extend_from_slice(PATCH_FLAGS);
    args.extend_from_slice(&paths);
    tmp.run(&args, None)
}

/// 3-way-apply `patch` to the working tree of `repo`, on top of whatever uncommitted (staged or
/// not) changes are there, leaving the real index untouched. Conflicts are detected
/// before writing to the checkout. I/O errors during the final write can be partial.
///
/// `git apply --3way` alone won't do: it works on the index (whose entries are often HEAD's, not
/// the working tree's) and refuses files whose working copy differs from the index. So:
/// 1. a temporary index gets a snapshot W of the working tree (`git add --all`);
/// 2. the patch is 3-way-applied to that index only (`--cached`): conflicts stay in the temp file;
/// 3. the merged result M is written out, and the plain diff W..M is applied to the working tree,
///    which matches W, without touching the real index.
pub(super) fn apply_to_checkout(repo: &Path, patch: &[u8]) -> Result<()> {
    let tmp = TempIndex::new(repo, "merge")?;
    tmp.run(&["add", "--all", "--", ":/"], None)
        .context("snapshotting the working tree")?;
    let before = tmp.tree()?;
    tmp.run(
        &["apply", "--cached", "--3way", "--whitespace=nowarn"],
        Some(patch),
    )?;
    let after = tmp.tree()?;
    if before == after {
        return Ok(());
    }
    let mut args = vec!["diff", "--no-renames"];
    args.extend_from_slice(PATCH_FLAGS);
    args.extend_from_slice(&[&before, &after]);
    let change = tmp.run(&args, None)?;
    // No --index/--cached: only the working tree is written.
    if !change.is_empty() {
        run(repo, &["apply", "--whitespace=nowarn"], None, Some(&change))
            .context("writing the merge failed; check the working tree for partial changes")?;
    }
    Ok(())
}
