#![cfg(unix)]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::{Duration, Instant};

struct TestDir(PathBuf);

impl TestDir {
    fn new() -> Self {
        Self(nix::unistd::mkdtemp("/tmp/zag-pane-env-XXXXXX").unwrap())
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn executable(path: &Path, script: &str) {
    fs::write(path, script).unwrap();
    fs::set_permissions(path, fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn up_passes_only_selected_exports_and_keeps_them_out_of_args() {
    run_pane(None);
    run_pane(Some(
        "pass_env = ['PATH','EDITOR','VISUAL','CUSTOM','TERM','ZELLIJ_PANE_ID','GIT_INDEX_FILE','CODEX_THREAD_ID']",
    ));
}

fn run_pane(config: Option<&str>) {
    let tmp = TestDir::new();
    let dir = tmp.0.canonicalize().unwrap();
    let repo = dir.join("repo");
    assert!(
        Command::new("git")
            .args(["init", "-q"])
            .arg(&repo)
            .env_clear()
            .env("HOME", &dir)
            .status()
            .unwrap()
            .success()
    );

    if let Some(config) = config {
        fs::create_dir(repo.join(".zag")).unwrap();
        fs::write(repo.join(".zag/config.toml"), config).unwrap();
    }

    // Start the pane asynchronously in a different environment, as the zellij server does.
    executable(
        &dir.join("zellij"),
        r#"#!/bin/sh
set -eu
case "$3 $4" in
    "action list-panes") echo '[]' ;;
    "action new-tab")
        while [ "$1" != -- ]; do
            if [ "$1" = --cwd ]; then cd "$2"; fi
            shift
        done
        shift
        printf '%s\n' "$@" > "$HOME/args"
        env -i PATH=/missing ZELLIJ_PANE_ID=42 ZELLIJ_SESSION_NAME=new TERM=pane XDG_CACHE_HOME=/pane-cache \
            SERVER_ONLY=stale LC_DEMO=stale ZELLIJ_DEMO=stale CODEX_CI=1 CODEX_SESSION_ID=stale LANG=C "$@" </dev/null >"$HOME/log" 2>&1 &
        echo 7 ;;
    "pipe --plugin") echo granted=true ;;
    *) exit 1 ;;
esac
"#,
    );
    executable(
        &dir.join("agy"),
        r#"#!/bin/sh
set -eu
[ "$XDG_CACHE_HOME" = /pane-cache ]
for key in SERVER_ONLY LC_DEMO ZELLIJ_DEMO XDG_STATE_HOME XDG_DATA_HOME GIT_INDEX_FILE CLAUDECODE CODEX_CI CODEX_SESSION_ID CODEX_THREAD_ID NO_COLOR UNLISTED_TOKEN; do
    if printenv "$key" >/dev/null; then echo "unexpected variable $key"; exit 1; fi
done
printf '%s\0' "$EDITOR" "$VISUAL" "${CUSTOM-unset}" "$ZELLIJ_PANE_ID" "$ZELLIJ_SESSION_NAME" \
    "$TERM" "$PWD" "$LANG" "$CODEX_HOME" > "$HOME/result.tmp"
mv "$HOME/result.tmp" "$HOME/result"
"#,
    );

    let custom = "demo-secret=a b\nline2";
    let status = Command::new(env!("CARGO_BIN_EXE_zag"))
        .args(["up", "--agent", "agy"])
        .current_dir(&repo)
        .env_clear()
        .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
        .env("HOME", &dir)
        .env("ZELLIJ_SESSION_NAME", "old")
        .env("ZELLIJ_PANE_ID", "1")
        .env("TERM", "caller")
        .env("GIT_INDEX_FILE", dir.join("caller-index"))
        .env("CLAUDECODE", "1")
        .env("CODEX_HOME", "relative-codex")
        .env("XDG_STATE_HOME", "")
        .env("XDG_DATA_HOME", "bad")
        .env("CODEX_THREAD_ID", "parent")
        .env("NO_COLOR", "1")
        .env("UNLISTED_TOKEN", "demo-secret")
        .env("EDITOR", "vim -f")
        .env("VISUAL", "nvim")
        .env("CUSTOM", custom)
        .status()
        .unwrap();
    assert!(status.success());
    let result = dir.join("result");
    let deadline = Instant::now() + Duration::from_secs(5);
    while !result.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(20));
    }
    assert!(
        result.exists(),
        "pane log: {:?}",
        fs::read_to_string(dir.join("log"))
    );
    assert!(
        !fs::read_to_string(dir.join("args"))
            .unwrap()
            .contains("demo-secret")
    );
    assert_eq!(
        fs::read_to_string(result)
            .unwrap()
            .split_terminator('\0')
            .collect::<Vec<_>>(),
        [
            "vim -f",
            "nvim",
            if config.is_some() { custom } else { "unset" },
            "42",
            "new",
            "pane",
            repo.to_str().unwrap(),
            "C",
            repo.join("relative-codex").to_str().unwrap()
        ]
    );
}

#[test]
fn worker_launch_failure_allows_retry_with_the_same_name() {
    let tmp = TestDir::new();
    let dir = tmp.0.canonicalize().unwrap();
    let repo = dir.join("repo");
    fs::create_dir(&repo).unwrap();
    let command = |program: &str| {
        let mut cmd = Command::new(program);
        cmd.current_dir(&repo)
            .env_clear()
            .env("HOME", &dir)
            .env("PATH", format!("{}:/usr/bin:/bin", dir.display()))
            .env("ZELLIJ_PANE_ID", "5")
            .env("ZELLIJ_SESSION_NAME", "demo");
        cmd
    };
    assert!(
        command("git")
            .args(["init", "-q"])
            .status()
            .unwrap()
            .success()
    );
    assert!(
        command("git")
            .args([
                "-c",
                "user.name=Test",
                "-c",
                "user.email=test@example.invalid",
                "commit",
                "--allow-empty",
                "-qm",
                "base",
            ])
            .status()
            .unwrap()
            .success()
    );
    executable(
        &dir.join("zellij"),
        r#"#!/bin/sh
case "$3 $4" in
  "action list-panes") echo '[]' ;;
  "action new-tab") echo "simulated failure" >&2; exit 1 ;;
  *) exit 2 ;;
esac
"#,
    );
    for _ in 0..2 {
        let result = command(env!("CARGO_BIN_EXE_zag"))
            .args(["new", "retry", "-p", "agy", "test"])
            .output()
            .unwrap();
        let error = String::from_utf8_lossy(&result.stderr);
        assert!(
            !result.status.success() && error.contains("simulated failure"),
            "{error}"
        );
        assert!(!dir.join("repo.wt/retry").exists());
        assert!(
            !command("git")
                .args(["show-ref", "--verify", "--quiet", "refs/heads/zag/retry"])
                .status()
                .unwrap()
                .success()
        );
    }
}
