# Checking a Zellij upgrade

Use the Cargo source matching `zellij --version`. In a Cargo installation this is
usually under `~/.cargo/registry/src/*/zellij-{server,client,utils}-<version>`.
Each crate's `.cargo_vcs_info.json` identifies the upstream commit. The references
below use [0.46.2](https://github.com/zellij-org/zellij/tree/58296b53e0e51bf2c33e353fbc31f6f272f27336).
The 0.46.1 crates came from [af1cb356](https://github.com/zellij-org/zellij/tree/af1cb35679f933382fd846325babe1a080508c5c).

## Session and pane identity

- In `zellij-utils/src`, follow `sessions.rs::resolve_session_socket_path` through
  `session_index.rs::default_index_path` to `consts.rs::ZELLIJ_SESSION_INFO_CACHE_DIR`.
  Zellij uses its cache to map the session display name to the socket ID. Preserve
  the server's `XDG_CACHE_HOME` alongside the socket directory when starting a pane.
- In `zellij-server/src`, compare `pty.rs::spawn_terminals_for_layout` with
  `screen.rs::collect_pane_list`. A new tab can contain other terminals.
  `tab/mod.rs` builds `terminal_command` from `invoked_with()`, using the
  space-separated `RunCommand` display in `zellij-utils/src/input/command.rs`.
  Match the unique `_env` socket path in that original command. The running
  command can change on exec.

## Shared plugin

- In `zellij-server/src/plugins/shared.rs`, `start_instance_job` starts the plugin
  before calling `call_slot_added`. In `zellij_exports.rs`, `permission_pane_id`
  selects the current slot or falls back to another pane or the instance ID.
  Request permissions from a CLI pipe with a pane slot, then focus the same pane.
  Even cached grants arrive asynchronously, so only retry operations safe to repeat.
- In `zellij-client/src/cli_client.rs`, check the pipe client with non-TTY stdin.
  A payload can be followed by a separate EOF message, so release both and process
  the payload once. Drain both stdout and stderr while waiting for the client to
  exit.
- In `zellij-server/src`, check `screen.rs::break_pane_to_new_tab` and
  `plugins/zellij_exports.rs::get_pane_info`. Moving a pane can temporarily omit it
  from a `PaneUpdate` manifest, and a direct lookup can time out. Pause input while
  a pane's status is unknown, preserve queued messages, and remove it only on
  `PaneClosed` or an explicit `exited` flag.

## Closing a worker

In `zellij-server/src`, follow `CloseFocusWithPaneId` in `screen.rs` through
`tab/mod.rs::close_pane_by_pane_id` and `pty.rs::close_pane`. On Unix,
`os_input_output_unix.rs::kill` sends SIGHUP and a separate thread waits for the
child, so the pane can vanish while its process still has time to write files.
Check the recorded PID before the final Git inspection. This covers the direct
agent process. Older records may lack a PID, and independent background jobs can
outlive it.

## Smoke test

[Build the WASM plugin and debug CLI](../README.md#checking-a-zellij-update),
then run `python3 tests/zellij_smoke.py` from the repo root.
The test exercises a fresh permission grant, a cold plugin with cached permissions,
OSC 7501 status, message delivery, and a write in the agent's SIGHUP handler.
Isolated tests have passed on Cargo builds of Zellij 0.46.1 and 0.46.2, including
permission recovery. Zellij 0.47 has not been verified.
