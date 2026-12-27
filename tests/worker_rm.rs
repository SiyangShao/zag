#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::process::{Command, Output};

struct Fixture {
    home: PathBuf,
    repo: PathBuf,
    worker: PathBuf,
    record: PathBuf,
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.home);
    }
}

impl Fixture {
    fn new() -> Self {
        let home = nix::unistd::mkdtemp("/tmp/zag-rm-XXXXXX")
            .unwrap()
            .canonicalize()
            .unwrap();
        let f = Self {
            repo: home.join("repo"),
            worker: home.join("repo.wt/unit"),
            record: home.join("zag/demo/panes/terminal_2.json"),
            home,
        };
        fs::create_dir(&f.repo).unwrap();
        f.git(&["init", "-q", "-b", "main"]);
        f.git(&["config", "user.name", "Test"]);
        f.git(&["config", "user.email", "test@example.invalid"]);
        fs::write(f.repo.join("a"), "base").unwrap();
        f.git(&["add", "a"]);
        f.git(&["commit", "-qm", "base"]);
        f.git(&["worktree", "add", "-qb", "zag/unit", "../repo.wt/unit"]);
        let record = serde_json::json!({
            "aliases": ["unit"], "role": "worker", "boss": "terminal_1",
            "worktree": f.worker, "repo": f.repo, "branch": "zag/unit",
            "base": f.git(&["rev-parse", "HEAD"])
        });
        fs::create_dir_all(f.record.parent().unwrap()).unwrap();
        fs::write(&f.record, record.to_string()).unwrap();

        let zellij = f.home.join("zellij");
        fs::write(
            &zellij,
            r#"#!/bin/sh
set -eu
case "$3 $4" in
    "pipe --plugin") ;;
    "action list-panes")
        if [ -n "${CLOSE-}" ] && [ ! -f "$HOME/closed" ]; then
            echo '[{"id":2,"is_plugin":false}]'
        else
            echo '[]'
        fi ;;
    "action close-pane")
        [ "$6" = terminal_2 ]
        : > "$HOME/attempted"
        case "$CLOSE" in
            fail) exit 1 ;;
            write) echo late > "$HOME/repo.wt/unit/late" ;;
        esac
        : > "$HOME/closed" ;;
    *) exit 2 ;;
esac
"#,
        )
        .unwrap();
        fs::set_permissions(zellij, fs::Permissions::from_mode(0o700)).unwrap();
        f
    }

    fn command(&self, program: &str) -> Command {
        let mut cmd = Command::new(program);
        cmd.current_dir(&self.repo)
            .env_clear()
            .env("PATH", format!("{}:/usr/bin:/bin", self.home.display()))
            .env("HOME", &self.home)
            .env("XDG_STATE_HOME", &self.home)
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("ZELLIJ_SESSION_NAME", "demo")
            .env("ZELLIJ_PANE_ID", "1");
        cmd
    }

    fn git(&self, args: &[&str]) -> String {
        let out = self.command("git").args(args).output().unwrap();
        assert!(out.status.success(), "git {args:?}: {out:?}");
        String::from_utf8(out.stdout).unwrap().trim().to_owned()
    }

    fn rm(&self) -> Command {
        let mut cmd = self.command(env!("CARGO_BIN_EXE_zag"));
        cmd.args(["rm", "unit"]);
        cmd
    }

    fn refused(&self, out: Output) {
        assert!(!out.status.success(), "{out:?}");
        assert!(self.record.exists(), "{out:?}");
        self.git(&["show-ref", "--verify", "refs/heads/zag/unit"]);
    }
}

#[test]
fn failed_close_keeps_worker() {
    let f = Fixture::new();
    let out = f.rm().env("CLOSE", "fail").output().unwrap();
    assert!(f.home.join("attempted").exists(), "{out:?}");
    f.refused(out);
    assert!(f.worker.join(".git").is_file());
}

#[test]
fn checks_for_changes_after_close() {
    let f = Fixture::new();
    let out = f.rm().env("CLOSE", "write").output().unwrap();
    assert!(f.home.join("closed").exists(), "{out:?}");
    f.refused(out);
    assert_eq!(fs::read_to_string(f.worker.join("late")).unwrap(), "late\n");
}

#[test]
fn missing_worktree_keeps_unmerged_commit() {
    let f = Fixture::new();
    fs::write(f.worker.join("a"), "only on worker").unwrap();
    f.git(&["-C", "../repo.wt/unit", "commit", "-qam", "worker"]);
    fs::rename(&f.worker, f.home.join("moved")).unwrap();
    f.refused(f.rm().output().unwrap());
    assert_eq!(f.git(&["show", "zag/unit:a"]), "only on worker");
}

#[test]
fn stale_registration_keeps_replacement_clone() {
    let f = Fixture::new();
    fs::rename(&f.worker, f.home.join("moved")).unwrap();
    f.git(&["clone", "-q", ".", "../repo.wt/unit"]);
    // Same base and clean diff, but this checkout belongs to someone else.
    fs::write(f.worker.join(".git/info/exclude"), "private\n").unwrap();
    fs::write(f.worker.join("private"), "mine").unwrap();
    f.refused(f.rm().output().unwrap());
    assert_eq!(
        fs::read_to_string(f.worker.join("private")).unwrap(),
        "mine"
    );
}

#[test]
fn locked_worktree_is_not_removed() {
    let f = Fixture::new();
    f.git(&["worktree", "lock", "../repo.wt/unit"]);
    f.refused(f.rm().output().unwrap());
    assert!(f.worker.join(".git").is_file());
}

#[test]
fn clean_removal_leaves_other_missing_worktrees_registered() {
    let f = Fixture::new();
    f.git(&["worktree", "add", "-qb", "other", "../other"]);
    let other = f.home.join("other");
    fs::write(other.join("a"), "staged").unwrap();
    f.git(&["-C", "../other", "add", "a"]);
    fs::rename(&other, f.home.join("moved")).unwrap();
    let out = f.rm().env("CLOSE", "ok").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!f.worker.exists() && !f.record.exists());
    assert!(f.git(&["branch", "--list", "zag/unit"]).is_empty());
    fs::rename(f.home.join("moved"), other).unwrap();
    assert_eq!(f.git(&["-C", "../other", "show", ":a"]), "staged");
}

#[test]
fn caller_git_dir_and_work_tree_cannot_hide_worker_edits() {
    let f = Fixture::new();
    fs::write(f.worker.join("a"), "work").unwrap();
    f.refused(
        f.rm()
            .env("GIT_DIR", f.repo.join(".git"))
            .env("GIT_WORK_TREE", &f.repo)
            .output()
            .unwrap(),
    );
    assert_eq!(fs::read_to_string(f.worker.join("a")).unwrap(), "work");
}

#[test]
fn caller_index_is_untouched_by_rm() {
    let f = Fixture::new();
    let index = f.repo.join(".git/index");
    let before = fs::read(&index).unwrap();
    fs::write(f.worker.join("new"), "work").unwrap();
    f.refused(f.rm().env("GIT_INDEX_FILE", &index).output().unwrap());
    assert!(
        fs::read(index).unwrap() == before,
        "rm modified the caller's index"
    );
}

#[test]
fn index_lock_and_staged_only_content_are_preserved() {
    let f = Fixture::new();
    let dir = f.git(&["-C", "../repo.wt/unit", "rev-parse", "--absolute-git-dir"]);
    let lock = PathBuf::from(dir).join("index.lock");
    fs::write(&lock, "").unwrap();
    f.refused(f.rm().env("CLOSE", "ok").output().unwrap());
    assert!(!f.home.join("attempted").exists());
    fs::remove_file(lock).unwrap();

    fs::write(f.worker.join("a"), "staged only").unwrap();
    f.git(&["-C", "../repo.wt/unit", "add", "a"]);
    fs::write(f.worker.join("a"), "base").unwrap();
    f.refused(f.rm().output().unwrap());
    assert_eq!(
        f.git(&["-C", "../repo.wt/unit", "show", ":a"]),
        "staged only"
    );
}

#[test]
fn detached_worker_cannot_drop_its_original_branch() {
    let f = Fixture::new();
    fs::write(f.worker.join("a"), "only on branch").unwrap();
    f.git(&["-C", "../repo.wt/unit", "commit", "-qam", "worker"]);
    f.git(&[
        "-C",
        "../repo.wt/unit",
        "checkout",
        "-q",
        "--detach",
        "main",
    ]);
    f.refused(f.rm().output().unwrap());
    assert_eq!(f.git(&["show", "zag/unit:a"]), "only on branch");
}

#[test]
fn nested_repo_is_visible_but_cannot_be_marked_merged() {
    let f = Fixture::new();
    f.git(&["clone", "-q", ".", "../repo.wt/unit/nested"]);
    let run = |cmd: &str| {
        f.command(env!("CARGO_BIN_EXE_zag"))
            .args([cmd, "unit"])
            .output()
            .unwrap()
    };
    let diff = run("diff");
    assert!(diff.status.success() && String::from_utf8_lossy(&diff.stdout).contains("nested"));
    f.refused(run("merge"));
    f.refused(f.rm().output().unwrap());
    assert!(!f.repo.join("nested").exists());
    assert!(f.worker.join("nested/.git").exists());
}

#[test]
fn merge_then_remove_checks_the_last_reviewed_patch() {
    let f = Fixture::new();
    let new = f.worker.join("new");
    fs::write(&new, "reviewed").unwrap();
    fs::write(f.worker.join(".zag-report.md"), "done").unwrap();
    let result = f
        .command(env!("CARGO_BIN_EXE_zag"))
        .args(["merge", "unit"])
        .output()
        .unwrap();
    assert!(result.status.success(), "{result:?}");
    assert_eq!(fs::read_to_string(f.repo.join("new")).unwrap(), "reviewed");
    assert!(!f.repo.join(".zag-report.md").exists());
    fs::write(&new, "more work").unwrap();
    f.refused(f.rm().output().unwrap());
    fs::write(&new, "reviewed").unwrap();
    let result = f.rm().output().unwrap();
    assert!(result.status.success(), "{result:?}");
    assert!(!f.worker.exists());
}

#[test]
fn pane_id_reuse_does_not_close_an_unrelated_terminal() {
    let f = Fixture::new();
    let mut record: serde_json::Value =
        serde_json::from_slice(&fs::read(&f.record).unwrap()).unwrap();
    record["launch_socket"] = "/tmp/original/socket".into();
    fs::write(&f.record, record.to_string()).unwrap();
    f.refused(f.rm().env("CLOSE", "ok").output().unwrap());
    assert!(!f.home.join("attempted").exists());
}

#[test]
fn late_write_after_pane_disappears_is_preserved() {
    let f = Fixture::new();
    let mut child = f
        .command("sh")
        .args([
            "-c",
            r#"
        for i in $(seq 1 200); do
            [ ! -f "$HOME/closed" ] || break
            sleep 0.01
        done
        sleep 0.15
        echo late > "$HOME/repo.wt/unit/late"
    "#,
        ])
        .spawn()
        .unwrap();
    let mut record: serde_json::Value =
        serde_json::from_slice(&fs::read(&f.record).unwrap()).unwrap();
    record["pid"] = child.id().into();
    fs::write(&f.record, record.to_string()).unwrap();
    let reaper = std::thread::spawn(move || child.wait().unwrap());
    let out = f.rm().env("CLOSE", "ok").output().unwrap();
    assert!(f.home.join("closed").exists(), "{out:?}");
    assert!(reaper.join().unwrap().success());
    f.refused(out);
    assert!(f.worker.join("late").exists());
}

#[test]
fn force_after_manual_removal_cleans_the_record() {
    let f = Fixture::new();
    f.git(&["worktree", "remove", "../repo.wt/unit"]);
    let out = f.rm().arg("--force").output().unwrap();
    assert!(out.status.success(), "{out:?}");
    assert!(!f.record.exists());
    assert!(f.git(&["branch", "--list", "zag/unit"]).is_empty());
}

#[test]
fn hidden_local_changes_survive_removal() {
    for flag in ["--assume-unchanged", "--skip-worktree"] {
        let f = Fixture::new();
        f.git(&["-C", "../repo.wt/unit", "update-index", flag, "a"]);
        fs::write(f.worker.join("a"), "hidden change").unwrap();
        f.refused(f.rm().output().unwrap());
        assert_eq!(
            fs::read_to_string(f.worker.join("a")).unwrap(),
            "hidden change"
        );
    }
}
