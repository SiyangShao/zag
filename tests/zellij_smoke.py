"""Opt-in end-to-end check with the installed Zellij and a disposable fake agent."""

import fcntl
import json
import os
import pty
import shutil
import struct
import subprocess
import tempfile
import termios
import threading
import time
from pathlib import Path

ZAG = Path(__file__).resolve().parents[1] / "target/debug/zag"
ZELLIJ = Path(shutil.which("zellij") or "zellij").resolve(strict=True)


def wait_for(description, predicate):
    deadline = time.monotonic() + 20
    while time.monotonic() < deadline:
        if result := predicate():
            return result
        time.sleep(0.1)
    raise RuntimeError(f"Timed out waiting for {description}")


def check(home):
    name = home.name
    repo = home / "repo"
    repo.mkdir()
    # The permission cache, session index and sockets must all be private.
    env = {
        "HOME": str(home),
        "PATH": f"{home}:{ZELLIJ.parent}:/usr/bin:/bin",
        "SHELL": "/bin/sh",
        "LANG": "C.UTF-8",
        "TERM": "xterm-256color",
        "XDG_RUNTIME_DIR": home,
        "ZELLIJ_SOCKET_DIR": home / "sock",
        "ZELLIJ_CONFIG_DIR": home / "config",
        "XDG_DATA_HOME": home / "data",
        "XDG_STATE_HOME": home / "state",
        "XDG_CACHE_HOME": home / "cache",
    }

    def run(*args, required=True):
        caller = env.copy()
        if args[0] == ZAG:
            caller.update(ZELLIJ_SESSION_NAME=name, ZELLIJ_PANE_ID="0")
        result = subprocess.run(
            args,
            check=False,
            cwd=repo,
            env=caller,
            stdin=subprocess.DEVNULL,
            capture_output=True,
            text=True,
            timeout=25,
        )
        if required and result.returncode:
            raise RuntimeError(f"{args}: {result.stderr}")
        return result

    def panes():
        result = run(
            ZELLIJ,
            "-s",
            name,
            "action",
            "list-panes",
            "--json",
            "--all",
            required=False,
        )
        return (
            json.loads(result.stdout)
            if result.returncode == 0 and result.stdout
            else []
        )

    print(run(ZELLIJ, "--version").stdout.strip(), flush=True)
    run("git", "init", "-q")
    run(
        "git",
        "-c",
        "user.name=Test",
        "-c",
        "user.email=test@example.invalid",
        "commit",
        "--allow-empty",
        "-qm",
        "base",
    )
    agent = home / "agy"
    agent.write_text(r"""#!/bin/sh
trap 'sleep 0.15; echo late > late; exit 0' HUP
printf '\033[?2004h\033]7501;state=idle:app=smoke\007'
while IFS= read -r line; do
    printf '%s\n' "$line" >> "$HOME/received"
done
while :; do sleep 0.1; done
""")
    agent.chmod(0o700)

    master, slave = pty.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 48, 180, 0, 0))
    client = subprocess.Popen(
        [ZELLIJ, "-s", name],
        cwd=repo,
        env=env,
        stdin=slave,
        stdout=slave,
        stderr=slave,
        start_new_session=True,
    )
    os.close(slave)
    prompt = threading.Event()

    def read_screen():
        tail = b""
        try:
            while chunk := os.read(master, 65536):
                tail = (tail + chunk)[-131072:]
                if b"asks permission" in tail.lower():
                    prompt.set()
        except OSError:
            pass  # PTY closed

    threading.Thread(target=read_screen, daemon=True).start()
    try:
        wait_for("session", panes)
        run(ZAG, "new", "smoke", "-p", "agy", "test")
        # Only answer the dedicated test plugin in this new PTY.
        plugin = str(home / "data/zag/zag-plugin.wasm")
        wait_for(
            "focused permission prompt",
            lambda: (
                prompt.is_set()
                and any(
                    p["is_plugin"]
                    and p["is_floating"]
                    and p["is_focused"]
                    and p.get("plugin_url") == f"file:{plugin}"
                    for p in panes()
                )
            ),
        )
        os.write(master, b"y")
        wait_for(
            "agent status", lambda: "idle" in run(ZAG, "ls", required=False).stdout
        )
        assert any(not p["is_plugin"] and p["title"] == "smoke" for p in panes())
        # Drop the shared instance. The next ls has to sync a cold plugin
        # while Zellij asynchronously restores its cached grant.
        slot = next(p for p in panes() if p.get("plugin_url") == f"file:{plugin}")
        run(
            ZELLIJ,
            "-s",
            name,
            "action",
            "close-pane",
            "--pane-id",
            f"plugin_{slot['id']}",
        )
        wait_for(
            "plugin to unload",
            lambda: (
                (current := panes())
                and all(p.get("plugin_url") != f"file:{plugin}" for p in current)
            ),
        )
        assert "smoke" in run(ZAG, "ls").stdout
        run(ZAG, "send", "--to", "smoke", "hello-worker")
        received = home / "received"
        wait_for(
            "message and Enter",
            lambda: received.exists() and "hello-worker" in received.read_text(),
        )
        result = run(ZAG, "rm", "smoke", required=False)
        assert result.returncode and "unmerged changes" in result.stderr, result
        assert received.read_text().count("hello-worker") == 1
        run(ZAG, "merge", "smoke")
        assert (repo / "late").read_text() == "late\n"
        run(ZAG, "rm", "smoke")
        assert not (home / "repo.wt/smoke").exists()
        print(
            "Passed first-run permission, OSC status, delivery, late write, merge and removal"
        )
    finally:
        run(ZELLIJ, "kill-session", name, required=False)
        try:
            client.wait(3)
        except subprocess.TimeoutExpired:
            client.terminate()
            client.wait()
        os.close(master)


if __name__ == "__main__":
    with tempfile.TemporaryDirectory(prefix="zag-test-", dir="/tmp") as temp:
        check(Path(temp).resolve())
