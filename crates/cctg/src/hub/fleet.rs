//! The neutral fleet event bus (TASK-099).
//!
//! After every iteration of its loop the slots actor builds a [`Projection`]
//! of what a frontend may see (slots that are not archived, their current
//! sessions with descriptors of their children, permission prompts and
//! questions) and hands it to its [`Bus`]. The bus compares it with the one
//! before; every difference is one [`Event`] with the whole new value, under
//! the bus's own epoch and sequence number. A bounded ring keeps the last
//! events for a frontend that comes back with a [`Cursor`]; a
//! `tokio::sync::broadcast` carries them live. Nothing here waits: a slow
//! reader lags and is told to start again ([`Resync`]), the actor never
//! waits on it. Telegram's pacing and barriers do not apply to this stream.
//!
//! Pure apart from the broadcast channel; no Telegram id goes in.

use std::collections::{BTreeMap, HashMap, VecDeque};
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::broadcast::{self, error::RecvError, error::TryRecvError};
use tokio::sync::oneshot;
use tokio::time::Instant;

use super::chat::Chat;
use super::permissions::{self, Prompt, Prompts};
use super::questions::{self, Ask, Asks};
use super::registry::{self, Registry, SessionEntry, SlotId, SlotState};
use super::status::Activity;
use crate::fleet::{
    Answer, Behavior, Body, Child, ChildKind, Compacting, Cursor, Domain, Event, InteractionKey,
    InteractionState, InteractionView, MetricsView, Question, QuestionOption, Resync, SecondWindow,
    SessionKind, SessionView, SlotPhase, SlotView, Snapshot, ToolRun,
};
use crate::wire;

/// Events kept for replay (TASK-099 Q2; TASK-101 tunes it by [`Rate`]).
pub const RING: usize = 1024;

/// What the projection reads, borrowed from the slots actor.
pub struct Inputs<'a> {
    pub registry: &'a Registry,
    pub prompts: &'a Prompts,
    pub questions: &'a Asks,
    pub activity: &'a HashMap<String, Activity>,
    /// Session -> `auto` of a compaction that runs (done and settled are
    /// not here).
    pub compacting: HashMap<&'a str, Option<bool>>,
    /// Session -> the summary line of its last ended compaction, exactly
    /// as the topic got it (TASK-112).
    pub compacted: &'a HashMap<String, String>,
    /// `Slots::started_agents`: agent id -> (owner session, until).
    pub started_agents: &'a HashMap<String, (String, Instant)>,
    pub now: Instant,
}

/// What a frontend may see now, keyed for comparison.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Projection {
    slots: BTreeMap<u32, SlotView>,
    sessions: BTreeMap<String, SessionView>,
    interactions: BTreeMap<InteractionKey, Arc<InteractionView>>,
}

static EMPTY: Projection = Projection {
    slots: BTreeMap::new(),
    sessions: BTreeMap::new(),
    interactions: BTreeMap::new(),
};

impl Projection {
    /// Visible current sessions only; child views are never separate topics.
    pub(super) fn roots_for(&self, viewer: Viewer) -> impl Iterator<Item = &str> {
        self.slots.values().filter_map(move |slot| {
            let id = slot.current_session.as_deref()?;
            (sees(viewer, Some(slot.slot)) && self.sessions.get(id)?.slot == slot.slot)
                .then_some(id)
        })
    }

    /// What `viewer` sees of it, as of `cursor`.
    pub fn snapshot_for(&self, viewer: Viewer, cursor: Cursor) -> Snapshot {
        Snapshot {
            cursor,
            slots: self
                .slots
                .values()
                .filter(|slot| sees(viewer, Some(slot.slot)))
                .cloned()
                .collect(),
            sessions: self
                .sessions
                .values()
                .filter(|session| sees(viewer, Some(session.slot)))
                .cloned()
                .collect(),
            interactions: self
                .interactions
                .values()
                .filter(|view| sees(viewer, Some(view.slot)))
                .map(|view| (**view).clone())
                .collect(),
        }
    }
}

/// The projection of `inputs`. `prev` lends unchanged prompt views, `epoch`
/// goes into the interaction keys.
pub fn project(inputs: &Inputs, prev: &Projection, epoch: u64) -> Projection {
    let registry = inputs.registry;
    let mut next = Projection::default();
    for (index, slot) in registry.slots.iter().enumerate() {
        if slot.archived {
            continue;
        }
        let Ok(number) = u32::try_from(index) else {
            continue;
        };
        let current = slot
            .current_session
            .as_ref()
            .filter(|id| registry.sessions.contains_key(id.as_str()))
            .cloned();
        next.slots.insert(
            number,
            SlotView {
                slot: number,
                host: slot.host.clone(),
                folder: slot.folder_name.clone(),
                ordinal: slot.ordinal,
                current_session: current.clone(),
                state: slot_phase(registry.state(SlotId(index))),
                domain: slot_domain(registry, slot),
            },
        );
        if let Some(id) = current
            && let Some(entry) = registry.sessions.get(&id)
        {
            let view = session_view(inputs, &id, entry, number);
            next.sessions.insert(id, view);
        }
    }
    add_children(inputs, &mut next.sessions);
    for (n, prompt) in inputs.prompts.iter() {
        let Some(slot) = shown_slot(registry, &prompt.session) else {
            continue;
        };
        let key = InteractionKey(format!("p{n}.{epoch:016x}"));
        let state = prompt_state(prompt);
        let view = match prev.interactions.get(&key) {
            Some(known) if known.state == state && known.slot == slot => Arc::clone(known),
            _ => Arc::new(prompt_view(key.clone(), prompt, slot, state)),
        };
        next.interactions.insert(key, view);
    }
    for (n, ask) in inputs.questions.iter() {
        let Some(slot) = shown_slot(registry, &ask.session) else {
            continue;
        };
        let key = InteractionKey(format!("q{n}.{epoch:016x}"));
        let view = question_view(key.clone(), ask, slot);
        next.interactions.insert(key, Arc::new(view));
    }
    next
}

fn slot_phase(state: SlotState) -> SlotPhase {
    match state {
        SlotState::Alive => SlotPhase::Alive,
        SlotState::Dead => SlotPhase::Dead,
        SlotState::Waiting => SlotPhase::Waiting,
        SlotState::NoChannel => SlotPhase::NoChannel,
    }
}

/// The slot's fleet domain (TASK-112): the forum of its first group view by
/// the views' own order. `primary_view` is NOT used: it is private-first
/// and would move a forum slot with a private mirror into "Личка". The key
/// is the group's local registry number (stable across restarts: groups are
/// never removed, a left group returns to its place), never a chat id; the
/// title is the forum's human name. A slot with only private views is the
/// private domain (`title: None`, shown as "Личка").
fn slot_domain(registry: &Registry, slot: &registry::Slot) -> Option<Domain> {
    for view in &slot.views {
        if let Chat::Group(group) = view.chat {
            return Some(Domain {
                key: format!("g{}", registry.group_number(group).unwrap_or(0)),
                title: Some(registry.group_title(group)),
            });
        }
    }
    (!slot.views.is_empty()).then(|| Domain {
        key: "private".into(),
        title: None,
    })
}

fn session_view(inputs: &Inputs, id: &str, entry: &SessionEntry, slot: u32) -> SessionView {
    let activity = inputs.activity.get(id);
    SessionView {
        id: id.to_owned(),
        slot,
        host: entry.host.clone(),
        kind: match &entry.kind {
            registry::SessionKind::TopLevel => SessionKind::TopLevel,
            registry::SessionKind::Nested { parent } => SessionKind::Nested {
                parent: parent.clone(),
            },
        },
        title: entry.title.clone(),
        ended: entry.ended,
        channel: entry.agent.is_some(),
        waiting: entry.waiting,
        turn: activity.is_some_and(Activity::in_turn),
        interrupt_sent: activity.is_some_and(Activity::interrupt_sent),
        running: activity
            .map(|activity| {
                activity
                    .running()
                    .map(|(id, line)| ToolRun {
                        id: id.to_owned(),
                        line: line.to_owned(),
                    })
                    .collect()
            })
            .unwrap_or_default(),
        compacting: inputs
            .compacting
            .get(id)
            .map(|auto| Compacting { auto: *auto }),
        compacted: inputs.compacted.get(id).cloned(),
        metrics: entry.metrics.as_ref().map(|metrics| {
            // Cache-derived limits (TASK-110) carry `limits_stale: Some(_)`;
            // only `substitute_limits` sets the two fields. The projection
            // always carries the window tag (TASK-112); a link without the
            // `limit_windows` capability gets them stripped at encode
            // (`hub::front`), so an old client never reads a Kimi month as
            // a week (TASK-110 A1).
            MetricsView {
                model: metrics.model.clone(),
                effort: metrics.effort.clone(),
                context: metrics.context,
                five_hour: metrics.five_hour,
                seven_day: metrics.seven_day,
                seven_day_window: metrics.seven_day_window.map(|window| match window {
                    wire::SecondWindow::Month => SecondWindow::Month,
                }),
                limits_stale: metrics.limits_stale,
            }
        }),
        children: Vec::new(),
    }
}

/// Subagents and nested runs of the projected sessions, as descriptors. A
/// subagent runs while its start hook's window lasts (the block's own flag
/// follows Telegram sends and is not used).
fn add_children(inputs: &Inputs, sessions: &mut BTreeMap<String, SessionView>) {
    let registry = inputs.registry;
    // The order the wire carries (TASK-112): running first, finished
    // newest-first by the registry's `seen` sequence ("порядок учёта", not
    // a completion time), then kind and id for determinism. The Vec's
    // order is the whole story: no new wire field, an old client sees the
    // same list in a more sensible order.
    let mut subagent_seen: HashMap<String, u64> = HashMap::new();
    let mut nested_seen: HashMap<String, u64> = HashMap::new();
    for (id, subagent) in &registry.subagents {
        let Some(parent) = sessions.get_mut(&subagent.parent_session) else {
            continue;
        };
        let running = inputs
            .started_agents
            .get(id)
            .is_some_and(|(owner, until)| *owner == subagent.parent_session && inputs.now < *until);
        subagent_seen.insert(id.clone(), subagent.seen);
        parent.children.push(Child {
            id: id.clone(),
            kind: ChildKind::Subagent,
            label: subagent.block.header.clone(),
            running,
        });
    }
    for (id, entry) in &registry.sessions {
        let registry::SessionKind::Nested {
            parent: Some(parent),
        } = &entry.kind
        else {
            continue;
        };
        let Some(parent) = sessions.get_mut(parent) else {
            continue;
        };
        nested_seen.insert(id.clone(), entry.seen);
        parent.children.push(Child {
            id: id.clone(),
            kind: ChildKind::Nested,
            label: entry
                .block
                .as_ref()
                .map(|block| block.header.clone())
                .unwrap_or_default(),
            running: !entry.ended,
        });
    }
    for session in sessions.values_mut() {
        session.children.sort_by(|a, b| {
            let seen = |child: &Child| {
                let map = match child.kind {
                    ChildKind::Subagent => &subagent_seen,
                    ChildKind::Nested => &nested_seen,
                };
                map.get(&child.id).copied().unwrap_or(0)
            };
            (!a.running, std::cmp::Reverse(seen(a)), &a.kind, &a.id).cmp(&(
                !b.running,
                std::cmp::Reverse(seen(b)),
                &b.kind,
                &b.id,
            ))
        });
    }
}

/// The slot an interaction of `session` shows in: a known session with a
/// slot that is not archived.
fn shown_slot(registry: &Registry, session: &str) -> Option<u32> {
    let id = registry.sessions.get(session)?.slot?;
    let slot = registry.slots.get(id.0)?;
    if slot.archived {
        return None;
    }
    u32::try_from(id.0).ok()
}

fn behavior(behavior: wire::Behavior) -> Behavior {
    match behavior {
        wire::Behavior::Allow => Behavior::Allow,
        wire::Behavior::Deny => Behavior::Deny,
    }
}

/// Which book an interaction key names (the `p`/`q` of its format).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InteractionKind {
    Prompt,
    Question,
}

/// The book key and epoch of an interaction key of this hub run
/// (`p<n>.<epoch:016x>` or `q<n>.<epoch:016x>`, the format of [`project`]);
/// `None` for anything else (TASK-107: a frontend's `decide`/`answer`).
pub fn parse_key(key: &InteractionKey) -> Option<(InteractionKind, u64, u64)> {
    let (kind, rest) = match key.0.as_bytes().first()? {
        b'p' => (InteractionKind::Prompt, &key.0[1..]),
        b'q' => (InteractionKind::Question, &key.0[1..]),
        _ => return None,
    };
    let (n, epoch) = rest.split_once('.')?;
    let digits = !n.is_empty() && n.bytes().all(|byte| byte.is_ascii_digit());
    let hex = epoch.len() == 16 && epoch.bytes().all(|byte| byte.is_ascii_hexdigit());
    if !digits || !hex {
        return None;
    }
    Some((kind, n.parse().ok()?, u64::from_str_radix(epoch, 16).ok()?))
}

fn prompt_state(prompt: &Prompt) -> InteractionState {
    match prompt.state {
        permissions::State::Open => InteractionState::Open,
        permissions::State::Selected {
            behavior: chosen, ..
        } => InteractionState::Selected {
            behavior: behavior(chosen),
            by: prompt.decided_by.clone(),
            via: prompt.decided_via.clone(),
        },
        permissions::State::Decided(chosen) => InteractionState::Decided {
            behavior: Some(behavior(chosen)),
            by: prompt.decided_by.clone(),
            via: prompt.decided_via.clone(),
        },
        permissions::State::Closed => InteractionState::Closed,
        permissions::State::Expired => InteractionState::Expired,
    }
}

fn prompt_view(
    key: InteractionKey,
    prompt: &Prompt,
    slot: u32,
    state: InteractionState,
) -> InteractionView {
    InteractionView {
        key,
        session: prompt.session.clone(),
        slot,
        body: Body::Permission {
            tool: prompt.tool_name.clone(),
            description: prompt.description.clone(),
            input_preview: prompt.input_preview.clone(),
            hook: prompt.hook,
        },
        state,
    }
}

fn question_view(key: InteractionKey, ask: &Ask, slot: u32) -> InteractionView {
    InteractionView {
        key,
        session: ask.session.clone(),
        slot,
        body: Body::Question {
            questions: ask
                .questions
                .iter()
                .map(|question| Question {
                    question: question.question.clone(),
                    header: question.header.clone(),
                    multi_select: question.multi_select,
                    options: question
                        .options
                        .iter()
                        .map(|option| QuestionOption {
                            label: option.label.clone(),
                            description: option.description.clone(),
                        })
                        .collect(),
                })
                .collect(),
            step: ask.step,
            answers: ask
                .answers
                .iter()
                .map(|answer| Answer {
                    options: answer.options.clone(),
                    text: answer.text.clone(),
                })
                .collect(),
        },
        state: match ask.state {
            questions::State::Open => InteractionState::Open,
            questions::State::Answered => InteractionState::Answered,
            questions::State::Terminal => InteractionState::Terminal,
            questions::State::Expired => InteractionState::Expired,
            questions::State::Gone => InteractionState::Gone,
            questions::State::Closed => InteractionState::Closed,
        },
    }
}

/// The events from `prev` to `next` with the slot of each entity: slots,
/// then sessions, then interactions.
pub fn diff(prev: &Projection, next: &Projection) -> Vec<(Option<u32>, Event)> {
    let mut events = Vec::new();
    for (key, view) in &next.slots {
        if prev.slots.get(key) != Some(view) {
            events.push((Some(*key), Event::SlotUpsert(view.clone())));
        }
    }
    for key in prev.slots.keys() {
        if !next.slots.contains_key(key) {
            events.push((Some(*key), Event::SlotRemoved { slot: *key }));
        }
    }
    for (id, view) in &next.sessions {
        if prev.sessions.get(id) != Some(view) {
            events.push((
                Some(view.slot),
                Event::SessionUpsert(Box::new(view.clone())),
            ));
        }
    }
    for (id, view) in &prev.sessions {
        if !next.sessions.contains_key(id) {
            events.push((Some(view.slot), Event::SessionRemoved { id: id.clone() }));
        }
    }
    for (key, view) in &next.interactions {
        let changed = prev
            .interactions
            .get(key)
            .is_none_or(|old| !Arc::ptr_eq(old, view) && **old != **view);
        if changed {
            events.push((
                Some(view.slot),
                Event::InteractionUpsert(Box::new((**view).clone())),
            ));
        }
    }
    for (key, view) in &prev.interactions {
        if !next.interactions.contains_key(key) {
            events.push((
                Some(view.slot),
                Event::InteractionRemoved { key: key.clone() },
            ));
        }
    }
    events
}

/// Who reads the stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Viewer {
    /// A hub owner: the whole fleet (TASK-099 Q1).
    Owner,
    /// A team member: nothing yet. Members: later task (TASK-099 Q1); their
    /// rule adds its own field here.
    Member,
}

/// `viewer` sees an entity of `slot`.
pub fn sees(viewer: Viewer, _slot: Option<u32>) -> bool {
    match viewer {
        Viewer::Owner => true,
        Viewer::Member => false,
    }
}

/// One event of the bus. Only `event` goes out.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Envelope {
    pub seq: u64,
    pub slot: Option<u32>,
    pub event: Event,
}

const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(60 * 60);
const MINUTES: u64 = 60;

/// How many events the bus emits (TASK-099 Q2): in total, in the last hour
/// and in its busiest minute.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RateView {
    pub total: u64,
    pub last_hour: u64,
    pub busiest_minute: u64,
}

/// Events per minute over the last hour, kept in minute buckets.
#[derive(Debug)]
pub struct Rate {
    started: Instant,
    total: u64,
    /// `(minute since start, events)`, the minute modulo 60 picks the slot.
    buckets: [(u64, u64); MINUTES as usize],
    next_report: Instant,
}

impl Rate {
    fn new(now: Instant) -> Self {
        Self {
            started: now,
            total: 0,
            buckets: [(0, 0); MINUTES as usize],
            next_report: now + HOUR,
        }
    }

    fn minute(&self, now: Instant) -> u64 {
        now.saturating_duration_since(self.started).as_secs() / MINUTE.as_secs()
    }

    fn record(&mut self, now: Instant, n: u64) {
        if n == 0 {
            return;
        }
        self.total = self.total.saturating_add(n);
        let minute = self.minute(now);
        let Some(bucket) = usize::try_from(minute % MINUTES)
            .ok()
            .and_then(|index| self.buckets.get_mut(index))
        else {
            return;
        };
        if bucket.0 != minute {
            *bucket = (minute, 0);
        }
        bucket.1 = bucket.1.saturating_add(n);
    }

    pub fn view(&self, now: Instant) -> RateView {
        let minute = self.minute(now);
        let recent = || {
            self.buckets
                .iter()
                .filter(move |(at, _)| *at <= minute && minute - *at < MINUTES)
                .map(|(_, count)| *count)
        };
        RateView {
            total: self.total,
            last_hour: recent().sum(),
            busiest_minute: recent().max().unwrap_or(0),
        }
    }

    /// The view once an hour, the first an hour after the start.
    fn report_due(&mut self, now: Instant) -> Option<RateView> {
        if now < self.next_report {
            return None;
        }
        while self.next_report <= now {
            self.next_report += HOUR;
        }
        Some(self.view(now))
    }
}

/// Where an attached reader starts.
#[derive(Debug)]
pub enum Start {
    /// Everything as of the cursor.
    Snapshot(Arc<Projection>),
    /// The events after the reader's cursor, oldest first.
    Replay(Vec<Arc<Envelope>>),
    /// The reader's cursor cannot be continued: everything as of the cursor.
    Resync(Resync, Arc<Projection>),
}

/// A reader attached to the bus: where it starts, the live events after
/// that, and the cursor both meet at.
#[derive(Debug)]
pub struct Attached {
    pub start: Start,
    pub rx: broadcast::Receiver<Arc<Envelope>>,
    pub cursor: Cursor,
}

/// A frontend link asks the actor to attach it.
#[derive(Debug)]
pub struct FleetAsk {
    pub since: Option<Cursor>,
    pub reply: oneshot::Sender<Attached>,
}

/// The event bus of one hub run.
#[derive(Debug)]
pub struct Bus {
    epoch: u64,
    seq: u64,
    ring: VecDeque<Arc<Envelope>>,
    cap: usize,
    tx: broadcast::Sender<Arc<Envelope>>,
    /// The projection at `seq`; `None` until the first publish.
    current: Option<Arc<Projection>>,
    rate: Rate,
}

impl Bus {
    /// A bus keeping `cap` events (at least one) under a new epoch.
    pub fn new(cap: usize, now: Instant) -> Self {
        let cap = cap.max(1);
        let (tx, _) = broadcast::channel(cap);
        Self {
            epoch: wire::random_u64(),
            seq: 0,
            ring: VecDeque::with_capacity(cap),
            cap,
            tx,
            current: None,
            rate: Rate::new(now),
        }
    }

    pub fn epoch(&self) -> u64 {
        self.epoch
    }

    pub fn cursor(&self) -> Cursor {
        Cursor {
            epoch: self.epoch,
            seq: self.seq,
        }
    }

    /// The projection at the current cursor; empty before the first publish.
    pub fn current(&self) -> &Projection {
        self.current.as_deref().unwrap_or(&EMPTY)
    }

    /// Emits the changes from the current projection to `next`. The first
    /// publish is the baseline and emits nothing.
    pub fn publish(&mut self, next: Projection, now: Instant) {
        let Some(prev) = &self.current else {
            self.current = Some(Arc::new(next));
            return;
        };
        let events = diff(prev, &next);
        if events.is_empty() {
            return;
        }
        let count = u64::try_from(events.len()).unwrap_or(u64::MAX);
        for (slot, event) in events {
            self.seq += 1;
            let envelope = Arc::new(Envelope {
                seq: self.seq,
                slot,
                event,
            });
            if self.ring.len() >= self.cap {
                self.ring.pop_front();
            }
            self.ring.push_back(Arc::clone(&envelope));
            // No reader is fine.
            let _ = self.tx.send(envelope);
        }
        self.rate.record(now, count);
        self.current = Some(Arc::new(next));
    }

    /// Attaches a reader that last saw `since`: a snapshot, the events it
    /// missed, or a resync, and the live events after that, with no gap or
    /// repeat between them.
    pub fn attach(&self, since: Option<Cursor>) -> Attached {
        let current = self.current.clone().unwrap_or_default();
        let start = match since {
            None => Start::Snapshot(current),
            Some(since) if since.epoch != self.epoch => Start::Resync(Resync::Restarted, current),
            Some(since) if since.seq > self.seq => Start::Resync(Resync::Unknown, current),
            Some(since) if since.seq == self.seq => Start::Replay(Vec::new()),
            Some(since) => {
                let kept = self
                    .ring
                    .front()
                    .is_some_and(|front| front.seq <= since.seq.saturating_add(1));
                if kept {
                    Start::Replay(
                        self.ring
                            .iter()
                            .filter(|envelope| envelope.seq > since.seq)
                            .cloned()
                            .collect(),
                    )
                } else {
                    Start::Resync(Resync::Overflow, current)
                }
            }
        };
        Attached {
            start,
            rx: self.tx.subscribe(),
            cursor: self.cursor(),
        }
    }

    pub fn rate(&self, now: Instant) -> RateView {
        self.rate.view(now)
    }

    pub(crate) fn report_due(&mut self, now: Instant) -> Option<RateView> {
        self.rate.report_due(now)
    }
}

/// Where a [`Feed`] starts, filtered for its viewer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedStart {
    Snapshot(Snapshot),
    Replay(Vec<(u64, Event)>),
    Resync(Resync, Snapshot),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FeedItem {
    Event {
        seq: u64,
        event: Event,
    },
    /// The feed cannot go on: attach again.
    Resync(Resync),
    /// The bus is gone (the hub stops).
    Closed,
}

enum Got {
    Envelope(Arc<Envelope>),
    Lagged,
    Closed,
}

/// The live events of one attached viewer.
#[derive(Debug)]
pub struct Feed {
    viewer: Viewer,
    rx: broadcast::Receiver<Arc<Envelope>>,
    /// The last sequence number seen, shown to the viewer or not.
    last: u64,
}

impl Feed {
    pub fn start(attached: Attached, viewer: Viewer) -> (FeedStart, Feed) {
        let cursor = attached.cursor;
        let start = match attached.start {
            Start::Snapshot(projection) => {
                FeedStart::Snapshot(projection.snapshot_for(viewer, cursor))
            }
            Start::Replay(envelopes) => FeedStart::Replay(
                envelopes
                    .iter()
                    .filter(|envelope| sees(viewer, envelope.slot))
                    .map(|envelope| (envelope.seq, envelope.event.clone()))
                    .collect(),
            ),
            Start::Resync(why, projection) => {
                FeedStart::Resync(why, projection.snapshot_for(viewer, cursor))
            }
        };
        let feed = Self::from_parts(viewer, attached.rx, cursor.seq);
        (start, feed)
    }

    pub(crate) fn from_parts(
        viewer: Viewer,
        rx: broadcast::Receiver<Arc<Envelope>>,
        last: u64,
    ) -> Self {
        Self { viewer, rx, last }
    }

    /// The next event the viewer sees.
    pub async fn recv(&mut self) -> FeedItem {
        loop {
            let got = match self.rx.recv().await {
                Ok(envelope) => Got::Envelope(envelope),
                Err(RecvError::Lagged(_)) => Got::Lagged,
                Err(RecvError::Closed) => Got::Closed,
            };
            if let Some(item) = self.take(got) {
                return item;
            }
        }
    }

    /// The next event the viewer sees, if one is there now.
    pub fn try_recv(&mut self) -> Option<FeedItem> {
        loop {
            let got = match self.rx.try_recv() {
                Ok(envelope) => Got::Envelope(envelope),
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Lagged(_)) => Got::Lagged,
                Err(TryRecvError::Closed) => Got::Closed,
            };
            if let Some(item) = self.take(got) {
                return Some(item);
            }
        }
    }

    /// `None`: an event the viewer does not see.
    fn take(&mut self, got: Got) -> Option<FeedItem> {
        let envelope = match got {
            Got::Envelope(envelope) => envelope,
            Got::Lagged => return Some(FeedItem::Resync(Resync::Lagged)),
            Got::Closed => return Some(FeedItem::Closed),
        };
        if envelope.seq != self.last.saturating_add(1) {
            return Some(FeedItem::Resync(Resync::Gap));
        }
        self.last = envelope.seq;
        sees(self.viewer, envelope.slot).then(|| FeedItem::Event {
            seq: envelope.seq,
            event: envelope.event.clone(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fleet::Via;
    use crate::hub::chat::{Chat, PrivateChat};
    use crate::hub::registry::{Block, SubagentEntry};
    use crate::wire::{AskedOption, AskedQuestion, HookEvent, HookPost, PermissionRequest};

    const A: &str = "aaaaaaaa-0000-4000-8000-000000000001";
    const B: &str = "bbbbbbbb-0000-4000-8000-000000000002";
    const EPOCH: u64 = 7;

    #[derive(Default)]
    struct World {
        registry: Registry,
        prompts: Prompts,
        questions: Asks,
        activity: HashMap<String, Activity>,
        compacting: HashMap<String, Option<bool>>,
        compacted: HashMap<String, String>,
        started_agents: HashMap<String, (String, Instant)>,
    }

    impl World {
        fn start(&mut self, session: &str, cwd: &str) -> SlotId {
            self.registry.apply_hook(&HookPost::new(
                "box".into(),
                session.into(),
                cwd.into(),
                format!("/t/{session}.jsonl"),
                HookEvent::SessionStart {
                    source: Some("startup".into()),
                    claude_pid: None,
                    parent_claude_pid: None,
                },
            ));
            self.registry.sessions[session].slot.expect("a slot")
        }

        fn prompt(&mut self, session: &str, request_id: &str) -> u64 {
            let request = PermissionRequest {
                request_id: request_id.into(),
                tool_name: "Bash".into(),
                description: "list files".into(),
                input_preview: "ls".into(),
            };
            let prompt = Prompt::new(1, "box".into(), None, session.into(), &request);
            match self.prompts.open(prompt) {
                permissions::Opened::Added { key, .. } => key,
                other => panic!("not opened: {other:?}"),
            }
        }

        fn ask(&mut self, session: &str) -> u64 {
            let question = AskedQuestion {
                question: "Which?".into(),
                header: "Pick".into(),
                multi_select: false,
                options: vec![AskedOption {
                    label: "One".into(),
                    description: "the first".into(),
                }],
            };
            let ask = Ask::new(session.into(), "qwert".into(), vec![question]);
            self.questions.open(ask).expect("room")
        }

        fn project_at(&self, prev: &Projection, now: Instant) -> Projection {
            let inputs = Inputs {
                registry: &self.registry,
                prompts: &self.prompts,
                questions: &self.questions,
                activity: &self.activity,
                compacting: self
                    .compacting
                    .iter()
                    .map(|(session, auto)| (session.as_str(), *auto))
                    .collect(),
                compacted: &self.compacted,
                started_agents: &self.started_agents,
                now,
            };
            project(&inputs, prev, EPOCH)
        }

        fn project(&self, prev: &Projection) -> Projection {
            self.project_at(prev, Instant::now())
        }

        fn publish(&self, bus: &mut Bus) {
            let next = self.project(bus.current());
            bus.publish(next, Instant::now());
        }

        fn retitle(&mut self, session: &str, title: &str) {
            if let Some(entry) = self.registry.sessions.get_mut(session) {
                entry.title = Some(title.into());
            }
        }
    }

    fn events(prev: &Projection, next: &Projection) -> Vec<Event> {
        diff(prev, next)
            .into_iter()
            .map(|(_, event)| event)
            .collect()
    }

    fn drain(feed: &mut Feed) -> Vec<FeedItem> {
        std::iter::from_fn(|| feed.try_recv()).collect()
    }

    fn snapshot(start: FeedStart) -> Snapshot {
        match start {
            FeedStart::Snapshot(snapshot) => snapshot,
            other => panic!("not a snapshot: {other:?}"),
        }
    }

    /// Criterion 2: a member sees nothing of the owner's private slot or of
    /// a group slot; the owner sees both.
    #[test]
    fn a_member_never_sees_another_persons_private_slot() {
        let mut world = World::default();
        world.registry.private = true;
        let private = world.start(A, r"C:\Work\Private");
        assert!(
            world
                .registry
                .make_private(private, Chat::Private(PrivateChat::of_user(7)))
        );
        world.start(B, r"C:\Work\Group");
        for session in [A, B] {
            world.prompt(session, "abcde");
            world.ask(session);
        }
        let mut bus = Bus::new(RING, Instant::now());
        world.publish(&mut bus);
        let (member_start, mut member) = Feed::start(bus.attach(None), Viewer::Member);
        let (owner_start, mut owner) = Feed::start(bus.attach(None), Viewer::Owner);
        let member_start = snapshot(member_start);
        assert!(member_start.slots.is_empty());
        assert!(member_start.sessions.is_empty());
        assert!(member_start.interactions.is_empty());
        let owner_start = snapshot(owner_start);
        assert_eq!(owner_start.slots.len(), 2);
        assert_eq!(owner_start.sessions.len(), 2);
        assert_eq!(owner_start.interactions.len(), 4);

        world.retitle(A, "private work");
        world.retitle(B, "group work");
        world.prompt(A, "fghij");
        world.prompt(B, "fghij");
        world.publish(&mut bus);
        assert!(bus.cursor().seq >= 4);

        assert_eq!(member.try_recv(), None);
        assert_eq!(member.last, bus.cursor().seq);
        let seen = drain(&mut owner);
        assert_eq!(seen.len(), 4);
        assert!(
            seen.iter()
                .all(|item| matches!(item, FeedItem::Event { .. }))
        );
    }

    /// Q1, Q4: the owner sees a slot without a private view, a slot without
    /// a session and one whose session was pruned.
    #[test]
    fn owner_sees_group_only_slots_and_slots_without_a_session() {
        let mut world = World::default();
        assert!(!world.registry.private);
        let first = world.start(A, r"C:\Work\One");
        let mut empty = world.registry.slots[first.0].clone();
        empty.folder_name = "Two".into();
        empty.folder_key = "c:/work/two".into();
        empty.current_session = None;
        let mut pruned = empty.clone();
        pruned.folder_name = "Three".into();
        pruned.folder_key = "c:/work/three".into();
        pruned.current_session = Some(B.into());
        world.registry.slots.push(empty);
        world.registry.slots.push(pruned);

        let projection = world.project(&Projection::default());
        let snapshot = projection.snapshot_for(Viewer::Owner, Cursor { epoch: 1, seq: 0 });
        assert_eq!(snapshot.slots.len(), 3);
        assert_eq!(snapshot.sessions.len(), 1);
        let by_folder = |folder: &str| {
            snapshot
                .slots
                .iter()
                .find(|slot| slot.folder == folder)
                .expect("slot")
                .clone()
        };
        assert_eq!(by_folder("Two").state, SlotPhase::Dead);
        assert_eq!(by_folder("Two").current_session, None);
        assert_eq!(by_folder("Three").state, SlotPhase::Dead);
        assert_eq!(by_folder("Three").current_session, None);
    }

    #[test]
    fn interaction_keys_parse_back() {
        let key = |text: &str| InteractionKey(text.to_owned());
        assert_eq!(
            parse_key(&key(&format!("p12.{EPOCH:016x}"))),
            Some((InteractionKind::Prompt, 12, EPOCH))
        );
        assert_eq!(
            parse_key(&key(&format!("q0.{EPOCH:016x}"))),
            Some((InteractionKind::Question, 0, EPOCH))
        );
        for bad in [
            "",
            "p",
            "p1",
            "p1.",
            "p.0000000000000001",
            "p-1.0000000000000001",
            "p1.1",
            "p1.000000000000000g",
            "x1.0000000000000001",
            "p1.0000000000000001extra",
        ] {
            assert_eq!(parse_key(&key(bad)), None, "{bad}");
        }
    }

    #[test]
    fn archived_slot_is_removed() {
        let mut world = World::default();
        let slot = world.start(A, r"C:\Work\One");
        let prompt = world.prompt(A, "abcde");
        let ask = world.ask(A);
        let before = world.project(&Projection::default());
        world.registry.slots[slot.0].archived = true;
        let after = world.project(&before);
        let got = events(&before, &after);
        let number = u32::try_from(slot.0).unwrap();
        assert!(got.contains(&Event::SlotRemoved { slot: number }));
        assert!(got.contains(&Event::SessionRemoved { id: A.into() }));
        for key in [
            format!("p{prompt}.{EPOCH:016x}"),
            format!("q{ask}.{EPOCH:016x}"),
        ] {
            assert!(got.contains(&Event::InteractionRemoved {
                key: InteractionKey(key)
            }));
        }
        assert_eq!(got.len(), 4);
    }

    fn prompt_states(world: &mut World, key: u64, steps: &[permissions::State]) -> Vec<Event> {
        let mut prev = world.project(&Projection::default());
        let mut got = Vec::new();
        for step in steps {
            if let Some(prompt) = world.prompts.get_mut(key) {
                prompt.state = *step;
            }
            let next = world.project(&prev);
            got.extend(events(&prev, &next));
            prev = next;
        }
        got
    }

    fn states(events: &[Event]) -> Vec<InteractionState> {
        events
            .iter()
            .filter_map(|event| match event {
                Event::InteractionUpsert(view) => Some(view.state.clone()),
                _ => None,
            })
            .collect()
    }

    #[test]
    fn prompt_states_map_open_selected_decided() {
        let mut world = World::default();
        world.start(A, r"C:\Work\One");
        let key = world.prompt(A, "abcde");
        let first = world.project(&Projection::default());
        let open = first.interactions.values().next().expect("prompt");
        assert_eq!(open.state, InteractionState::Open);
        assert_eq!(
            open.body,
            Body::Permission {
                tool: "Bash".into(),
                description: "list files".into(),
                input_preview: "ls".into(),
                hook: false,
            }
        );
        if let Some(prompt) = world.prompts.get_mut(key) {
            prompt.decided_by = Some("Anna".into());
        }
        let got = prompt_states(
            &mut world,
            key,
            &[
                permissions::State::Selected {
                    behavior: wire::Behavior::Allow,
                    verdict_id: 9,
                },
                permissions::State::Decided(wire::Behavior::Allow),
            ],
        );
        assert_eq!(
            states(&got),
            vec![
                InteractionState::Selected {
                    behavior: Behavior::Allow,
                    by: Some("Anna".into()),
                    via: Via::Telegram,
                },
                InteractionState::Decided {
                    behavior: Some(Behavior::Allow),
                    by: Some("Anna".into()),
                    via: Via::Telegram,
                },
            ]
        );
    }

    #[test]
    fn a_prompt_decided_from_a_frontend_projects_its_via() {
        let mut world = World::default();
        world.start(A, r"C:\Work\One");
        let key = world.prompt(A, "abcde");
        if let Some(prompt) = world.prompts.get_mut(key) {
            prompt.decided_via = Via::Frontend {
                frontend: "f1".into(),
            };
        }
        let got = prompt_states(
            &mut world,
            key,
            &[
                permissions::State::Selected {
                    behavior: wire::Behavior::Allow,
                    verdict_id: 9,
                },
                permissions::State::Decided(wire::Behavior::Allow),
            ],
        );
        let via = Via::Frontend {
            frontend: "f1".into(),
        };
        assert_eq!(
            states(&got),
            vec![
                InteractionState::Selected {
                    behavior: Behavior::Allow,
                    by: None,
                    via: via.clone(),
                },
                InteractionState::Decided {
                    behavior: Some(Behavior::Allow),
                    by: None,
                    via,
                },
            ]
        );
    }

    #[test]
    fn hook_prompt_goes_open_to_decided() {
        let mut world = World::default();
        world.start(A, r"C:\Work\One");
        let key = world.prompt(A, "abcde");
        if let Some(prompt) = world.prompts.get_mut(key) {
            prompt.hook = true;
        }
        let first = world.project(&Projection::default());
        let open = first.interactions.values().next().expect("prompt");
        assert_eq!(open.state, InteractionState::Open);
        assert!(matches!(open.body, Body::Permission { hook: true, .. }));
        let got = prompt_states(
            &mut world,
            key,
            &[permissions::State::Decided(wire::Behavior::Deny)],
        );
        assert_eq!(
            states(&got),
            vec![InteractionState::Decided {
                behavior: Some(Behavior::Deny),
                by: None,
                via: Via::Telegram,
            }]
        );
    }

    #[test]
    fn child_running_follows_hooks_not_the_block() {
        let mut world = World::default();
        let slot = world.start(A, r"C:\Work\One");
        world.registry.subagents.insert(
            "agent1".into(),
            SubagentEntry {
                parent_session: A.into(),
                slot: Some(slot),
                block: Block {
                    header: "↳ Explore agent1".into(),
                    running: false,
                    ..Block::default()
                },
                seen: 0,
            },
        );
        let now = Instant::now();
        let until = now + Duration::from_secs(60);
        world
            .started_agents
            .insert("agent1".into(), (A.into(), until));
        let child = |projection: &Projection| {
            projection.sessions[A]
                .children
                .first()
                .expect("child")
                .clone()
        };
        let running = world.project_at(&Projection::default(), now);
        assert_eq!(
            child(&running),
            Child {
                id: "agent1".into(),
                kind: ChildKind::Subagent,
                label: "↳ Explore agent1".into(),
                running: true,
            }
        );
        let done = world.project_at(&running, until);
        assert!(!child(&done).running);
        // Another session's start does not count.
        world
            .started_agents
            .insert("agent1".into(), (B.into(), until));
        assert!(!child(&world.project_at(&done, now)).running);
    }

    /// TASK-112: the wire order of children is running first, finished
    /// newest-first by the registry sequence, deterministic at ties.
    #[test]
    fn children_are_running_first_then_finished_newest_first() {
        let mut world = World::default();
        let slot = world.start(A, r"C:\Work\One");
        for (id, seen) in [("old", 1), ("new", 9), ("mid", 5)] {
            world.registry.subagents.insert(
                id.into(),
                SubagentEntry {
                    parent_session: A.into(),
                    slot: Some(slot),
                    block: Block {
                        header: format!("↳ Explore {id}"),
                        ..Block::default()
                    },
                    seen,
                },
            );
        }
        // The middle one runs.
        world.started_agents.insert(
            "mid".into(),
            (A.into(), Instant::now() + Duration::from_secs(60)),
        );
        let projection = world.project(&Projection::default());
        let children = &projection.sessions[A].children;
        let order: Vec<_> = children
            .iter()
            .map(|child| (child.id.as_str(), child.running))
            .collect();
        assert_eq!(
            order,
            [("mid", true), ("new", false), ("old", false)],
            "running first, finished newest-first"
        );
    }

    /// Every field of a session view, children of both kinds included.
    #[test]
    fn session_view_carries_every_field() {
        let mut world = World::default();
        let slot = world.start(A, r"C:\Work\One");
        let mut nested = world.registry.sessions[A].clone();
        nested.kind = registry::SessionKind::Nested {
            parent: Some(A.into()),
        };
        nested.slot = None;
        nested.block = Some(Block {
            header: "⇣ nested bbbbbbbb".into(),
            ..Block::default()
        });
        world.registry.sessions.insert(B.into(), nested);
        world.registry.subagents.insert(
            "agent1".into(),
            SubagentEntry {
                parent_session: A.into(),
                slot: Some(slot),
                block: Block {
                    header: "↳ Explore agent1".into(),
                    ..Block::default()
                },
                seen: 0,
            },
        );
        let entry = world.registry.sessions.get_mut(A).expect("session");
        entry.title = Some("work".into());
        entry.agent = Some(3);
        entry.waiting = true;
        entry.metrics = Some(super::super::status::Metrics {
            model: Some("Opus".into()),
            effort: Some("high".into()),
            context: Some(50),
            five_hour: Some(3),
            seven_day: Some(92),
            seven_day_window: None,
            limits_stale: None,
        });
        let activity = world.activity.entry(A.into()).or_default();
        activity.prompt();
        activity.interrupt_written();
        activity.tool_start("t1", "Bash: ls");
        world.compacting.insert(A.into(), Some(true));
        world
            .compacted
            .insert(A.into(), "Контекст сжат за 59 с: 20% → 0%".into());

        let projection = world.project(&Projection::default());
        let snapshot = projection.snapshot_for(Viewer::Owner, Cursor { epoch: 1, seq: 0 });
        let view = snapshot
            .sessions
            .iter()
            .find(|view| view.id == A)
            .expect("session view");
        assert_eq!(
            *view,
            SessionView {
                id: A.into(),
                slot: u32::try_from(slot.0).unwrap(),
                host: "box".into(),
                kind: SessionKind::TopLevel,
                title: Some("work".into()),
                ended: false,
                channel: true,
                waiting: true,
                turn: true,
                interrupt_sent: true,
                running: vec![ToolRun {
                    id: "t1".into(),
                    line: "Bash: ls".into(),
                }],
                compacting: Some(Compacting { auto: Some(true) }),
                compacted: Some("Контекст сжат за 59 с: 20% → 0%".into()),
                metrics: Some(MetricsView {
                    model: Some("Opus".into()),
                    effort: Some("high".into()),
                    context: Some(50),
                    five_hour: Some(3),
                    seven_day: Some(92),
                    seven_day_window: None,
                    limits_stale: None,
                }),
                // Running first, finished after (TASK-112).
                children: vec![
                    Child {
                        id: B.into(),
                        kind: ChildKind::Nested,
                        label: "⇣ nested bbbbbbbb".into(),
                        running: true,
                    },
                    Child {
                        id: "agent1".into(),
                        kind: ChildKind::Subagent,
                        label: "↳ Explore agent1".into(),
                        running: false,
                    },
                ],
            }
        );
        // A nested run is a child only, never a session of its own.
        assert_eq!(snapshot.sessions.len(), 1);
    }

    /// TASK-112 (was TASK-110 A1): the projection always carries the window
    /// tag and the cache percentages; a link without the `limit_windows`
    /// capability gets them stripped at encode (`hub::front`), so an old
    /// client never reads a cached Kimi month as a week.
    #[test]
    fn cache_derived_limits_carry_their_window_tag() {
        let mut world = World::default();
        world.start(A, r"C:\Work\One");
        let metrics =
            |five_hour, seven_day, seven_day_window, limits_stale| super::super::status::Metrics {
                model: Some("Kimi".into()),
                effort: None,
                context: Some(40),
                five_hour,
                seven_day,
                seven_day_window,
                limits_stale,
            };
        let view = |world: &World| {
            let projection = world.project(&Projection::default());
            projection.sessions[A]
                .metrics
                .clone()
                .expect("a metrics view")
        };
        // A fresh Kimi cache: the month tag rides along.
        world.registry.sessions.get_mut(A).expect("session").metrics = Some(metrics(
            Some(21),
            Some(64),
            Some(crate::wire::SecondWindow::Month),
            Some(false),
        ));
        assert_eq!(
            view(&world),
            MetricsView {
                model: Some("Kimi".into()),
                effort: None,
                context: Some(40),
                five_hour: Some(21),
                seven_day: Some(64),
                seven_day_window: Some(SecondWindow::Month),
                limits_stale: Some(false),
            }
        );
        // A stale Codex cache: 5h and 7d pass with the stale flag.
        world.registry.sessions.get_mut(A).expect("session").metrics =
            Some(metrics(Some(12), Some(34), None, Some(true)));
        assert_eq!(
            view(&world),
            MetricsView {
                model: Some("Kimi".into()),
                effort: None,
                context: Some(40),
                five_hour: Some(12),
                seven_day: Some(34),
                seven_day_window: None,
                limits_stale: Some(true),
            }
        );
        // Native windows (no cache marker) pass through untouched.
        world.registry.sessions.get_mut(A).expect("session").metrics =
            Some(metrics(Some(3), Some(92), None, None));
        assert_eq!(
            view(&world),
            MetricsView {
                model: Some("Kimi".into()),
                effort: None,
                context: Some(40),
                five_hour: Some(3),
                seven_day: Some(92),
                seven_day_window: None,
                limits_stale: None,
            }
        );
    }

    /// TASK-112: a slot's domain is its first group view's forum (title
    /// plus a local key, never a chat id); a private-only slot is the
    /// private domain; a group view wins over a private one regardless of
    /// `primary_view`'s private-first rule.
    #[test]
    fn slot_domain_comes_from_the_first_group_view() {
        use crate::hub::chat::GroupChat;
        use crate::hub::groups::DEFAULT_GROUP_TITLE;
        use crate::hub::registry::View;
        let mut world = World::default();
        let slot = world.start(A, r"C:\Work\One");
        let number = u32::try_from(slot.0).unwrap();
        // The default group (no record yet): the fallback title, key g0.
        let projection = world.project(&Projection::default());
        let domain = projection.slots[&number].domain.clone().expect("a domain");
        assert_eq!(domain.key, "g0");
        assert_eq!(domain.title.as_deref(), Some(DEFAULT_GROUP_TITLE));
        // A named group: its title, a key from its registry number, and no
        // chat id anywhere in the serialized view.
        let forum = GroupChat::of(-100_987_654_321);
        world
            .registry
            .join_group(forum, Some("Флот".into()), true, true);
        let views = &mut world.registry.slots[slot.0].views;
        *views = vec![View::new(Chat::Group(forum))];
        let projection = world.project(&Projection::default());
        let view = &projection.slots[&number];
        let domain = view.domain.clone().expect("a domain");
        assert_eq!(domain.key, "g1");
        assert_eq!(domain.title.as_deref(), Some("Флот"));
        let json = serde_json::to_string(view).unwrap();
        assert!(!json.contains("987654321"), "no chat id: {json}");
        // A private mirror next to the group view does not move the slot
        // into "Личка".
        let views = &mut world.registry.slots[slot.0].views;
        *views = vec![
            View::new(Chat::Private(PrivateChat::of_user(7_319_402_518))),
            View::new(Chat::Group(forum)),
        ];
        let projection = world.project(&Projection::default());
        let domain = projection.slots[&number].domain.clone().expect("a domain");
        assert_eq!(domain.title.as_deref(), Some("Флот"));
        // A private-only slot: the private domain, no title.
        let views = &mut world.registry.slots[slot.0].views;
        *views = vec![View::new(Chat::Private(PrivateChat::of_user(
            7_319_402_518,
        )))];
        let projection = world.project(&Projection::default());
        let domain = projection.slots[&number].domain.clone().expect("a domain");
        assert_eq!(domain.key, "private");
        assert_eq!(domain.title, None);
    }

    #[test]
    fn first_publish_is_the_baseline() {
        let mut world = World::default();
        world.start(A, r"C:\Work\One");
        world.prompt(A, "abcde");
        let mut bus = Bus::new(RING, Instant::now());
        world.publish(&mut bus);
        assert_eq!(bus.cursor().seq, 0);
        assert!(bus.ring.is_empty());
        let attached = bus.attach(None);
        let (start, _feed) = Feed::start(attached, Viewer::Owner);
        let snapshot = snapshot(start);
        assert_eq!(snapshot.slots.len(), 1);
        assert_eq!(snapshot.sessions.len(), 1);
        assert_eq!(snapshot.interactions.len(), 1);
        assert_eq!(snapshot.cursor.seq, 0);
    }

    #[test]
    fn an_unchanged_projection_publishes_nothing() {
        let mut world = World::default();
        world.start(A, r"C:\Work\One");
        world.prompt(A, "abcde");
        world.ask(A);
        let mut bus = Bus::new(RING, Instant::now());
        world.publish(&mut bus);
        world.retitle(A, "t");
        world.publish(&mut bus);
        let seq = bus.cursor().seq;
        assert_eq!(seq, 1);
        world.publish(&mut bus);
        world.publish(&mut bus);
        assert_eq!(bus.cursor().seq, seq);
    }

    #[test]
    fn unchanged_prompts_reuse_their_view() {
        let mut world = World::default();
        world.start(A, r"C:\Work\One");
        world.prompt(A, "abcde");
        let first = world.project(&Projection::default());
        world.retitle(A, "t");
        let second = world.project(&first);
        let (key, old) = first.interactions.iter().next().expect("prompt");
        assert!(Arc::ptr_eq(old, &second.interactions[key]));
    }

    /// A bus with `cap` 4 after six events: the ring keeps 3..=6.
    fn six_events() -> Bus {
        let mut world = World::default();
        world.start(A, r"C:\Work\One");
        let mut bus = Bus::new(4, Instant::now());
        world.publish(&mut bus);
        for n in 0..6 {
            world.retitle(A, &format!("t{n}"));
            world.publish(&mut bus);
        }
        assert_eq!(bus.cursor().seq, 6);
        bus
    }

    fn at(bus: &Bus, seq: u64) -> Option<Cursor> {
        Some(Cursor {
            epoch: bus.epoch(),
            seq,
        })
    }

    #[test]
    fn attach_continues_or_asks_for_resync_at_the_ring_bounds() {
        let bus = six_events();
        assert!(matches!(bus.attach(at(&bus, 6)).start, Start::Replay(ref e) if e.is_empty()));
        let Start::Replay(all) = bus.attach(at(&bus, 2)).start else {
            panic!("no replay");
        };
        assert_eq!(
            all.iter().map(|envelope| envelope.seq).collect::<Vec<_>>(),
            vec![3, 4, 5, 6]
        );
        let resync = |since| match bus.attach(since).start {
            Start::Resync(why, projection) => {
                assert_eq!(*projection, *bus.current());
                why
            }
            other => panic!("no resync: {other:?}"),
        };
        assert_eq!(resync(at(&bus, 1)), Resync::Overflow);
        assert_eq!(resync(at(&bus, 7)), Resync::Unknown);
        let other = Cursor {
            epoch: bus.epoch().wrapping_add(1),
            seq: 3,
        };
        assert_eq!(resync(Some(other)), Resync::Restarted);
        assert_eq!(bus.attach(None).cursor, bus.cursor());
    }

    /// Criterion 3: a reader that falls behind the live channel is told.
    #[test]
    fn a_lagging_feed_gets_resync_lagged() {
        let mut world = World::default();
        world.start(A, r"C:\Work\One");
        let mut bus = Bus::new(4, Instant::now());
        world.publish(&mut bus);
        let (_, mut feed) = Feed::start(bus.attach(None), Viewer::Owner);
        for n in 0..10 {
            world.retitle(A, &format!("t{n}"));
            world.publish(&mut bus);
        }
        assert_eq!(feed.try_recv(), Some(FeedItem::Resync(Resync::Lagged)));
    }

    /// Criterion 3: a skipped number is a resync, never a silent hole.
    #[test]
    fn a_seq_gap_gives_resync_gap() {
        let (tx, rx) = broadcast::channel(4);
        let mut feed = Feed::from_parts(Viewer::Owner, rx, 5);
        let event = |seq| {
            Arc::new(Envelope {
                seq,
                slot: Some(0),
                event: Event::SlotRemoved { slot: 0 },
            })
        };
        tx.send(event(6)).unwrap();
        tx.send(event(8)).unwrap();
        assert_eq!(
            feed.try_recv(),
            Some(FeedItem::Event {
                seq: 6,
                event: Event::SlotRemoved { slot: 0 },
            })
        );
        assert_eq!(feed.try_recv(), Some(FeedItem::Resync(Resync::Gap)));
    }

    #[test]
    fn rate_counts_events_per_minute() {
        let start = Instant::now();
        let mut rate = Rate::new(start);
        let minute = |n: u64| start + MINUTE * u32::try_from(n).unwrap();
        rate.record(minute(0), 3);
        rate.record(minute(1), 5);
        rate.record(minute(1), 2);
        rate.record(minute(10), 4);
        assert_eq!(
            rate.view(minute(10)),
            RateView {
                total: 14,
                last_hour: 14,
                busiest_minute: 7,
            }
        );
        assert_eq!(rate.report_due(minute(59)), None);
        // Minute 60 reuses minute 0's bucket and drops it from the hour.
        rate.record(minute(60), 1);
        let report = rate.report_due(minute(60)).expect("an hourly report");
        assert_eq!(
            report,
            RateView {
                total: 15,
                last_hour: 12,
                busiest_minute: 7,
            }
        );
        assert_eq!(rate.report_due(minute(61)), None);
        assert_eq!(rate.report_due(minute(119)), None);
        assert!(rate.report_due(minute(120)).is_some());
        assert_eq!(rate.view(minute(200)).last_hour, 0);
    }

    #[test]
    fn events_round_trip_through_serde() {
        let mut world = World::default();
        world.start(A, r"C:\Work\One");
        world.prompt(A, "abcde");
        world.ask(A);
        world
            .activity
            .entry(A.into())
            .or_default()
            .tool_start("t1", "Bash: ls");
        let projection = world.project(&Projection::default());
        let mut all = events(&Projection::default(), &projection);
        all.extend(events(&projection, &Projection::default()));
        assert_eq!(all.len(), 8);
        for event in all {
            let text = serde_json::to_string(&event).unwrap();
            let back: Event = serde_json::from_str(&text).unwrap();
            assert_eq!(back, event);
        }
        let snapshot = projection.snapshot_for(Viewer::Owner, Cursor { epoch: 1, seq: 2 });
        let text = serde_json::to_string(&snapshot).unwrap();
        assert_eq!(serde_json::from_str::<Snapshot>(&text).unwrap(), snapshot);
        for why in [
            Resync::Restarted,
            Resync::Overflow,
            Resync::Unknown,
            Resync::Lagged,
            Resync::Gap,
        ] {
            let text = serde_json::to_string(&why).unwrap();
            assert_eq!(serde_json::from_str::<Resync>(&text).unwrap(), why);
        }
    }

    /// A five-letter request id from `n` (no `l`).
    fn request_id(mut n: usize) -> String {
        const LETTERS: &[u8] = b"abcdefghijkmnopqrstuvwxyz";
        (0..5)
            .map(|_| {
                let letter = LETTERS[n % LETTERS.len()];
                n /= LETTERS.len();
                char::from(letter)
            })
            .collect()
    }

    /// Step 10 of the plan: the cost of one `project` + `diff` on a full
    /// registry, printed, no bound. Run by hand:
    /// `cargo test -p cctg --lib project_cost_on_a_full_registry -- --ignored --nocapture`.
    #[test]
    #[ignore = "a measurement, run by hand"]
    fn project_cost_on_a_full_registry() {
        let mut world = World::default();
        let mut live = Vec::new();
        for folder in 0..64 {
            let cwd = format!(r"C:\Work\F{folder}");
            for run in 0..16 {
                let session = format!("{folder:08x}-0000-4000-8000-{run:012x}");
                let slot = world.start(&session, &cwd);
                if run < 15 {
                    world.registry.apply_hook(&HookPost::new(
                        "box".into(),
                        session.clone(),
                        cwd.clone(),
                        format!("/t/{session}.jsonl"),
                        HookEvent::SessionEnd {
                            reason: Some("other".into()),
                            claude_pid: None,
                        },
                    ));
                } else {
                    live.push((session, slot));
                }
            }
        }
        for agent in 0..1024 {
            let (parent, slot) = &live[agent % live.len()];
            world.registry.subagents.insert(
                format!("agent{agent}"),
                SubagentEntry {
                    parent_session: parent.clone(),
                    slot: Some(*slot),
                    block: Block {
                        header: format!("↳ Explore agent{agent}"),
                        ..Block::default()
                    },
                    seen: 0,
                },
            );
        }
        for prompt in 0..256 {
            let (session, _) = &live[prompt % live.len()];
            world.prompt(session, &request_id(prompt));
        }
        for (session, _) in live.iter().take(16) {
            world.ask(session);
        }
        let base = world.project(&Projection::default());
        println!(
            "slots {}, sessions {}, registry sessions {}, interactions {}",
            base.slots.len(),
            base.sessions.len(),
            world.registry.sessions.len(),
            base.interactions.len()
        );
        let (session, _) = &live[0];
        world.retitle(session, "changed");
        let started = std::time::Instant::now();
        let next = world.project(&base);
        let changes = diff(&base, &next).len();
        println!(
            "project + diff: {:?}, {changes} event(s)",
            started.elapsed()
        );
    }
}
