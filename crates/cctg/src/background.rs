//! Active background tasks of a session: background shell commands
//! (`Bash`, `PowerShell`), `Monitor` watches and subagents.
//!
//! The hub combines correlated shell exits from the agent with `PostToolUse` of the
//! call that launches or stops one ([`BackgroundUpdate`]), and the
//! `background_tasks` snapshot Claude Code puts into `Stop` and
//! `SubagentStop` ([`BackgroundReport`]). The snapshot is authoritative for
//! the moment it was taken: tasks it does not list ended. Commands, prompts,
//! output paths and other arguments never cross the wire; a task carries
//! only an id, its kind and a cleaned one-line description.
//!
//! Hook events of one session race (the tool-status hook is asynchronous,
//! `Stop` is not), and the spool may replay them later. Every event carries
//! the hook's wall clock ([`HookPost::at_ms`](crate::wire::HookPost::at_ms));
//! per session this module keeps the latest snapshot, remembers ended ids
//! with the time they ended, and orders starts and ends by that time. A
//! stale event can neither resurrect a finished task nor kill a newer one.

use std::collections::VecDeque;
use std::time::Duration;

use tokio::time::Instant;

use crate::wire::{BackgroundKind, BackgroundTask, BackgroundUpdate};

/// Longest cleaned description kept from a hook or snapshot, in characters.
pub const MAX_LABEL_CHARS: usize = 160;
/// Active agents or monitors per kind. Shell bursts have a separate budget.
pub const MAX_ACTIVE: usize = 64;
pub const MAX_SHELLS: usize = 256;

pub(crate) fn active_limit(kind: BackgroundKind) -> usize {
    if kind == BackgroundKind::Shell {
        MAX_SHELLS
    } else {
        MAX_ACTIVE
    }
}
/// Ended task ids remembered per session, so late starts stay dead.
const MAX_ENDED: usize = 256;
/// Longest task id accepted (Claude Code shell/monitor ids and agent ids).
const MAX_ID: usize = 64;

/// `id` is a plain identifier (letters, digits, `-`, `_`), never a path or
/// arbitrary text from the model.
pub fn is_task_id(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= MAX_ID
        && id
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// One line of display text: whitespace runs collapse to one space, control
/// characters go, the text is cut to [`MAX_LABEL_CHARS`] characters. `None`
/// when nothing printable is left.
pub fn clean_label(text: &str) -> Option<String> {
    let mut out = String::new();
    let mut count = 0usize;
    let mut cut = false;
    for word in text.split_whitespace() {
        let cleaned: String = word.chars().filter(|c| !c.is_control()).collect();
        if cleaned.is_empty() {
            continue;
        }
        if !out.is_empty() {
            if count >= MAX_LABEL_CHARS {
                cut = true;
                break;
            }
            out.push(' ');
            count += 1;
        }
        for ch in cleaned.chars() {
            if count >= MAX_LABEL_CHARS {
                cut = true;
                break;
            }
            out.push(ch);
            count += 1;
        }
        if cut {
            break;
        }
    }
    if out.is_empty() {
        return None;
    }
    if cut {
        if count >= MAX_LABEL_CHARS {
            out.pop();
        }
        out.push('…');
    }
    Some(out)
}

/// One active background task.
#[derive(Debug, Clone)]
pub struct Task {
    id: String,
    kind: BackgroundKind,
    description: Option<String>,
    agent_type: Option<String>,
    /// A shell notification is for one tool invocation, even if a task id
    /// was subsequently reused. Snapshot-only tasks have no call id.
    call: Option<String>,
    /// When the hub first saw the task: the elapsed time shown.
    started: Instant,
    /// The hook's clock of the event that first showed the task; fences stale
    /// events and snapshots.
    started_ms: u64,
    /// The hook's clock of the newest metadata (description/type) applied.
    meta_ms: u64,
    /// Creation order among tasks first seen at the same instant.
    order: u64,
}

/// What the status message shows for one task, at a given instant.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskView {
    pub kind: BackgroundKind,
    pub label: String,
    pub elapsed: Duration,
}

impl Task {
    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn kind(&self) -> BackgroundKind {
        self.kind
    }

    pub fn description(&self) -> Option<&str> {
        self.description.as_deref()
    }

    pub fn agent_type(&self) -> Option<&str> {
        self.agent_type.as_deref()
    }

    pub fn order(&self) -> u64 {
        self.order
    }

    /// Its view now, or with a description/type filled from the parent's
    /// transcript index when the task itself carried none.
    pub fn view(&self, now: Instant) -> TaskView {
        self.view_with(now, None, None)
    }

    pub fn view_with(
        &self,
        now: Instant,
        description_hint: Option<&str>,
        agent_type_hint: Option<&str>,
    ) -> TaskView {
        let description = self
            .description
            .clone()
            .or_else(|| description_hint.and_then(clean_label));
        let agent_type = self
            .agent_type
            .clone()
            .or_else(|| agent_type_hint.and_then(clean_label));
        TaskView {
            kind: self.kind,
            label: task_label(self.kind, description.as_deref(), agent_type.as_deref()),
            elapsed: now.saturating_duration_since(self.started),
        }
    }
}

/// `Explore: description`, a plain description, or the kind's name.
fn task_label(kind: BackgroundKind, description: Option<&str>, agent_type: Option<&str>) -> String {
    let fallback = match kind {
        BackgroundKind::Shell => "Shell",
        BackgroundKind::Monitor => "Monitor",
        BackgroundKind::Agent => "Agent",
        BackgroundKind::Other => "Task",
    };
    match (kind, description, agent_type) {
        (BackgroundKind::Agent, Some(description), Some(agent_type)) => {
            format!("{agent_type}: {description}")
        }
        (BackgroundKind::Agent, None, Some(agent_type)) => agent_type.to_owned(),
        (_, Some(description), _) => description.to_owned(),
        (_, None, Some(agent_type)) => agent_type.to_owned(),
        (_, None, None) => fallback.to_owned(),
    }
}

#[derive(Debug, Clone)]
struct Ended {
    id: String,
    at_ms: u64,
}

/// The minimal proof of a launch kept over hub restarts. A saved launch
/// alone is not evidence that a command still runs.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct ShellRun {
    id: String,
    call: String,
    description: Option<String>,
    at_ms: u64,
}

fn valid_call(id: &str) -> bool {
    !id.is_empty()
        && id.len() <= 256
        && id
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-'))
}

/// The background tasks of one session, in arrival order of their starts.
#[derive(Debug, Default)]
pub struct Tasks {
    active: Vec<Task>,
    ended: VecDeque<Ended>,
    // Keep the first observation time. A replay must not make an old exit
    // look newer than a later snapshot reusing the task id.
    finished_shells: VecDeque<(String, String, u64)>,
    /// Persisted launches being matched to their transcript after restart.
    /// They are not shown until confirmed.
    unconfirmed: Vec<ShellRun>,
    seen_snapshot: Option<u64>,
    next_order: u64,
}

impl Tasks {
    pub(crate) fn restoring(saved: &[ShellRun]) -> Self {
        Self {
            unconfirmed: saved
                .iter()
                .take(MAX_SHELLS)
                .filter(|s| is_task_id(&s.id) && valid_call(&s.call))
                .cloned()
                .collect(),
            ..Self::default()
        }
    }

    pub fn active(&self) -> &[Task] {
        &self.active
    }

    pub fn is_empty(&self) -> bool {
        self.active.is_empty()
    }

    /// A fast process can exit before the async launch hook even starts.
    /// The pair, unlike two observations of the clock, orders that race.
    pub(crate) fn tool_result(
        &mut self,
        call: &str,
        change: &BackgroundUpdate,
        at_ms: u64,
        now: Instant,
    ) {
        let BackgroundUpdate::Start { task } = change else {
            self.update(change, at_ms, now);
            return;
        };
        if task.kind != BackgroundKind::Shell || !valid_call(call) {
            self.update(change, at_ms, now);
            return;
        }
        if let Some((_, _, finished_at)) = self
            .finished_shells
            .iter()
            .find(|(id, c, _)| id == &task.id && c == call)
        {
            // The snapshot may have reached us before the launch hook.
            // Only a snapshot between this launch and its first observed
            // exit can be reconciled here. A later one is a different run.
            if self
                .seen_snapshot
                .is_some_and(|at| at >= at_ms && at <= *finished_at)
                && self.active.iter().any(|a| {
                    a.id == task.id
                        && a.kind == BackgroundKind::Shell
                        && a.call.is_none()
                        && a.started_ms >= at_ms
                })
            {
                self.end(&task.id, *finished_at);
            }
            return;
        }
        if self.seen_snapshot.is_some_and(|at| at > at_ms)
            && !self.active.iter().any(|a| a.id == task.id)
        {
            return;
        }
        if self
            .unconfirmed
            .iter()
            .any(|s| s.id == task.id && s.call != call && s.at_ms >= at_ms)
        {
            return;
        }
        self.unconfirmed.retain(|s| s.id != task.id);
        if let Some(pos) = self.active.iter().position(|a| a.id == task.id) {
            let old = &self.active[pos];
            if old.kind != BackgroundKind::Shell {
                return;
            }
            if old.call.as_deref().is_some_and(|c| c != call) {
                if old.started_ms >= at_ms {
                    return;
                }
                self.active.remove(pos);
            }
        }
        self.start_task(task, at_ms, now);
        if let Some(active) = self.active.iter_mut().find(|a| a.id == task.id) {
            active.call = Some(call.to_owned());
        }
    }

    pub(crate) fn saved_shells(&self) -> Vec<ShellRun> {
        self.unconfirmed
            .iter()
            .cloned()
            .chain(self.active.iter().filter_map(|task| {
                let call = task.call.clone()?;
                Some(ShellRun {
                    id: task.id.clone(),
                    call,
                    description: task.description.clone(),
                    at_ms: task.started_ms,
                })
            }))
            .take(MAX_SHELLS)
            .collect()
    }

    /// The agent sends only confirmed terminal pairs. It also reports
    /// unmatched launches, used solely to recover known runs after a restart.
    /// A missing record (compaction, rotation or a partial read) ends nothing.
    pub(crate) fn observe_shells(
        &mut self,
        live: &[(String, String)],
        finished: Vec<(String, String)>,
        at_ms: u64,
        now: Instant,
    ) {
        for (id, call) in finished.into_iter().take(MAX_ENDED) {
            if !is_task_id(&id) || !valid_call(&call) {
                continue;
            }
            let matches = |run: &ShellRun| run.id == id && run.call == call;
            let pending = self.unconfirmed.iter().any(matches);
            self.unconfirmed.retain(|run| !matches(run));
            let count = self.active.len();
            self.active.retain(|task| {
                task.id != id
                    || task.kind != BackgroundKind::Shell
                    || task.call.as_deref() != Some(call.as_str())
            });
            if pending || count != self.active.len() {
                self.remember_ended(&id, at_ms);
            }
            if !self
                .finished_shells
                .iter()
                .any(|(task, tool, _)| task == &id && tool == &call)
            {
                if self.finished_shells.len() == MAX_ENDED {
                    self.finished_shells.pop_front();
                }
                self.finished_shells.push_back((id, call, at_ms));
            }
        }
        for (id, call) in live.iter().take(MAX_SHELLS) {
            if !is_task_id(id) || !valid_call(call) {
                continue;
            }
            if let Some(pos) = self
                .unconfirmed
                .iter()
                .position(|s| &s.id == id && &s.call == call)
            {
                let run = self.unconfirmed.remove(pos);
                let task = BackgroundTask {
                    id: run.id,
                    kind: BackgroundKind::Shell,
                    description: run.description,
                    agent_type: None,
                };
                self.tool_result(call, &BackgroundUpdate::Start { task }, run.at_ms, now);
            }
            if let Some(task) = self
                .active
                .iter_mut()
                .find(|t| t.kind == BackgroundKind::Shell && &t.id == id && t.call.is_none())
            {
                task.call = Some(call.clone());
            }
        }
    }

    /// A `PostToolUse` change. `at_ms` is the hook's wall clock.
    pub fn update(&mut self, update: &BackgroundUpdate, at_ms: u64, now: Instant) {
        match update {
            BackgroundUpdate::Start { task } => self.start_task(task, at_ms, now),
            BackgroundUpdate::End { task_id } => self.end(task_id, at_ms),
            BackgroundUpdate::Agent {
                agent_id,
                agent_type,
                description,
                background,
            } => self.agent_update(
                agent_id,
                agent_type.as_deref(),
                description.as_deref(),
                *background,
                at_ms,
                now,
            ),
        }
    }

    /// A background shell, monitor or agent launched.
    pub fn start(&mut self, task: &BackgroundTask, at_ms: u64, now: Instant) {
        self.start_task(task, at_ms, now);
    }

    fn start_task(&mut self, task: &BackgroundTask, at_ms: u64, now: Instant) {
        if !is_task_id(&task.id) || task.kind == BackgroundKind::Other {
            return;
        }
        let description = task.description.as_deref().and_then(clean_label);
        let agent_type = if task.kind == BackgroundKind::Agent {
            task.agent_type.as_deref().and_then(clean_label)
        } else {
            None
        };
        self.upsert(
            task.id.as_str(),
            task.kind,
            description,
            agent_type,
            at_ms,
            now,
        );
    }

    /// A typed `SubagentStart` hook.
    pub fn agent_start(&mut self, agent_id: &str, agent_type: &str, at_ms: u64, now: Instant) {
        if !is_task_id(agent_id) {
            return;
        }
        let agent_type = clean_label(agent_type);
        self.upsert(
            agent_id,
            BackgroundKind::Agent,
            None,
            agent_type,
            at_ms,
            now,
        );
    }

    /// The `Agent` tool result named its subagent. Only a background launch
    /// (`background`) opens the entry; a foreground one only fills in a
    /// task `SubagentStart` already opened, so a stop that raced it cannot
    /// be undone.
    fn agent_update(
        &mut self,
        agent_id: &str,
        agent_type: Option<&str>,
        description: Option<&str>,
        background: bool,
        at_ms: u64,
        now: Instant,
    ) {
        if !is_task_id(agent_id) {
            return;
        }
        let description = description.and_then(clean_label);
        let agent_type = agent_type.and_then(clean_label);
        if let Some(task) = self.active.iter_mut().find(|task| task.id == agent_id) {
            if at_ms >= task.meta_ms {
                if description.is_some() {
                    task.description = description;
                }
                if agent_type.is_some() {
                    task.agent_type = agent_type;
                }
                task.meta_ms = task.meta_ms.max(at_ms);
            } else {
                if task.description.is_none() {
                    task.description = description;
                }
                if task.agent_type.is_none() {
                    task.agent_type = agent_type;
                }
            }
            return;
        }
        if background {
            self.upsert(
                agent_id,
                BackgroundKind::Agent,
                description,
                agent_type,
                at_ms,
                now,
            );
        }
    }

    /// `TaskStop` or a shell kill named `id`; or a `SubagentStop` for it.
    pub fn end(&mut self, id: &str, at_ms: u64) {
        if !is_task_id(id) {
            return;
        }
        self.unconfirmed.retain(|s| s.id != id || s.at_ms > at_ms);
        if let Some(position) = self.active.iter().position(|task| task.id == id) {
            // A stop older than the start it raced is from an earlier life
            // of the id and must not end the newer task.
            if self.active[position].started_ms > at_ms {
                return;
            }
            self.active.remove(position);
        }
        self.remember_ended(id, at_ms);
    }

    /// The authoritative running list from a `Stop`/`SubagentStop` hook at
    /// `at_ms`. `stopping` is the subagent of a `SubagentStop`, which the
    /// snapshot can still list as running; it is left to [`Self::end`].
    pub fn snapshot(
        &mut self,
        tasks: &[BackgroundTask],
        at_ms: u64,
        now: Instant,
        stopping: Option<&str>,
    ) {
        if self.seen_snapshot.is_some_and(|seen| at_ms < seen) {
            return;
        }
        self.seen_snapshot = Some(at_ms);
        let mut listed: Vec<&BackgroundTask> = Vec::new();
        for task in tasks {
            if !is_task_id(&task.id)
                || task.kind == BackgroundKind::Other
                || stopping == Some(task.id.as_str())
            {
                continue;
            }
            if self
                .ended
                .iter()
                .any(|ended| ended.id == task.id && ended.at_ms >= at_ms)
            {
                continue;
            }
            if !listed.iter().any(|other| other.id == task.id) {
                listed.push(task);
            }
        }
        self.unconfirmed.retain(|run| {
            run.at_ms > at_ms
                || listed
                    .iter()
                    .any(|t| t.kind == BackgroundKind::Shell && t.id == run.id)
        });
        let gone: Vec<String> = self
            .active
            .iter()
            .filter(|task| {
                task.started_ms <= at_ms
                    && stopping != Some(task.id.as_str())
                    && !listed.iter().any(|other| other.id == task.id)
            })
            .map(|task| task.id.clone())
            .collect();
        for id in gone {
            self.active.retain(|task| task.id != id);
            self.remember_ended(&id, at_ms);
        }
        for task in &listed {
            // A snapshot older than a task's own start cannot describe that
            // newer instance of the id.
            if self
                .active
                .iter()
                .any(|active| active.id == task.id && active.started_ms > at_ms)
            {
                continue;
            }
            let description = task.description.as_deref().and_then(clean_label);
            let agent_type = if task.kind == BackgroundKind::Agent {
                task.agent_type.as_deref().and_then(clean_label)
            } else {
                None
            };
            // A task the snapshot shows running after an older stop of the
            // same id (a resumed agent) is alive again.
            self.forget_ended(task.id.as_str(), at_ms);
            self.upsert(
                task.id.as_str(),
                task.kind,
                description,
                agent_type,
                at_ms,
                now,
            );
            if task.kind == BackgroundKind::Shell
                && let Some(index) = self
                    .unconfirmed
                    .iter()
                    .position(|s| s.id == task.id && s.at_ms <= at_ms)
                && let Some(active) = self
                    .active
                    .iter_mut()
                    .find(|t| t.id == task.id && t.kind == task.kind)
            {
                active.call = Some(self.unconfirmed.remove(index).call);
            }
        }
    }

    fn upsert(
        &mut self,
        id: &str,
        kind: BackgroundKind,
        description: Option<String>,
        agent_type: Option<String>,
        at_ms: u64,
        now: Instant,
    ) {
        if let Some(task) = self.active.iter_mut().find(|task| task.id == id) {
            if description.is_some() || agent_type.is_some() {
                if at_ms >= task.meta_ms {
                    if description.is_some() {
                        task.description = description;
                    }
                    if agent_type.is_some() {
                        task.agent_type = agent_type;
                    }
                    task.meta_ms = task.meta_ms.max(at_ms);
                } else {
                    if task.description.is_none() {
                        task.description = description;
                    }
                    if task.agent_type.is_none() {
                        task.agent_type = agent_type;
                    }
                }
            }
            task.started_ms = task.started_ms.min(at_ms);
            return;
        }
        if self
            .ended
            .iter()
            .any(|ended| ended.id == id && ended.at_ms >= at_ms)
        {
            return;
        }
        self.forget_ended(id, at_ms);
        if self.active.iter().filter(|task| task.kind == kind).count() >= active_limit(kind) {
            return;
        }
        self.next_order = self.next_order.wrapping_add(1);
        self.active.push(Task {
            id: id.to_owned(),
            kind,
            description,
            agent_type,
            call: None,
            started: now,
            started_ms: at_ms,
            meta_ms: at_ms,
            order: self.next_order,
        });
    }

    fn remember_ended(&mut self, id: &str, at_ms: u64) {
        if let Some(ended) = self.ended.iter_mut().find(|ended| ended.id == id) {
            ended.at_ms = ended.at_ms.max(at_ms);
            return;
        }
        while self.ended.len() >= MAX_ENDED {
            self.ended.pop_front();
        }
        self.ended.push_back(Ended {
            id: id.to_owned(),
            at_ms,
        });
    }

    /// Forgets a stop of `id` older than `at_ms`: a snapshot showed the id
    /// running again.
    fn forget_ended(&mut self, id: &str, at_ms: u64) {
        self.ended
            .retain(|ended| ended.id != id || ended.at_ms >= at_ms);
    }

    /// A complete app-server backgroundTerminals/list (all pages).
    /// It says nothing about agents, monitors or ordinary foreground tools.
    pub(crate) fn shell_snapshot(&mut self, tasks: &[BackgroundTask], now: Instant) {
        let shell = |t: &BackgroundTask| t.kind == BackgroundKind::Shell && is_task_id(&t.id);
        self.active.retain(|a| {
            a.kind != BackgroundKind::Shell || tasks.iter().any(|t| shell(t) && t.id == a.id)
        });
        for task in tasks.iter().filter(|t| shell(t)).take(MAX_SHELLS) {
            if !self
                .active
                .iter()
                .any(|a| a.id == task.id && a.kind != BackgroundKind::Shell)
            {
                self.start_task(task, crate::wire::wall_ms(), now);
            }
        }
    }

    /// The next instant the displayed seconds of any active task change.
    pub fn next_change(&self, now: Instant) -> Option<Instant> {
        self.active
            .iter()
            .map(|task| {
                let elapsed = now.saturating_duration_since(task.started).as_secs();
                task.started + Duration::from_secs(elapsed.saturating_add(1))
            })
            .min()
    }

    /// Views of the active tasks at `now`, in a stable order.
    pub fn views(&self, now: Instant) -> Vec<TaskView> {
        let mut tasks: Vec<&Task> = self.active.iter().collect();
        tasks.sort_by_key(|task| (task.started_ms, task.order));
        tasks.into_iter().map(|task| task.view(now)).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::wire::BackgroundKind::{Agent, Monitor, Shell};
    use std::time::Duration;

    fn task(id: &str, kind: BackgroundKind, description: &str) -> BackgroundTask {
        BackgroundTask {
            id: id.into(),
            kind,
            description: Some(description.into()),
            agent_type: None,
        }
    }

    fn report(tasks: Vec<BackgroundTask>) -> Vec<BackgroundTask> {
        tasks
    }

    fn now() -> Instant {
        Instant::now()
    }

    #[test]
    fn labels_are_cleaned_capped_and_fall_back_to_the_kind() {
        assert_eq!(clean_label("  a\n b\t c  "), Some("a b c".into()));
        assert_eq!(clean_label("\u{1}\u{7}"), None);
        assert_eq!(
            clean_label(&"x".repeat(500)).unwrap().chars().count(),
            MAX_LABEL_CHARS
        );
        let bare = task("t1", Shell, "");
        let views = {
            let mut tasks = Tasks::default();
            let at = now();
            tasks.start(&bare, 1, at);
            tasks.views(at)
        };
        assert_eq!(views[0].label, "Shell");
    }

    #[test]
    fn each_kind_starts_and_ends_and_finished_ones_disappear() {
        let mut tasks = Tasks::default();
        let at = now();
        tasks.start(&task("s1", Shell, "cargo test"), 10, at);
        tasks.update(
            &BackgroundUpdate::Start {
                task: task("m1", Monitor, "Watching CI"),
            },
            11,
            at,
        );
        tasks.agent_start("a1", "Explore", 12, at);
        let views = tasks.views(at);
        assert_eq!(
            views
                .iter()
                .map(|view| view.label.as_str())
                .collect::<Vec<_>>(),
            ["cargo test", "Watching CI", "Explore"]
        );
        tasks.end("s1", 20);
        tasks.end("m1", 21);
        tasks.end("a1", 22);
        assert!(tasks.is_empty());
        // Repeated ends and ends of unknown ids change nothing.
        tasks.end("s1", 23);
        tasks.end("unknown", 24);
        assert!(tasks.is_empty());
    }

    #[test]
    fn a_start_after_its_end_does_not_resurrect_the_task() {
        let mut tasks = Tasks::default();
        let at = now();
        tasks.end("s1", 100);
        tasks.start(&task("s1", Shell, "late"), 99, at);
        assert!(tasks.is_empty());
        // A new life after the end is shown (a resumed agent keeps its id).
        tasks.agent_start("a1", "Explore", 200, at);
        tasks.end("a1", 300);
        tasks.agent_start("a1", "Explore", 400, at);
        assert_eq!(tasks.active().len(), 1);
    }

    #[test]
    fn a_stale_snapshot_cannot_resurrect_or_kill_newer_tasks() {
        let mut tasks = Tasks::default();
        let at = now();
        tasks.start(&task("s1", Shell, "one"), 100, at);
        tasks.start(&task("s2", Shell, "two"), 110, at);
        // A snapshot taken when only s1 ran ends s2? No: s2 started after it.
        tasks.snapshot(&report(vec![task("s1", Shell, "one")]), 105, at, None);
        assert_eq!(
            tasks.active().iter().map(Task::id).collect::<Vec<_>>(),
            ["s1", "s2"]
        );
        // A newer snapshot ends what it does not list.
        tasks.snapshot(&report(vec![task("s2", Shell, "two")]), 120, at, None);
        assert_eq!(
            tasks.active().iter().map(Task::id).collect::<Vec<_>>(),
            ["s2"]
        );
        // An older snapshot arriving late changes nothing.
        tasks.snapshot(&report(vec![task("s1", Shell, "one")]), 115, at, None);
        assert_eq!(
            tasks.active().iter().map(Task::id).collect::<Vec<_>>(),
            ["s2"]
        );
    }

    #[test]
    fn a_stop_older_than_a_newer_start_is_ignored() {
        let mut tasks = Tasks::default();
        let at = now();
        tasks.start(&task("s1", Shell, "new"), 200, at);
        tasks.end("s1", 100);
        assert_eq!(tasks.active().len(), 1);
    }

    #[test]
    fn a_stopping_subagent_is_not_kept_by_its_own_snapshot() {
        let mut tasks = Tasks::default();
        let at = now();
        tasks.agent_start("a1", "Explore", 10, at);
        tasks.snapshot(
            &report(vec![task("a1", Agent, "self"), task("s1", Shell, "shell")]),
            20,
            at,
            Some("a1"),
        );
        tasks.end("a1", 20);
        assert_eq!(
            tasks.active().iter().map(Task::id).collect::<Vec<_>>(),
            ["s1"]
        );
    }

    #[test]
    fn a_snapshot_older_than_the_start_does_not_touch_the_task() {
        let mut tasks = Tasks::default();
        let at = now();
        tasks.start(&task("s1", Shell, "new"), 200, at);
        tasks.snapshot(&report(vec![task("s1", Shell, "old")]), 150, at, None);
        let views = tasks.views(at);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].label, "new");
    }

    #[test]
    fn an_agent_result_fills_or_opens_only_its_own_entry() {
        let mut tasks = Tasks::default();
        let at = now();
        let mut call = task("a1", Agent, "research");
        call.agent_type = Some("Explore".into());
        tasks.update(
            &BackgroundUpdate::Agent {
                agent_id: "a1".into(),
                agent_type: call.agent_type.clone(),
                description: call.description.clone(),
                background: true,
            },
            10,
            at,
        );
        assert_eq!(tasks.views(at)[0].label, "Explore: research");
        // A foreground call never opens an entry (SubagentStart does), but
        // fills the description of one it already has.
        tasks.agent_start("a2", "Review", 11, at);
        tasks.update(
            &BackgroundUpdate::Agent {
                agent_id: "a2".into(),
                agent_type: None,
                description: Some("review changes".into()),
                background: false,
            },
            12,
            at,
        );
        assert_eq!(tasks.views(at)[1].label, "Review: review changes");
        tasks.update(
            &BackgroundUpdate::Agent {
                agent_id: "a3".into(),
                agent_type: Some("Explore".into()),
                description: Some("ghost".into()),
                background: false,
            },
            13,
            at,
        );
        assert_eq!(tasks.active().len(), 2);
    }

    #[test]
    fn snapshots_restore_tasks_with_descriptions_and_ignore_bad_ids() {
        let mut tasks = Tasks::default();
        let at = now();
        let mut bad = task("../secret", Shell, "no");
        bad.id = "../secret".into();
        let mut sub = task("a1", Agent, "research");
        sub.agent_type = Some("Explore".into());
        tasks.snapshot(
            &report(vec![
                task("s1", Shell, "cargo test"),
                bad,
                sub,
                task("other", BackgroundKind::Other, "x"),
            ]),
            50,
            at,
            None,
        );
        assert_eq!(
            tasks
                .views(at)
                .iter()
                .map(|v| v.label.as_str())
                .collect::<Vec<_>>(),
            ["cargo test", "Explore: research"]
        );
    }

    #[test]
    fn elapsed_time_and_next_change_follow_the_task_start() {
        let mut tasks = Tasks::default();
        let at = now();
        tasks.start(&task("s1", Shell, "long"), 1, at);
        assert_eq!(
            tasks.views(at + Duration::from_secs(42))[0].elapsed,
            Duration::from_secs(42)
        );
        assert_eq!(tasks.next_change(at), Some(at + Duration::from_secs(1)));
        assert_eq!(
            tasks.next_change(at + Duration::from_millis(1500)),
            Some(at + Duration::from_secs(2))
        );
    }

    #[test]
    fn a_full_shell_section_cannot_starve_other_kinds_or_its_replacement() {
        let mut tasks = Tasks::default();
        let at = now();
        for n in 0..MAX_SHELLS {
            tasks.start(&task(&format!("t{n}"), Shell, "one"), 1, at);
        }
        tasks.agent_start("agent", "Test", 2, at);
        tasks.start(&task("monitor", Monitor, "watch"), 2, at);
        assert_eq!(tasks.active().len(), MAX_SHELLS + 2);
        tasks.snapshot(&[task("new", Shell, "replacement")], 3, at, None);
        assert_eq!(tasks.active()[0].id(), "new");
    }

    #[test]
    fn a_delayed_launch_can_prove_the_exit_of_a_snapshot_only_shell() {
        let now = now();
        let launch = BackgroundUpdate::Start {
            task: task("s", Shell, "one"),
        };
        let exit = || vec![("s".to_owned(), "c".to_owned())];
        let mut tasks = Tasks::default();
        tasks.snapshot(&[task("s", Shell, "one")], 20, now, None);
        tasks.observe_shells(&[], exit(), 30, now);
        assert_eq!(
            tasks.active().len(),
            1,
            "id alone cannot identify the launch"
        );
        tasks.tool_result("c", &launch, 10, now);
        assert!(tasks.is_empty());
        tasks.snapshot(&[task("s", Shell, "new")], 40, now, None);
        tasks.observe_shells(&[], exit(), 50, now);
        tasks.tool_result("c", &launch, 10, now);
        assert_eq!(
            tasks.views(now)[0].label,
            "new",
            "a repeated exit cannot advance its clock"
        );
    }

    #[test]
    fn old_shell_completion_does_not_remove_a_new_snapshot_generation() {
        let mut tasks = Tasks::default();
        let now = now();
        let run = |call: &str| ("s".to_owned(), call.to_owned());
        let change = BackgroundUpdate::Start {
            task: task("s", Shell, "one"),
        };
        tasks.tool_result("old", &change, 1, now);
        tasks.observe_shells(&[], vec![run("old")], 2, now);
        tasks.snapshot(&[task("s", Shell, "late")], 1, now, None);
        assert!(tasks.is_empty());
        tasks.snapshot(&[task("s", Shell, "two")], 3, now, None);
        tasks.observe_shells(&[], vec![run("old")], 4, now);
        assert_eq!(tasks.views(now)[0].label, "two");
        tasks.observe_shells(&[run("new")], vec![], 5, now);
        tasks.observe_shells(&[], vec![run("new")], 6, now);
        assert!(tasks.is_empty());
    }

    #[test]
    fn active_tasks_are_bounded() {
        let mut tasks = Tasks::default();
        let at = now();
        for index in 0..MAX_SHELLS + 5 {
            tasks.start(
                &task(&format!("t{index}"), Shell, "x"),
                index as u64 + 1,
                at,
            );
        }
        assert_eq!(tasks.active().len(), MAX_SHELLS);
    }
}
