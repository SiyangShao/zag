//! zag's zellij plugin: watches agent panes and carries messages between them.
//!
//! - Tracks every terminal pane's program status (OSC 7501) from `PaneUpdate`.
//! - Knows which panes are zag agents (boss / worker), registered by the CLI over `zellij pipe`.
//! - Queues messages per pane and types them in only when the pane is idle.
//! - Tells a worker's boss when the worker stops, gets blocked, or goes away.

use serde::Deserialize;
use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};
use zellij_tile::prelude::*;

/// A delivered pane is left alone this long unless it starts working (covers a missed injection).
const AWAIT_MS: u128 = 20_000;
/// Gap between a paste and the Enter that submits it, so the TUI has handled the paste.
const ENTER_DELAY_S: f64 = 0.3;
const TICK_S: f64 = 3.0;

#[derive(Deserialize, Clone)]
struct Agent {
    pane: String,
    name: String,
    role: String,
    #[serde(default)]
    boss: Option<String>,
    #[serde(default)]
    worktree: Option<String>,
}

#[derive(Deserialize)]
struct Send {
    from: String,
    to: String,
    body: String,
}

#[derive(Default)]
struct State {
    granted: bool,
    /// pane id -> lowercase program state ("-" when the program reports none)
    status: BTreeMap<u32, String>,
    agents: BTreeMap<u32, Agent>,
    queue: BTreeMap<u32, Vec<String>>,
    /// pane id -> when we last typed into it
    delivered: BTreeMap<u32, u128>,
    /// panes waiting for the Enter after a paste
    pending_enter: Vec<(u32, u128)>,
}

register_plugin!(State);

fn now_ms() -> u128 {
    SystemTime::now().duration_since(UNIX_EPOCH).map(|d| d.as_millis()).unwrap_or(0)
}

fn pane_num(key: &str) -> Option<u32> {
    key.strip_prefix("terminal_").unwrap_or(key).parse().ok()
}

impl State {
    fn by_name(&self, name: &str) -> Option<u32> {
        self.agents.iter().find(|(_, a)| a.name == name).map(|(id, _)| *id)
    }

    fn label(&self, id: u32) -> String {
        self.agents.get(&id).map(|a| a.name.clone()).unwrap_or_else(|| format!("terminal_{id}"))
    }

    fn register(&mut self, a: Agent, replace: bool) {
        let Some(id) = pane_num(&a.pane) else { return };
        if !replace && self.agents.contains_key(&id) {
            return;
        }
        self.agents.retain(|other, x| *other == id || x.name != a.name);
        self.agents.insert(id, a);
    }

    fn enqueue(&mut self, id: u32, text: String) {
        self.queue.entry(id).or_default().push(text);
    }

    /// Tell a worker's boss something about the worker.
    fn tell_boss(&mut self, worker: u32, text: String) {
        let boss = self.agents.get(&worker).and_then(|a| a.boss.as_deref()).and_then(pane_num);
        if let Some(boss) = boss {
            self.enqueue(boss, text);
        }
    }

    fn on_panes(&mut self, manifest: PaneManifest) {
        let mut seen = BTreeMap::new();
        for p in manifest.panes.values().flatten().filter(|p| !p.is_plugin) {
            let root = p.program_status.iter().find(|r| r.is_root());
            let state = root.and_then(|r| r.state.as_ref()).map(|s| s.as_str().to_string()).unwrap_or_else(|| "-".into());
            let detail = root
                .map(|r| {
                    let kind = r.kind.as_ref().map(|k| k.as_str()).unwrap_or("");
                    format!("{kind} {}", r.msg.clone().unwrap_or_default()).trim().to_string()
                })
                .unwrap_or_default();
            seen.insert(p.id, (state, detail, p.exited));
        }

        let ids: Vec<u32> = self.agents.keys().copied().collect();
        for id in ids {
            let is_worker = self.agents.get(&id).is_some_and(|a| a.role == "worker");
            let name = self.label(id);
            match seen.get(&id) {
                None | Some((_, _, true)) => {
                    if is_worker {
                        self.tell_boss(id, format!("[zag] worker `{name}` 的 pane 已退出或被关闭。"));
                    }
                    self.agents.remove(&id);
                    self.queue.remove(&id);
                    self.status.remove(&id);
                }
                Some((state, detail, false)) => {
                    let prev = self.status.get(&id).cloned().unwrap_or_else(|| "-".into());
                    if state == &prev {
                        continue;
                    }
                    if state == "working" {
                        self.delivered.remove(&id);
                    }
                    if is_worker && prev == "working" && matches!(state.as_str(), "done" | "idle") {
                        let report = self
                            .agents
                            .get(&id)
                            .and_then(|a| a.worktree.clone())
                            .map(|w| format!("{w}/.zag-report.md"))
                            .unwrap_or_default();
                        self.tell_boss(id, format!("[zag] worker `{name}` 停下了。报告：{report}"));
                    }
                    if is_worker && state == "blocked" {
                        self.tell_boss(
                            id,
                            format!("[zag] worker `{name}` 卡在确认框（{detail}），需要用户去 zag-workers tab 里处理。"),
                        );
                    }
                    if is_worker && state == "error" {
                        self.tell_boss(id, format!("[zag] worker `{name}` 报错了：{detail}"));
                    }
                }
            }
        }
        for (id, (state, _, _)) in seen {
            self.status.insert(id, state);
        }
        self.deliver();
    }

    /// Type queued messages into panes that are idle and not just typed into.
    fn deliver(&mut self) {
        let now = now_ms();
        let ready: Vec<u32> = self
            .queue
            .iter()
            .filter(|(_, q)| !q.is_empty())
            .map(|(id, _)| *id)
            .filter(|id| matches!(self.status.get(id).map(String::as_str), Some("idle" | "done" | "error")))
            .filter(|id| self.delivered.get(id).is_none_or(|t| now - t > AWAIT_MS))
            .collect();
        for id in ready {
            let text = self.queue.remove(&id).unwrap_or_default().join("\n\n");
            let mut bytes = b"\x1b[200~".to_vec();
            bytes.extend_from_slice(text.as_bytes());
            bytes.extend_from_slice(b"\x1b[201~");
            write_to_pane_id(bytes, PaneId::Terminal(id));
            self.delivered.insert(id, now);
            self.pending_enter.push((id, now));
            set_timeout(ENTER_DELAY_S);
        }
    }

    fn flush_enters(&mut self) {
        let now = now_ms();
        let (due, wait): (Vec<_>, Vec<_>) =
            self.pending_enter.drain(..).partition(|(_, t)| now - t >= (ENTER_DELAY_S * 1000.0) as u128 - 50);
        for (id, _) in due {
            write_to_pane_id(b"\r".to_vec(), PaneId::Terminal(id));
        }
        if !wait.is_empty() {
            set_timeout(ENTER_DELAY_S);
        }
        self.pending_enter = wait;
    }

    fn ls(&self) -> String {
        let mut out = String::new();
        for (id, a) in &self.agents {
            let boss = a.boss.as_deref().and_then(pane_num).map(|b| self.label(b)).unwrap_or_default();
            out.push_str(&format!(
                "{:<14} {:<7} terminal_{:<4} {:<9} queued={} {}\n",
                a.name,
                a.role,
                id,
                self.status.get(id).map(String::as_str).unwrap_or("-"),
                self.queue.get(id).map_or(0, Vec::len),
                if boss.is_empty() { String::new() } else { format!("boss={boss}") }
            ));
        }
        out
    }

    fn handle(&mut self, name: &str, payload: &str) -> Result<String, String> {
        let bad = |e: serde_json::Error| e.to_string();
        match name {
            "ping" => Ok(format!("granted={}", self.granted)),
            "register" => {
                self.register(serde_json::from_str(payload).map_err(bad)?, true);
                Ok("ok".into())
            }
            "sync" => {
                let agents: Vec<Agent> = serde_json::from_str(payload).map_err(bad)?;
                for a in agents {
                    self.register(a, false);
                }
                Ok("ok".into())
            }
            "forget" => {
                if let Some(id) = self.by_name(payload.trim()) {
                    self.agents.remove(&id);
                    self.queue.remove(&id);
                }
                Ok("ok".into())
            }
            "send" => {
                let m: Send = serde_json::from_str(payload).map_err(bad)?;
                let to = self.by_name(&m.to).ok_or_else(|| format!("no agent named {:?}", m.to))?;
                let from = pane_num(&m.from).map(|f| self.label(f)).unwrap_or(m.from);
                self.enqueue(to, format!("[zag] 来自 `{from}` 的消息：\n{}", m.body));
                self.deliver();
                let state = self.status.get(&to).cloned().unwrap_or_else(|| "-".into());
                Ok(if self.queue.get(&to).is_some_and(|q| !q.is_empty()) {
                    format!("queued for {} (it is {state}); delivered when it is idle", m.to)
                } else {
                    format!("delivered to {}", m.to)
                })
            }
            "ls" => Ok(self.ls()),
            other => Err(format!("unknown command {other}")),
        }
    }
}

impl ZellijPlugin for State {
    fn load(&mut self, _config: BTreeMap<String, String>) {
        request_permission(&[
            PermissionType::ReadApplicationState,
            PermissionType::ReadCliPipes,
            PermissionType::WriteToStdin,
        ]);
        subscribe(&[EventType::PaneUpdate, EventType::PermissionRequestResult, EventType::Timer]);
    }

    fn update(&mut self, event: Event) -> bool {
        match event {
            Event::PermissionRequestResult(status) => {
                self.granted = status == PermissionStatus::Granted;
                if self.granted {
                    hide_self();
                    set_timeout(TICK_S);
                }
                true
            }
            Event::PaneUpdate(manifest) => {
                self.on_panes(manifest);
                false
            }
            Event::Timer(_) => {
                self.flush_enters();
                self.deliver();
                set_timeout(TICK_S);
                false
            }
            _ => false,
        }
    }

    fn pipe(&mut self, msg: PipeMessage) -> bool {
        let PipeSource::Cli(id) = &msg.source else { return false };
        if let Some(payload) = &msg.payload {
            let out = match self.handle(&msg.name, payload) {
                Ok(s) => s,
                Err(e) => format!("error: {e}"),
            };
            cli_pipe_output(id, &out);
        }
        unblock_cli_pipe_input(id);
        false
    }

    fn render(&mut self, _rows: usize, _cols: usize) {
        if !self.granted {
            println!("zag 需要权限：读取 pane 状态、接收 zag 命令、往 agent pane 里输入消息。");
        } else {
            println!("zag plugin running · {} agents", self.agents.len());
        }
    }
}
