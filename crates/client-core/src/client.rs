use std::collections::VecDeque;

use crate::proto::{
    self, ActionOutcome, Bye, CAP_ACTIONS, CAP_DEVICES, CAP_FLEET, CAP_ITEMS, ClientInfo,
    ErrorCode, FrameError, FrontMsg, HubFrontMsg, QuestionReply, ReadError,
};
use crate::protocol_fleet::{Behavior, Event, InteractionKey, Resync};
use crate::{
    Down, Endpoint, FeedKey, Feeds, Fleet, Host, JoinError, JoinLink, LinkError, LinkEvent, Saved,
    Store, Target, Transport, check_ws, tree,
};

#[derive(Debug, Clone, Copy)]
pub struct ClientConfig {
    pub backoff_base_ms: u64,
    pub backoff_cap_ms: u64,
    pub silence_ms: u64,
    /// An action unacked this long shows as unknown (more than the hub's
    /// 30 s `COMMAND_WAIT`, so a console command's ack still fits).
    pub action_timeout_ms: u64,
}
impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            backoff_base_ms: 1_000,
            backoff_cap_ms: 30_000,
            silence_ms: 90_000,
            action_timeout_ms: 40_000,
        }
    }
}

fn backoff_limit(config: ClientConfig, attempt: u32) -> u64 {
    config
        .backoff_cap_ms
        .min(config.backoff_base_ms.saturating_mul(1 << attempt.min(5)))
}

pub(crate) fn backoff(config: ClientConfig, attempt: u32, jitter: u32) -> u64 {
    u64::from(jitter) % backoff_limit(config, attempt).saturating_add(1)
}

pub enum Command {
    Join {
        link: JoinLink,
        name: String,
        ws: Option<String>,
    },
    Reconnect,
    Forget,
    Open(FeedKey),
    Close(FeedKey),
    Older(FeedKey),
    /// A prompt or a harness `/`/`!` command for the session (TASK-107);
    /// the hub classifies.
    Submit {
        session: String,
        text: String,
    },
    /// Allow or deny a permission prompt.
    Decide {
        key: InteractionKey,
        behavior: Behavior,
    },
    /// Answer an `AskUserQuestion`, or pass it to the terminal dialog.
    Answer {
        key: InteractionKey,
        reply: QuestionReply,
    },
}

/// What an outbox entry is, for the UI (the text of a submit is not kept).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpKind {
    Submit { session: String },
    Decide { key: InteractionKey },
    Answer { key: InteractionKey },
}

/// The state of one action of the outbox.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpState {
    /// Sent, no ack yet; re-sent with the same op id on the next attach.
    Sending,
    /// No ack within `action_timeout_ms`: shown as unknown. Still unacked:
    /// re-sent on the next attach, and a late ack settles it.
    Unknown,
    /// The hub's answer (`Unknown` after a hub restart): final, never
    /// re-sent.
    Acked(ActionOutcome),
}

/// One outbox entry as the UI sees it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OpView {
    pub op: u64,
    pub kind: OpKind,
    pub state: OpState,
}

/// One action waiting for its `action_ack`.
struct PendingOp {
    op: u64,
    kind: OpKind,
    frame: FrontMsg,
    /// A `Sending` entry past this tick shows as [`OpState::Unknown`].
    deadline: u64,
    state: OpState,
}

/// The outbox bound; the oldest settled entries go first.
const MAX_OUTBOX: usize = 64;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkFailure {
    Transport(Down),
    Auth,
    Version,
    Malformed,
    Rejected,
    Bye(Bye),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Phase {
    NoCredentials {
        why: Option<JoinError>,
    },
    Redeeming,
    Connecting {
        attempt: u32,
    },
    Attaching,
    Attached {
        caps: Vec<String>,
    },
    Waiting {
        until: u64,
        attempt: u32,
        why: LinkFailure,
    },
    NeedsLink {
        why: LinkFailure,
    },
}

#[derive(Default)]
pub struct Status {
    pub display_name: String,
    pub frontend_id: String,
    pub unsaved: bool,
    pub link_error: Option<LinkError>,
    pub last_error: Option<ErrorCode>,
}

const WS_REDEEM_TIMEOUT_MS: u64 = 10_000;

struct Enrollment {
    target: Target,
    code: String,
    name: String,
    deadline: Option<u64>,
}

pub struct Client<T, S> {
    transport: T,
    store: S,
    config: ClientConfig,
    info: ClientInfo,
    saved: Option<Saved>,
    enrollment: Option<Enrollment>,
    phase: Phase,
    status: Status,
    fleet: Fleet,
    feeds: Feeds,
    outbox: VecDeque<PendingOp>,
    next_op: u64,
    attempt: u32,
    last_heard: u64,
    jitter: u32,
    rev: u64,
}

impl<T: Transport, S: Store> Client<T, S> {
    /// `seed` starts the op ids of this run (`seed`, `seed + 1`, ...), so
    /// two installs sharing one frontend record do not collide.
    pub fn new(
        transport: T,
        store: S,
        config: ClientConfig,
        client_name: &'static str,
        build: String,
        seed: u64,
        now_ms: u64,
    ) -> Self {
        let saved = store.load();
        let mut client = Self {
            transport,
            store,
            config,
            info: ClientInfo {
                name: client_name.to_owned(),
                build,
            },
            phase: Phase::NoCredentials { why: None },
            status: Status::default(),
            saved,
            enrollment: None,
            fleet: Fleet::default(),
            feeds: Feeds::default(),
            outbox: VecDeque::new(),
            next_op: seed,
            attempt: 0,
            last_heard: now_ms,
            jitter: 0,
            rev: 0,
        };
        if let Some(saved) = &client.saved {
            client.status.display_name.clone_from(&saved.display_name);
            client.status.frontend_id.clone_from(&saved.frontend_id);
            client.connect(0);
        }
        client
    }

    pub fn phase(&self) -> &Phase {
        &self.phase
    }
    pub fn fleet(&self) -> &Fleet {
        &self.fleet
    }
    pub fn feeds(&self) -> &Feeds {
        &self.feeds
    }
    pub fn tree(&self) -> Vec<Host> {
        tree::tree(&self.fleet)
    }
    pub fn status(&self) -> &Status {
        &self.status
    }
    pub fn rev(&self) -> u64 {
        self.rev
    }

    /// The actions waiting for their ack and the recently settled ones.
    pub fn outbox(&self) -> Vec<OpView> {
        self.outbox
            .iter()
            .map(|entry| OpView {
                op: entry.op,
                kind: entry.kind.clone(),
                state: entry.state.clone(),
            })
            .collect()
    }

    pub fn next_wake(&self) -> Option<u64> {
        let ack = self
            .outbox
            .iter()
            .filter(|entry| entry.state == OpState::Sending)
            .map(|entry| entry.deadline)
            .min();
        let wake = match self.phase {
            Phase::Redeeming => self.enrollment_deadline(),
            Phase::Waiting { until, .. } => Some(until),
            Phase::Attaching => Some(self.last_heard.saturating_add(self.config.silence_ms)),
            Phase::Attached { .. } => {
                let silence = self.last_heard.saturating_add(self.config.silence_ms);
                Some(self.feeds.wake().map_or(silence, |at| at.min(silence)))
            }
            _ => None,
        };
        match (wake, ack) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (wake, ack) => wake.or(ack),
        }
    }

    pub fn on_tick(&mut self, now_ms: u64, jitter: u32) {
        self.jitter = jitter;
        let mut changed = false;
        for entry in &mut self.outbox {
            if entry.state == OpState::Sending && now_ms >= entry.deadline {
                entry.state = OpState::Unknown;
                changed = true;
            }
        }
        match self.phase {
            Phase::Redeeming if self.enrollment_expired(now_ms) => {
                self.join_failed(JoinError::Timeout);
            }
            Phase::Waiting { until, attempt, .. } if now_ms >= until => self.connect(attempt),
            Phase::Attached { .. } | Phase::Attaching
                if now_ms.saturating_sub(self.last_heard) >= self.config.silence_ms =>
            {
                self.wait(now_ms, LinkFailure::Transport(Down::Timeout));
            }
            Phase::Attached { .. } if self.feeds.wake().is_some_and(|at| now_ms >= at) => {
                self.feeds.tick(now_ms);
                self.pump();
            }
            _ if !changed => return,
            _ => {}
        }
        self.rev += 1;
    }

    pub fn command(&mut self, command: Command, now_ms: u64, jitter: u32) {
        self.jitter = jitter;
        match command {
            Command::Join { link, name, ws } => self.join(link, name, ws, now_ms),
            Command::Reconnect if self.saved.is_some() => {
                self.stop();
                self.connect(0);
            }
            Command::Reconnect => return,
            Command::Forget => {
                self.stop();
                self.store.forget();
                self.clear_account();
                self.phase = Phase::NoCredentials { why: None };
            }
            Command::Open(key) => {
                if let Some(msg) = self.feeds.open(key) {
                    self.send(&msg);
                }
            }
            Command::Close(key) => {
                if let Some(msg) = self.feeds.close(&key) {
                    self.send(&msg);
                }
            }
            Command::Older(key) => self.feeds.older(&key),
            Command::Submit { session, text } => {
                let kind = OpKind::Submit {
                    session: session.clone(),
                };
                self.act(now_ms, kind, |op| FrontMsg::Submit { op, session, text });
            }
            Command::Decide { key, behavior } => {
                let kind = OpKind::Decide { key: key.clone() };
                self.act(now_ms, kind, |op| FrontMsg::Decide { op, key, behavior });
            }
            Command::Answer { key, reply } => {
                let kind = OpKind::Answer { key: key.clone() };
                self.act(now_ms, kind, |op| FrontMsg::Answer { op, key, reply });
            }
        }
        self.pump();
        self.rev += 1;
    }

    /// Queues one action and sends it. Without the hub's `actions`
    /// capability the command is a local no-op (`Unsupported`): an old hub
    /// stays read-only.
    fn act(&mut self, now_ms: u64, kind: OpKind, frame: impl FnOnce(u64) -> FrontMsg) {
        if !matches!(&self.phase, Phase::Attached { caps } if caps.iter().any(|cap| cap == CAP_ACTIONS))
        {
            self.status.last_error = Some(ErrorCode::Unsupported);
            return;
        }
        let op = self.next_op;
        self.next_op = self.next_op.wrapping_add(1);
        let frame = frame(op);
        self.send(&frame);
        self.outbox.push_back(PendingOp {
            op,
            kind,
            frame,
            deadline: now_ms.saturating_add(self.config.action_timeout_ms),
            state: OpState::Sending,
        });
        while self.outbox.len() > MAX_OUTBOX {
            let oldest = self
                .outbox
                .iter()
                .position(|entry| matches!(entry.state, OpState::Acked(_)))
                .or_else(|| {
                    self.outbox
                        .iter()
                        .position(|entry| entry.state == OpState::Unknown)
                })
                .unwrap_or(0);
            self.outbox.remove(oldest);
        }
    }

    pub fn on_link(&mut self, event: LinkEvent, now_ms: u64) {
        if matches!(self.phase, Phase::Redeeming) && self.enrollment_expired(now_ms) {
            self.join_failed(JoinError::Timeout);
            self.rev += 1;
            return;
        }
        match event {
            LinkEvent::Up if matches!(self.phase, Phase::Connecting { .. }) => {
                let Some(saved) = &self.saved else {
                    return;
                };
                self.phase = Phase::Attaching;
                self.last_heard = now_ms;
                self.transport.send(proto::encode(
                    &serde_json::json!({"type":"hello", "secret":saved.secret()}),
                ));
                self.send(&FrontMsg::AttachFrontend {
                    since: self.fleet.cursor(),
                    caps: [CAP_FLEET, CAP_DEVICES, CAP_ITEMS]
                        .map(str::to_owned)
                        .to_vec(),
                    client: self.info.clone(),
                });
            }
            LinkEvent::Up if matches!(self.phase, Phase::Redeeming) => {
                let Some(join) = &self.enrollment else {
                    return;
                };
                if !matches!(join.target, Target::Ws { .. }) {
                    return;
                }
                self.send(&FrontMsg::Redeem {
                    code: join.code.clone(),
                    name: join.name.clone(),
                });
            }
            LinkEvent::Frame(bytes)
                if matches!(
                    self.phase,
                    Phase::Attaching | Phase::Attached { .. } | Phase::Redeeming
                ) =>
            {
                self.last_heard = now_ms;
                if !self.frame(&bytes, now_ms) {
                    return;
                }
            }
            LinkEvent::Redeemed(result) if matches!(self.phase, Phase::Redeeming) => {
                let Some(join) = self.enrollment.take() else {
                    return;
                };
                if !matches!(join.target, Target::Tcp(_)) {
                    self.enrollment = Some(join);
                    return;
                }
                self.enrolled(result.and_then(|body| Saved::from_join_answer(join.target, &body)));
            }
            LinkEvent::Down { why } => match self.phase {
                Phase::Redeeming => self.join_failed(JoinError::Io),
                Phase::Connecting { .. } | Phase::Attaching | Phase::Attached { .. } => {
                    let failure = LinkFailure::Transport(why);
                    if matches!(why, Down::PinMismatch | Down::PlainRefused) {
                        self.needs_link(failure);
                    } else {
                        self.wait(now_ms, failure);
                    }
                }
                _ => return,
            },
            _ => return,
        }
        self.pump();
        self.rev += 1;
    }

    fn frame(&mut self, bytes: &[u8], now: u64) -> bool {
        // TCP hello refusals are from the agent protocol, not HubFrontMsg.
        if matches!(self.phase, Phase::Attaching)
            && self
                .saved
                .as_ref()
                .is_some_and(|s| matches!(s.target, Target::Tcp(_)))
            && let Ok(value) = serde_json::from_slice::<serde_json::Value>(bytes)
            && value["type"] == "rejected"
        {
            match value["reason"].as_str() {
                Some("auth") => self.needs_link(LinkFailure::Auth),
                Some("version") => self.needs_link(LinkFailure::Version),
                _ => self.wait(now, LinkFailure::Rejected),
            }
            return true;
        }
        let msg = match proto::decode_hub(bytes) {
            Ok(msg) => msg,
            Err(_) if matches!(self.phase, Phase::Redeeming) => {
                self.join_failed(JoinError::BadAnswer);
                return true;
            }
            Err(FrameError::Version) => {
                self.needs_link(LinkFailure::Version);
                return true;
            }
            Err(_) => {
                self.fleet.reset_cursor();
                self.wait(now, LinkFailure::Malformed);
                return true;
            }
        };
        if matches!(self.phase, Phase::Redeeming) {
            match msg {
                HubFrontMsg::Redeemed {
                    frontend_id,
                    secret,
                    display_name,
                    ..
                } => {
                    let Some(join) = self.enrollment.take() else {
                        return false;
                    };
                    self.enrolled(Saved::from_redeemed(
                        join.target,
                        frontend_id,
                        secret,
                        display_name,
                    ));
                }
                HubFrontMsg::Error {
                    code: ErrorCode::Refused,
                    about,
                } => self.join_failed(match about.as_deref() {
                    Some("refused") => JoinError::Refused,
                    Some("full" | "owner_full" | "unavailable") => JoinError::Unavailable,
                    _ => JoinError::BadAnswer,
                }),
                HubFrontMsg::Error { .. } | HubFrontMsg::Bye { .. } => {
                    self.join_failed(JoinError::BadAnswer)
                }
                _ => return false,
            }
            return true;
        }
        let config = self.config;
        let jitter = self.jitter;
        let wake = |attempt, why| {
            if why == ReadError::Unavailable {
                // Without an exact reader signal, poll at the backoff limit.
                // Full jitter can be zero and cause an immediate failure loop.
                now.checked_add(backoff_limit(config, attempt).max(1))
            } else {
                Some(now.saturating_add(backoff(config, attempt, jitter)))
            }
        };
        match msg {
            HubFrontMsg::Attached {
                caps,
                frontend_id,
                display_name,
            } if matches!(self.phase, Phase::Attaching) => {
                self.phase = Phase::Attached { caps };
                self.status.frontend_id = frontend_id;
                self.status.display_name = display_name;
                self.status.last_error = None;
                self.attempt = 0;
                self.feeds.attached(&self.fleet);
                // At-least-once: unacked actions go again with the same op
                // id; the hub's dedup book makes them exactly-once.
                let timeout = self.config.action_timeout_ms;
                let mut again = Vec::new();
                for entry in &mut self.outbox {
                    if !matches!(entry.state, OpState::Acked(_)) {
                        entry.state = OpState::Sending;
                        entry.deadline = now.saturating_add(timeout);
                        again.push(entry.frame.clone());
                    }
                }
                for frame in again {
                    self.send(&frame);
                }
            }
            HubFrontMsg::Snapshot { snapshot, devices } => {
                let previous = self.fleet.snapshot(snapshot, devices);
                let frames = self.feeds.reconcile_snapshot(&previous, &self.fleet);
                self.send_many(frames);
            }
            HubFrontMsg::Event { seq, event } => {
                let (id, changes_sessions, removes_session) = match &event {
                    Event::SessionUpsert(session) => (Some(session.id.clone()), true, false),
                    Event::SessionRemoved { id } => (Some(id.clone()), true, true),
                    Event::SlotUpsert(slot) => (slot.current_session.clone(), false, false),
                    _ => (None, false, false),
                };
                let visible = changes_sessions.then(|| self.feeds.visible_keys(&self.fleet));
                if !self.fleet.apply(seq, event) {
                    return false;
                }
                if let Some(visible) = &visible {
                    let removed = if removes_session { id.as_deref() } else { None };
                    let frames = self.feeds.reconcile(&self.fleet, visible, false, removed);
                    self.send_many(frames);
                }
                if let Some(id) = id {
                    self.feeds.fleet_changed(&self.fleet, &[&id]);
                }
            }
            HubFrontMsg::Resync { reason } => {
                self.fleet.awaiting_snapshot = true;
                if reason == Resync::Restarted {
                    // The hub's dedup book died with its epoch: unacked
                    // actions show as unknown and are never re-sent.
                    for entry in &mut self.outbox {
                        if !matches!(entry.state, OpState::Acked(_)) {
                            entry.state = OpState::Acked(ActionOutcome::Unknown);
                        }
                    }
                }
            }
            HubFrontMsg::Devices { devices } => self.fleet.devices = devices,
            HubFrontMsg::Ping => {
                self.send(&FrontMsg::Pong);
                return false;
            }
            HubFrontMsg::Error {
                code: ErrorCode::Other,
                ..
            } if matches!(self.phase, Phase::Attaching)
                && self
                    .saved
                    .as_ref()
                    .is_some_and(|s| matches!(s.target, Target::Ws { .. })) =>
            {
                self.needs_link(LinkFailure::Auth)
            }
            HubFrontMsg::Error { code, .. } => self.status.last_error = Some(code),
            HubFrontMsg::Bye {
                reason: reason @ (Bye::Revoked | Bye::NotOwner | Bye::Version),
            } => self.needs_link(LinkFailure::Bye(reason)),
            HubFrontMsg::Bye { reason } => self.wait(now, LinkFailure::Bye(reason)),
            HubFrontMsg::Items { req, page } => {
                let frames = self.feeds.read(req, page, &self.fleet);
                self.send_many(frames);
            }
            HubFrontMsg::ItemsFailed { req, why } => self.feeds.failed(req, why, wake),
            HubFrontMsg::Live { session, page } => self.feeds.live(session, page),
            HubFrontMsg::WatchEnded { session, why } => self.feeds.watch_ended(session, why, wake),
            HubFrontMsg::ActionAck { op, outcome } => {
                // An ack for an op not in the outbox (evicted, or a
                // duplicate) is ignored; a late ack still settles a timed
                // out entry.
                if let Some(entry) = self.outbox.iter_mut().find(|entry| entry.op == op) {
                    entry.state = OpState::Acked(outcome);
                }
            }
            _ => return false,
        }
        true
    }

    fn send(&mut self, msg: &FrontMsg) {
        self.transport.send(proto::encode(msg));
    }
    fn send_many(&mut self, msgs: Vec<FrontMsg>) {
        for msg in msgs {
            self.send(&msg);
        }
    }

    fn pump(&mut self) {
        if matches!(&self.phase, Phase::Attached { caps } if caps.iter().any(|cap| cap == CAP_ITEMS))
        {
            let frames = self.feeds.pump(&self.fleet);
            self.send_many(frames);
        }
    }

    fn stop(&mut self) {
        self.transport.close();
        self.feeds.disconnected();
    }

    fn needs_link(&mut self, why: LinkFailure) {
        self.stop();
        self.phase = Phase::NeedsLink { why };
    }

    fn wait(&mut self, now: u64, why: LinkFailure) {
        self.stop();
        self.phase = Phase::Waiting {
            until: now.saturating_add(backoff(self.config, self.attempt, self.jitter)),
            attempt: self.attempt.saturating_add(1),
            why,
        };
    }

    fn connect(&mut self, attempt: u32) {
        let Some(saved) = &self.saved else {
            return;
        };
        let to = match &saved.target {
            Target::Tcp(tcp) => Endpoint::Tcp {
                agent: &tcp.agent,
                pin: tcp.pin.as_deref(),
            },
            Target::Ws { url } => {
                if let Err(err) = check_ws(url) {
                    self.status.link_error = Some(err);
                    self.phase = Phase::NeedsLink {
                        why: LinkFailure::Rejected,
                    };
                    return;
                }
                Endpoint::Ws { url }
            }
        };
        self.attempt = attempt;
        self.phase = Phase::Connecting { attempt };
        self.transport.open(to);
    }

    fn clear_account(&mut self) {
        self.saved = None;
        self.enrollment = None;
        self.fleet = Fleet::default();
        self.feeds = self.feeds.empty_account();
        self.outbox.clear();
        self.status = Status::default();
    }

    fn enrollment_deadline(&self) -> Option<u64> {
        self.enrollment.as_ref()?.deadline
    }

    fn enrollment_expired(&self, now: u64) -> bool {
        self.enrollment_deadline().is_some_and(|at| now >= at)
    }

    fn join(&mut self, link: JoinLink, name: String, ws: Option<String>, now: u64) {
        let target = match ws {
            Some(url) => check_ws(&url).map(|()| Target::Ws { url }),
            None => link.for_desktop().map(Target::Tcp),
        };
        let target = match target {
            Ok(target) => target,
            Err(err) => {
                self.status.link_error = Some(err);
                return;
            }
        };
        if !matches!(self.phase, Phase::NoCredentials { .. }) {
            self.stop();
        }
        self.store.forget();
        self.clear_account();
        self.phase = Phase::Redeeming;
        match &target {
            Target::Tcp(tcp) => {
                self.transport
                    .redeem(&tcp.hook, tcp.pin.as_deref(), &link.code, &name)
            }
            Target::Ws { url } => self.transport.open(Endpoint::Ws { url }),
        }
        self.enrollment = Some(Enrollment {
            deadline: matches!(&target, Target::Ws { .. })
                .then(|| now.saturating_add(WS_REDEEM_TIMEOUT_MS)),
            target,
            code: link.code,
            name,
        });
    }

    fn join_failed(&mut self, why: JoinError) {
        self.enrollment = None;
        self.transport.close();
        self.phase = Phase::NoCredentials { why: Some(why) };
    }

    fn enrolled(&mut self, result: Result<Saved, JoinError>) {
        let saved = match result {
            Ok(saved) => saved,
            Err(why) => {
                self.join_failed(why);
                return;
            }
        };
        self.status.unsaved = !self.store.save(&saved);
        self.status.display_name.clone_from(&saved.display_name);
        self.status.frontend_id.clone_from(&saved.frontend_id);
        if matches!(saved.target, Target::Ws { .. }) {
            self.transport.close();
        }
        self.saved = Some(saved);
        self.connect(0);
    }
}
