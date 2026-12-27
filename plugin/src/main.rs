//! zag's zellij plugin: watches agent panes and carries messages between them.
//!
//! - Tracks every terminal pane's program status (OSC 7501) from `PaneUpdate`.
//! - Knows which panes are zag agents (boss / worker), registered by the CLI over `zellij pipe`.
//! - Queues messages per pane and types them in only when the pane is idle.
//! - Tells a worker's boss when the worker stops, gets blocked, or goes away.
//!
//! It is a zellij *shared* plugin: one instance per session, not one per connected client. A
//! regular plugin instance belongs to the client that was attached when it loaded, and zellij
//! drops it when that client detaches, losing every queued message and the worker states it
//! needs to notice a stop. A shared instance lives until its last slot is closed, so detaching
//! and re-attaching keeps it. A plugin started before the first attach may only receive the
//! initial pane list, so fresh registrations also have a direct status lookup as a fallback.

use serde::Deserialize;
use std::collections::{BTreeMap, BTreeSet};
use std::time::{SystemTime, UNIX_EPOCH};
use zellij_tile::prelude::*;

/// A delivered pane is left alone this long unless it starts working (covers a missed injection).
const AWAIT_MS: u128 = 20_000;
/// Wait this long before reporting `blocked`, ignoring brief startup/auto-approve transients.
const BLOCKED_MS: u128 = 5_000;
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
    /// The profile it was started with, e.g. `neon(agy gemini-4-neon/high)`; only shown by `ls`.
    #[serde(default)]
    profile: Option<String>,
}

#[derive(Deserialize)]
struct Send {
    from: String,
    to: String,
    body: String,
}

struct Blocked {
    since: u128,
    detail: String,
    notified: bool,
}

enum Pause {
    AwaitIdle,
    AwaitTurn,
}

#[derive(Default)]
struct State {
    granted: Option<bool>,
    requested_permissions: bool,
    last_manifest: Option<u128>,
    /// A failed direct lookup suspends input without losing the previous transition.
    unavailable: BTreeSet<u32>,
    /// Root record timestamp, for turns completed between two samples.
    updated: BTreeMap<u32, u64>,
    /// pane id -> lowercase program state ("-" when the program reports none)
    status: BTreeMap<u32, String>,
    agents: BTreeMap<u32, Agent>,
    /// panes that exited or were forgotten; `sync` must not resurrect them
    dead: BTreeSet<u32>,
    /// panes registered via `register` whose first non-"-" status has not been seen yet
    fresh: BTreeSet<u32>,
    /// workers that entered `working` in the current unfinished turn
    worked: BTreeSet<u32>,
    /// workers currently in `blocked`, debounced before telling boss
    blocked: BTreeMap<u32, Blocked>,
    queue: BTreeMap<u32, Vec<String>>,
    /// pane id -> when we last typed into it
    delivered: BTreeMap<u32, u128>,
    /// panes waiting for the Enter after a paste
    pending_enter: Vec<(u32, u128)>,
    /// A cancelled Enter can leave text in the editor. Wait for a new turn
    /// before pasting anything else into that pane.
    paused: BTreeMap<u32, Pause>,
    /// pane id -> when its current turn started (launched, typed into by us, or seen working)
    turn_start: BTreeMap<u32, u128>,
    timers: usize,
    enter_armed: bool,
    /// this instance's pane slots: zellij opens one (floating) for every launch, including the
    /// one `zellij pipe` does; we only want them seen while the permission prompt is up
    pane_slots: BTreeSet<SlotId>,
}

register_shared_plugin!(State);

fn now_ms() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

fn pane_num(key: &str) -> Option<u32> {
    let key = key.trim();
    key.strip_prefix("terminal_").unwrap_or(key).parse().ok()
}

fn input_ready(state: &str) -> bool {
    matches!(state, "idle" | "done" | "error")
}

impl State {
    fn by_name(&self, name: &str) -> Option<u32> {
        self.agents
            .iter()
            .find(|(_, a)| a.name == name)
            .map(|(id, _)| *id)
    }

    fn label(&self, id: u32) -> String {
        self.agents
            .get(&id)
            .map(|a| a.name.clone())
            .unwrap_or_else(|| format!("terminal_{id}"))
    }

    fn boss_id(&self, a: &Agent) -> Option<u32> {
        let b = a.boss.as_deref()?;
        pane_num(b).or_else(|| self.by_name(b))
    }

    fn arm(&mut self, secs: f64) {
        set_timeout(secs);
        self.timers += 1;
    }

    fn arm_enter(&mut self) {
        if !self.pending_enter.is_empty() && !self.enter_armed {
            self.enter_armed = true;
            self.arm(ENTER_DELAY_S);
        }
    }

    fn arm_tick(&mut self) {
        if self.timers == 0 && self.granted == Some(true) {
            self.arm(TICK_S);
        }
    }

    fn clear_blocked(&mut self, id: u32) -> bool {
        let notified = self.blocked.remove(&id).is_some_and(|b| b.notified);
        if notified {
            let prefix = format!("[zag] worker `{}` 卡在确认框（", self.label(id));
            if let Some(boss) = self.agents.get(&id).and_then(|a| self.boss_id(a))
                && let Some(q) = self.queue.get_mut(&boss)
            {
                q.retain(|m| !m.starts_with(&prefix));
            }
        }
        notified
    }

    fn flush_blocked(&mut self) {
        let now = now_ms();
        let due: Vec<(u32, String)> = self
            .blocked
            .iter_mut()
            .filter(|(_, b)| !b.notified && now.saturating_sub(b.since) >= BLOCKED_MS)
            .map(|(id, b)| {
                b.notified = true;
                (*id, b.detail.clone())
            })
            .collect();
        for (id, detail) in due {
            let name = self.label(id);
            // Must start with the prefix `clear_blocked` withdraws.
            self.tell_boss(
                id,
                format!(
                    "[zag] worker `{name}` 卡在确认框（{detail}）。`zag screen {name}` 看完整内容；\
                     `zag approve {name} \"<片段>\"` 批准一次 / `zag deny {name} \"<原因>\"` 拒绝，\
                     或请用户去 zag-workers tab 处理。"
                ),
            );
        }
    }

    fn forget_pane(&mut self, id: u32) {
        self.clear_blocked(id);
        self.agents.remove(&id);
        self.queue.remove(&id);
        self.delivered.remove(&id);
        self.pending_enter.retain(|(p, _)| *p != id);
        self.fresh.remove(&id);
        self.worked.remove(&id);
        self.turn_start.remove(&id);
        self.unavailable.remove(&id);
        self.paused.remove(&id);
        self.updated.remove(&id);
        self.status.remove(&id);
        self.dead.insert(id);
    }

    fn register(&mut self, a: Agent, replace: bool) -> Result<(), String> {
        let id = pane_num(&a.pane).ok_or_else(|| format!("invalid pane {:?}", a.pane))?;
        if a.name.trim().is_empty() {
            return Err("empty agent name".into());
        }
        if !replace {
            if self.dead.contains(&id)
                || self.agents.contains_key(&id)
                || self.by_name(&a.name).is_some()
                || (!self.status.contains_key(&id)
                    && (self.granted != Some(true)
                        || get_pane_info(PaneId::Terminal(id)).is_none_or(|p| p.exited)))
            {
                return Ok(());
            }
        } else {
            let evicted: Vec<u32> = self
                .agents
                .iter()
                .filter(|(other, x)| **other != id && x.name == a.name)
                .map(|(other, _)| *other)
                .collect();
            for old in evicted {
                self.forget_pane(old);
            }
            self.clear_blocked(id);
            self.worked.remove(&id);
            self.dead.remove(&id);
            self.delivered.remove(&id);
            self.pending_enter.retain(|(p, _)| *p != id);
            self.paused.remove(&id);
            self.turn_start.insert(id, now_ms());
            if self.status.get(&id).is_none_or(|s| s == "-") {
                self.fresh.insert(id);
            } else {
                self.fresh.remove(&id);
            }
        }
        self.agents.insert(id, a);
        Ok(())
    }

    fn enqueue(&mut self, id: u32, text: String) {
        self.queue.entry(id).or_default().push(text);
    }

    /// Tell a worker's boss something about the worker.
    fn tell_boss(&mut self, worker: u32, text: String) {
        let Some(boss) = self.agents.get(&worker).and_then(|a| self.boss_id(a)) else {
            return;
        };
        if !self.dead.contains(&boss)
            && (self.last_manifest.is_none()
                || self.status.contains_key(&boss)
                || self.agents.contains_key(&boss))
        {
            self.enqueue(boss, text);
        }
    }

    fn state(&self, id: u32) -> &str {
        if self.unavailable.contains(&id) {
            return "-";
        }
        self.status.get(&id).map(String::as_str).unwrap_or("-")
    }

    // Check again immediately before each input, especially the delayed Enter.
    fn accepts_input(&self, id: u32) -> bool {
        self.granted == Some(true)
            && self.agents.contains_key(&id)
            && !self.paused.contains_key(&id)
            && input_ready(self.state(id))
            && get_pane_info(PaneId::Terminal(id)).is_some_and(|p| {
                !p.exited
                    && p.program_status
                        .iter()
                        .find(|r| r.is_root())
                        .and_then(|r| r.state.as_ref())
                        .is_some_and(|s| input_ready(s.as_str()))
            })
    }

    // A shared plugin can miss updates before attach or after a client disconnects.
    fn refresh(&mut self, force: bool) {
        let recent = self
            .last_manifest
            .is_some_and(|t| now_ms().saturating_sub(t) < 3000);
        if (!force && recent && self.fresh.is_empty() && self.unavailable.is_empty())
            || self.granted != Some(true)
            || self.agents.is_empty()
        {
            return;
        }
        let mut panes = Vec::new();
        for &id in self.agents.keys() {
            if let Some(p) = get_pane_info(PaneId::Terminal(id)) {
                panes.push(p);
            }
        }
        self.on_panes(panes.into_iter());
    }

    fn on_panes(&mut self, panes: impl Iterator<Item = PaneInfo>) {
        let mut seen = BTreeMap::new();
        for p in panes.filter(|p| !p.is_plugin) {
            let root = p.program_status.iter().find(|r| r.is_root());
            let state = root
                .and_then(|r| r.state.as_ref())
                .map(|s| s.as_str().to_string())
                .unwrap_or_else(|| "-".into());
            let detail = root
                .map(|r| {
                    let kind = r.kind.as_ref().map(|k| k.as_str()).unwrap_or("");
                    let text = r.msg.as_deref().or(r.title.as_deref()).unwrap_or("");
                    format!("{kind} {text}").trim().to_string()
                })
                .unwrap_or_default();
            seen.insert(
                p.id,
                (state, detail, p.exited, root.map_or(0, |r| r.updated_ms)),
            );
        }

        let ids: Vec<u32> = self.agents.keys().copied().collect();
        for id in ids {
            let is_worker = self.agents.get(&id).is_some_and(|a| a.role == "worker");
            let name = self.label(id);
            match seen.get(&id) {
                // Zellij can publish an intermediate manifest while moving a
                // pane between tabs. A lookup timeout is also indistinguishable
                // from absence. Suspend input until a new sample or PaneClosed.
                None => {
                    self.unavailable.insert(id);
                    continue;
                }
                Some((_, _, true, _)) => {
                    if is_worker {
                        self.tell_boss(
                            id,
                            format!("[zag] worker `{name}` 的 pane 已退出或被关闭。"),
                        );
                    }
                    self.forget_pane(id);
                }
                Some((state, detail, false, updated)) => {
                    self.unavailable.remove(&id);
                    // The first working sample may be why Enter was cancelled, or
                    // just a continuation after a prompt. Observe idle first.
                    if let Some(pause) = self.paused.get_mut(&id) {
                        if state == "working" && matches!(pause, Pause::AwaitTurn) {
                            self.paused.remove(&id);
                        } else {
                            *pause = if input_ready(state) {
                                Pause::AwaitTurn
                            } else {
                                Pause::AwaitIdle
                            };
                        }
                    }
                    let prev = self.status.get(&id).cloned().unwrap_or_else(|| "-".into());
                    let was_fresh = state != "-" && self.fresh.remove(&id);
                    let newer = self
                        .updated
                        .insert(id, *updated)
                        .is_some_and(|t| *updated > t);
                    let fast_done = state == "done"
                        && newer
                        && self.delivered.contains_key(&id)
                        && !self.pending_enter.iter().any(|(p, _)| *p == id);
                    if state == &prev && !fast_done {
                        if is_worker && state == "blocked" {
                            let b = self.blocked.entry(id).or_insert_with(|| Blocked {
                                since: now_ms(),
                                detail: detail.clone(),
                                notified: false,
                            });
                            if !b.notified && !detail.is_empty() {
                                b.detail = detail.clone();
                            }
                        }
                        continue;
                    }
                    let notified_blocked = if state != "blocked" {
                        self.clear_blocked(id)
                    } else {
                        false
                    };
                    if state == "working" {
                        self.delivered.remove(&id);
                        // A turn we did not start (the user typed into the pane) starts now. Seen
                        // mid-turn with no history (the plugin restarted): its start is unknown, leave it out.
                        if prev != "-" || was_fresh {
                            self.turn_start.entry(id).or_insert_with(now_ms);
                        }
                        if is_worker {
                            self.worked.insert(id);
                        }
                    }
                    let stopped = match state.as_str() {
                        "done" => {
                            matches!(prev.as_str(), "working" | "blocked") || was_fresh || fast_done
                        }
                        "idle" => {
                            prev == "working"
                                || (prev == "blocked"
                                    && (self.worked.contains(&id) || notified_blocked))
                        }
                        _ => false,
                    };
                    if is_worker && stopped {
                        self.delivered.remove(&id);
                        self.worked.remove(&id);
                        let report = self
                            .agents
                            .get(&id)
                            .and_then(|a| a.worktree.clone())
                            .map(|w| format!("{w}/.zag-report.md"))
                            .unwrap_or_default();
                        // Rounded up to whole seconds, so a report written by the previous turn in
                        // the same second never counts as this turn's (mtime >= start means fresh).
                        let since = self
                            .turn_start
                            .remove(&id)
                            .map(|t| format!("（本轮开始于 {}）", t.div_ceil(1000)))
                            .unwrap_or_default();
                        self.tell_boss(
                            id,
                            format!("[zag] worker `{name}` 停下了{since}。报告：{report}"),
                        );
                    }
                    if is_worker && state == "blocked" {
                        self.blocked.insert(
                            id,
                            Blocked {
                                since: now_ms(),
                                detail: detail.clone(),
                                notified: false,
                            },
                        );
                    }
                    if is_worker && state == "error" {
                        self.worked.remove(&id);
                        self.turn_start.remove(&id);
                        self.tell_boss(id, format!("[zag] worker `{name}` 报错了：{detail}"));
                    }
                }
            }
        }
        self.status.retain(|id, _| self.unavailable.contains(id));
        self.status.extend(
            seen.into_iter()
                .filter_map(|(id, (state, _, exited, _))| (!exited).then_some((id, state))),
        );
        // A transient prompt or busy state invalidates the paste even if the
        // pane is idle again by the time the Enter timer fires.
        for (id, at) in std::mem::take(&mut self.pending_enter) {
            if input_ready(self.state(id)) {
                self.pending_enter.push((id, at));
            } else {
                self.cancel_enter(id);
            }
        }
        self.queue
            .retain(|id, _| self.status.contains_key(id) || self.agents.contains_key(id));
        self.flush_blocked();
        self.deliver();
    }

    /// Type queued messages into panes that are idle and not just typed into.
    fn deliver(&mut self) {
        if self.granted != Some(true) {
            return;
        }
        let now = now_ms();
        let ready: Vec<u32> = self
            .queue
            .iter()
            .filter(|(_, q)| !q.is_empty())
            .map(|(id, _)| *id)
            .filter(|id| !self.pending_enter.iter().any(|(p, _)| p == id))
            .filter(|id| {
                self.delivered
                    .get(id)
                    .is_none_or(|t| now.saturating_sub(*t) > AWAIT_MS)
            })
            .collect();
        for id in ready {
            // Each Zellij lookup and write can block. Check this pane after
            // previous writes and time the Enter from its own completed paste.
            if !self.accepts_input(id) {
                continue;
            }
            let mut text = self.queue.remove(&id).unwrap_or_default().join("\n\n");
            while text.contains("\x1b[200~") || text.contains("\x1b[201~") {
                text = text.replace("\x1b[200~", "").replace("\x1b[201~", "");
            }
            let mut bytes = b"\x1b[200~".to_vec();
            bytes.extend_from_slice(text.as_bytes());
            bytes.extend_from_slice(b"\x1b[201~");
            write_to_pane_id(bytes, PaneId::Terminal(id));
            let now = now_ms();
            self.delivered.insert(id, now);
            // The pane was idle: what we just typed starts its next turn.
            self.turn_start.insert(id, now);
            self.pending_enter.push((id, now));
        }
        self.arm_enter();
    }

    fn cancel_enter(&mut self, id: u32) {
        self.paused.insert(id, Pause::AwaitIdle);
        self.delivered.remove(&id);
        // The cancelled paste cannot date the next, manually started turn.
        self.turn_start.remove(&id);
        self.tell_boss(id, format!("[zag] worker `{}` 粘贴后状态已变化或未知，已取消回车。请检查输入框并手动开始新一轮以恢复投递。", self.label(id)));
    }

    fn flush_enters(&mut self) {
        let now = now_ms();
        let (due, wait): (Vec<_>, Vec<_>) = self
            .pending_enter
            .drain(..)
            .partition(|(_, t)| now.saturating_sub(*t) >= (ENTER_DELAY_S * 1000.0) as u128 - 50);
        for (id, _) in due {
            if self.accepts_input(id) {
                write_to_pane_id(b"\r".to_vec(), PaneId::Terminal(id));
            } else {
                self.cancel_enter(id);
            }
        }
        self.pending_enter = wait;
    }

    fn ls(&self) -> String {
        let mut out = String::new();
        for (id, a) in &self.agents {
            let boss = self.boss_id(a).map(|b| self.label(b)).unwrap_or_default();
            out.push_str(&format!(
                "{:<14} {:<7} terminal_{:<4} {:<9} {:<34} queued={} {}{}\n",
                a.name,
                a.role,
                id,
                self.state(*id),
                a.profile.as_deref().unwrap_or("-"),
                self.queue.get(id).map_or(0, Vec::len),
                if self.paused.contains_key(id) {
                    "paused "
                } else {
                    ""
                },
                if boss.is_empty() {
                    String::new()
                } else {
                    format!("boss={boss}")
                }
            ));
        }
        out
    }

    fn handle(&mut self, name: &str, payload: &str) -> Result<String, String> {
        if matches!(name, "send" | "ls" | "status") {
            self.refresh(true);
        }
        let bad = |e: serde_json::Error| e.to_string();
        match name {
            "ping" => Ok(match self.granted {
                Some(g) => format!("granted={g}"),
                // No PermissionRequestResult yet: the CLI treats anything but "granted=true" as not granted.
                None => "granted=pending".into(),
            }),
            "register" => {
                self.register(serde_json::from_str(payload).map_err(bad)?, true)?;
                Ok("ok".into())
            }
            "sync" => {
                let agents: Vec<Agent> = serde_json::from_str(payload).map_err(bad)?;
                for a in agents {
                    let _ = self.register(a, false);
                }
                Ok("ok".into())
            }
            "forget" => {
                if let Some(id) = self.by_name(payload.trim()) {
                    self.forget_pane(id);
                }
                Ok("ok".into())
            }
            "send" => {
                let m: Send = serde_json::from_str(payload).map_err(bad)?;
                let to = self
                    .by_name(&m.to)
                    .ok_or_else(|| format!("no agent named {:?}", m.to))?;
                let from = pane_num(&m.from).map(|f| self.label(f)).unwrap_or(m.from);
                self.enqueue(to, format!("[zag] 来自 `{from}` 的消息：\n{}", m.body));
                self.deliver();
                let state = self.state(to);
                Ok(if self.queue.get(&to).is_some_and(|q| !q.is_empty()) {
                    format!(
                        "queued for {} (it is {state}); delivered when it is idle",
                        m.to
                    )
                } else {
                    format!("pasted to {} (submission pending)", m.to)
                })
            }
            "ls" => Ok(self.ls()),
            // `terminal_<id> <state>` of one agent, by name.
            "status" => {
                let name = payload.trim();
                let id = self
                    .by_name(name)
                    .ok_or_else(|| format!("no agent named {name:?}"))?;
                Ok(format!("terminal_{id} {}", self.state(id)))
            }
            other => Err(format!("unknown command {other}")),
        }
    }
}

impl State {
    fn hide_pane_slots(&self) {
        for &slot in &self.pane_slots {
            let _ = hide_slot(slot);
        }
    }
}

impl ZellijSharedPlugin for State {
    fn slot_added(&mut self, slot: Slot) {
        if slot.kind == SlotKind::Pane {
            self.pane_slots.insert(slot.id);
            if self.granted == Some(true) {
                let _ = hide_slot(slot.id);
            }
        }
    }

    fn slot_removed(&mut self, slot_id: SlotId) {
        self.pane_slots.remove(&slot_id);
    }

    fn load(&mut self, _config: BTreeMap<String, String>) {
        subscribe(&[
            EventType::PaneUpdate,
            EventType::PaneClosed,
            EventType::PermissionRequestResult,
            EventType::Timer,
        ]);
    }

    fn update(&mut self, event: Event, _context: EventContext) -> RenderResponse {
        match event {
            Event::PermissionRequestResult(status) => {
                let ok = status == PermissionStatus::Granted;
                self.granted = Some(ok);
                if ok {
                    // `hide_self` means nothing to a shared plugin; its panes are slots.
                    self.hide_pane_slots();
                    self.arm_tick();
                }
                RenderResponse::All
            }
            Event::PaneUpdate(manifest) => {
                self.last_manifest = Some(now_ms());
                self.on_panes(manifest.panes.into_values().flatten());
                RenderResponse::Nothing
            }
            Event::PaneClosed(PaneId::Terminal(id)) if self.agents.contains_key(&id) => {
                self.tell_boss(
                    id,
                    format!("[zag] worker `{}` 的 pane 已退出或被关闭。", self.label(id)),
                );
                self.forget_pane(id);
                RenderResponse::Nothing
            }
            Event::Timer(_) => {
                self.timers = self.timers.saturating_sub(1);
                self.enter_armed = false;
                self.flush_enters();
                self.refresh(false);
                self.flush_blocked();
                self.deliver();
                self.arm_enter();
                self.arm_tick();
                RenderResponse::Nothing
            }
            _ => RenderResponse::Nothing,
        }
    }

    fn pipe(&mut self, msg: PipeMessage, _context: EventContext) -> RenderResponse {
        let PipeSource::Cli(id) = &msg.source else {
            return RenderResponse::Nothing;
        };
        // Shared-plugin load runs before the first pane slot exists. Request
        // from the first CLI pipe so Zellij can put the prompt on that slot.
        if !self.requested_permissions {
            self.requested_permissions = true;
            request_permission(&[
                PermissionType::ReadApplicationState,
                PermissionType::ReadCliPipes,
                PermissionType::WriteToStdin,
            ]);
        }
        if let Some(payload) = &msg.payload {
            let out = match self.handle(&msg.name, payload) {
                Ok(s) => s,
                Err(e) => format!("error: {e}"),
            };
            cli_pipe_output(id, &out);
        }
        unblock_cli_pipe_input(id);
        RenderResponse::Nothing
    }

    fn render(&mut self, _rows: usize, _cols: usize, _slot: SlotId, _client: ClientId) {
        if self.granted != Some(true) {
            println!("zag 需要权限：读取 pane 状态、接收 zag 命令、往 agent pane 里输入消息。");
        } else {
            println!("zag plugin running · {} agents", self.agents.len());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn observe(s: &mut State, state: &str) {
        let boss = PaneInfo {
            id: 1,
            ..Default::default()
        };
        let mut worker = PaneInfo {
            id: 2,
            program_status: vec![Default::default()],
            ..Default::default()
        };
        worker.program_status[0].state = serde_json::from_value(serde_json::json!(state)).unwrap();
        s.on_panes([boss, worker].into_iter());
    }

    fn after_paste() -> State {
        let mut s = State::default();
        s.handle(
            "register",
            r#"{"pane":"2","name":"w","role":"worker","boss":"1"}"#,
        )
        .unwrap();
        observe(&mut s, "Idle");
        s.delivered.insert(2, 0);
        s.turn_start.insert(2, 0);
        s.pending_enter.push((2, 0));
        s.enter_armed = true;
        s.granted = Some(true);
        s.enqueue(2, "next".into());
        s
    }

    #[test]
    fn a_move_between_tabs_does_not_forget_the_worker_or_its_queue() {
        let mut s = after_paste();
        s.granted = Some(false);
        s.pending_enter.clear();
        observe(&mut s, "Working");
        s.on_panes(std::iter::empty());
        assert_eq!(s.state(2), "-");
        assert_eq!(s.by_name("w"), Some(2));
        assert_eq!(s.queue[&2], ["next"]);
        observe(&mut s, "Done");
        assert_eq!(s.state(2), "done");
        assert!(s.queue[&1][0].contains("停下了"));
        s.on_panes(std::iter::once(PaneInfo {
            id: 2,
            exited: true,
            ..Default::default()
        }));
        assert!(s.by_name("w").is_none());
        assert!(!s.queue.contains_key(&2));
    }

    #[test]
    fn transient_block_cancels_enter_and_keeps_next_message_queued() {
        let mut s = after_paste();
        observe(&mut s, "Blocked");
        observe(&mut s, "Idle");
        assert!(s.pending_enter.is_empty());
        assert!(!s.delivered.contains_key(&2));
        assert!(!s.turn_start.contains_key(&2));
        assert!(s.paused.contains_key(&2));
        assert_eq!(s.queue[&2], ["next"]);
        s.flush_enters();
        assert_eq!(s.queue[&1].len(), 1);
        assert!(s.queue[&1][0].contains("已取消回车"));
        observe(&mut s, "Working");
        assert!(!s.paused.contains_key(&2));
        assert!(s.turn_start[&2] > 0);
    }

    #[test]
    fn returning_from_a_prompt_does_not_start_a_new_turn() {
        let mut s = after_paste();
        observe(&mut s, "Blocked");
        s.flush_enters();
        observe(&mut s, "Working");
        observe(&mut s, "Done");
        assert!(s.paused.contains_key(&2));
        assert_eq!(s.queue[&2], ["next"]);
    }

    #[test]
    fn failed_final_check_needs_a_new_idle_sample_before_resuming() {
        let mut s = after_paste();
        observe(&mut s, "Idle");
        assert_eq!(s.pending_enter, [(2, 0)]);
        s.granted = Some(false);
        s.flush_enters();
        s.granted = Some(true);
        observe(&mut s, "Working");
        assert!(s.paused.contains_key(&2));
        observe(&mut s, "Done");
        observe(&mut s, "Working");
        assert!(!s.paused.contains_key(&2));
    }
}
