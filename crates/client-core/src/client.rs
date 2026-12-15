use std::collections::VecDeque;

use crate::attachments::{AttachmentOutcome, AttachmentProgress, AttachmentView, Attachments};
use crate::proto::{
    self, ActionOutcome, AnswerId, Bye, CAP_ACTIONS, CAP_ATTACHMENTS, CAP_DEVICES, CAP_FILES,
    CAP_FLEET, CAP_INTERRUPT, CAP_ITEMS, CAP_LIMIT_WINDOWS, CAP_UNREAD, ClientInfo, ErrorCode,
    FrameError, FrontMsg, HubFrontMsg, QuestionReply, ReadError,
};
use crate::protocol_fleet::{Behavior, Event, InteractionKey, Resync};
use crate::{
    Down, Endpoint, FeedKey, Feeds, Fleet, Host, JoinError, JoinLink, LinkError, LinkEvent,
    ReadWindow, Saved, Store, Target, Transport, Unread, check_ws, tree,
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
    /// the hub classifies. `echo` is the caller-generated correlation token
    /// (TASK-112, `[a-z0-9]{1,32}`): the local echo of the prompt is marked
    /// delivered when the transcript mirror shows it; reused on resend.
    Submit {
        session: String,
        text: String,
        echo: Option<String>,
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
    /// Write Esc into the session's console (TASK-112); needs the hub's
    /// `interrupt` capability ([`crate::Client::interrupt_capable`]).
    Interrupt {
        session: String,
    },
    /// A file for the session (TASK-112); needs the hub's `files`
    /// capability ([`crate::Client::files_capable`]). Chunks go one in
    /// flight, paced by the hub's `file_progress`; the one `action_ack` is
    /// the outcome. A reconnect before it ends the op `Unknown`; a retry
    /// is the user's.
    SendFile {
        session: String,
        name: String,
        bytes: Vec<u8>,
        caption: String,
    },
    /// Select one session for its private attachment list (TASK-128);
    /// needs the hub's `attachments` capability.
    WatchAttachments {
        session: String,
    },
    /// Drop the selected session's attachment list.
    UnwatchAttachments,
    /// Download one attachment of the selected session (one at a time).
    DownloadAttachment {
        session: String,
        id: String,
    },
    /// Cancel the download in flight; no further blocks are requested.
    CancelAttachmentDownload,
}

/// What an outbox entry is, for the UI (the text of a submit is not kept).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum OpKind {
    Submit {
        session: String,
        echo: Option<String>,
    },
    Decide {
        key: InteractionKey,
    },
    Answer {
        key: InteractionKey,
    },
    Interrupt {
        session: String,
    },
    File {
        session: String,
        name: String,
    },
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

/// A submitted prompt's local echo (TASK-112): rendered at once, marked
/// delivered when the transcript mirror shows the session consumed it.
/// Lives in memory for the app's run; cleared with the account.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Echo {
    pub echo: String,
    pub session: String,
    pub text: String,
    pub state: EchoState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EchoState {
    /// Queued in the outbox, not acked yet.
    Pending,
    /// The hub handed it to the session agent.
    Sent,
    /// The transcript mirror carries its token: the session consumed it.
    /// Never downgraded by a later ack.
    Delivered,
    /// The hub refused it; the notice is the topic's exact one.
    Failed(String),
    /// The outcome was lost (a hub restart, a timeout): no delivery proof.
    Unknown,
}

impl Echo {
    /// A state that will not change again; only these leave the book.
    fn finished(&self) -> bool {
        matches!(
            self.state,
            EchoState::Delivered | EchoState::Failed(_) | EchoState::Unknown
        )
    }
}

/// Echoes kept per session; finished ones are evicted first, and with only
/// unfinished ones the oldest becomes `Unknown` (visible), never silently
/// gone.
const MAX_ECHOES: usize = 32;

/// The one file upload in flight (TASK-112): its bytes and how far they
/// went. The hub paces the chunks with `file_progress`; the op's outbox
/// entry carries the `file_start` frame and settles by the one
/// `action_ack`.
struct Upload {
    op: u64,
    bytes: Vec<u8>,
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
    unread: Unread,
    delivery: crate::delivery::Delivery,
    attachments: Attachments,
    attachment_req: u64,
    outbox: VecDeque<PendingOp>,
    upload: Option<Upload>,
    echoes: VecDeque<Echo>,
    /// The echo the overflow last marked `Unknown` (TASK-112): spared from
    /// eviction while it is the newest such mark ([`Self::push_echo`]).
    echo_spared: Option<(String, String)>,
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
            unread: Unread::default(),
            delivery: Default::default(),
            attachments: Attachments::default(),
            attachment_req: seed,
            outbox: VecDeque::new(),
            upload: None,
            echoes: VecDeque::new(),
            echo_spared: None,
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
    pub fn telegram_delivery(&self) -> &[proto::TelegramDestination] {
        &self.delivery.rows
    }

    pub fn unread(&self) -> &Unread {
        &self.unread
    }

    /// Resolve an explicit jump to an exact answer, loading at most one
    /// page if absent. `Feeds::preview` distinguishes loading and failure
    /// from a target already available in the ordinary window.
    pub fn jump_unread(&mut self, key: &FeedKey) -> Option<AnswerId> {
        let root = self.fleet.sessions.get(&key.session)?;
        let topic = self.unread.fresh(root.slot, &key.session)?;
        if key.agent.is_some() || self.feeds.get(key)?.removed || topic.count == 0 {
            return None;
        }
        let first = topic.first?;
        self.feeds.jump(key, topic.generation, first);
        self.pump();
        self.rev += 1;
        Some(first)
    }

    pub fn cancel_preview(&mut self) {
        if self.feeds.cancel_preview() {
            self.rev += 1;
        }
    }

    /// Capture with the displayed rows. A delayed layout callback from a
    /// previous window, link or private replacement cannot acknowledge them.
    pub fn read_window(&self, key: &FeedKey) -> Option<ReadWindow> {
        let root = self.fleet.sessions.get(&key.session)?;
        let topic = self.unread.fresh(root.slot, &key.session)?;
        let feed = self.feeds.window(key)?;
        if key.agent.is_some() || feed.removed || feed.missing || topic.count == 0 {
            return None;
        }
        Some(self.unread.window(feed))
    }

    /// One actual visibility sample. Never queued, replayed or optimistically
    /// applied; only the owner's next replacement can change the count.
    pub fn viewed(&mut self, key: &FeedKey, window: ReadWindow, ids: &[AnswerId]) {
        if self.read_window(key) != Some(window) {
            return;
        }
        if let Some(root) = self.fleet.sessions.get(&key.session)
            && let Some(feed) = self.feeds.window(key)
        {
            let frames = self
                .unread
                .viewed(feed, root.slot, &key.session, window, ids);
            self.send_many(frames);
        }
    }

    fn reset_unread(&mut self, key: &FeedKey) {
        if self.unread.supported()
            && key.agent.is_none()
            && let Some(root) = self.fleet.sessions.get(&key.session)
        {
            self.unread.reset(root.slot, &key.session);
        }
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

    /// The attached hub accepts `interrupt` frames (TASK-112). An old hub
    /// does not: the client hides the control instead of erroring.
    pub fn interrupt_capable(&self) -> bool {
        matches!(&self.phase, Phase::Attached { caps } if caps.iter().any(|cap| cap == CAP_INTERRUPT))
    }

    /// The attached hub accepts file uploads (TASK-112). An old hub does
    /// not: the client hides the attach control instead of erroring.
    pub fn files_capable(&self) -> bool {
        matches!(&self.phase, Phase::Attached { caps } if caps.iter().any(|cap| cap == CAP_FILES))
    }

    /// The attached hub sends private attachment lists (TASK-128).
    pub fn attachments_capable(&self) -> bool {
        self.attachments.capable()
    }

    /// The selected attachment session, if any.
    pub fn selected_attachment_session(&self) -> Option<&str> {
        self.attachments.selected()
    }

    /// Downloadable attachments of the selected session.
    pub fn attachment_views(&self) -> &[AttachmentView] {
        self.attachments.entries()
    }

    /// Ids that disappeared (expired or invalidated): show a fixed
    /// unavailable notice without the old metadata.
    pub fn missing_attachments(&self) -> &[String] {
        self.attachments.missing()
    }

    /// The active download progress, if any.
    pub fn attachment_progress(&self) -> Option<AttachmentProgress> {
        self.attachments.progress()
    }

    /// Peeks at a finished or failed download by id without consuming it.
    pub fn attachment_result(&self, id: &str) -> Option<&AttachmentOutcome> {
        self.attachments.result(id)
    }

    /// Takes a finished download's one result by id.
    pub fn take_attachment_result(&mut self, id: &str) -> Option<AttachmentOutcome> {
        self.attachments.take_result(id)
    }

    /// A file upload is in flight (TASK-112): the attach control shows it.
    pub fn uploading(&self) -> bool {
        self.upload.is_some()
    }

    /// The local echoes of `session`, oldest first (TASK-112).
    pub fn echoes(&self, session: &str) -> Vec<Echo> {
        self.echoes
            .iter()
            .filter(|echo| echo.session == session)
            .cloned()
            .collect()
    }

    /// Dismiss or recover exactly one refused submit. The UI checks for a
    /// conflicting draft before taking it. This never dispatches an action
    /// and never consumes a timeout that could still be confirmed.
    pub fn take_failed_echo(&mut self, session: &str, token: &str) -> Option<Echo> {
        let at = self.echoes.iter().position(|echo| {
            echo.session == session
                && echo.echo == token
                && matches!(echo.state, EchoState::Failed(_))
        })?;
        let echo = self.echoes.remove(at)?;
        if self
            .echo_spared
            .as_ref()
            .is_some_and(|(s, t)| s == session && t == token)
        {
            self.echo_spared = None;
        }
        self.rev += 1;
        Some(echo)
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
        [wake, ack, self.delivery.wake(), self.attachments.wake()]
            .into_iter()
            .flatten()
            .min()
    }

    pub fn on_tick(&mut self, now_ms: u64, jitter: u32) {
        self.jitter = jitter;
        let mut changed = self.delivery.tick(now_ms);
        changed |= self.attachments.tick(now_ms);
        let mut timed_out = Vec::new();
        for entry in &mut self.outbox {
            if entry.state == OpState::Sending && now_ms >= entry.deadline {
                entry.state = OpState::Unknown;
                changed = true;
                if let OpKind::Submit {
                    session,
                    echo: Some(token),
                } = &entry.kind
                {
                    timed_out.push((session.clone(), token.clone()));
                }
            }
        }
        for (session, token) in timed_out {
            self.settle_echo(&session, &token, &ActionOutcome::Unknown);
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
            Command::Submit {
                session,
                text,
                echo,
            } => {
                let kind = OpKind::Submit {
                    session: session.clone(),
                    echo: echo.clone(),
                };
                let queued = self.act(now_ms, kind, |op| FrontMsg::Submit {
                    op,
                    session: session.clone(),
                    text: text.clone(),
                    echo: echo.clone(),
                });
                if queued && let Some(token) = echo {
                    self.push_echo(Echo {
                        echo: token,
                        session,
                        text,
                        state: EchoState::Pending,
                    });
                }
            }
            Command::Decide { key, behavior } => {
                let kind = OpKind::Decide { key: key.clone() };
                self.act(now_ms, kind, |op| FrontMsg::Decide { op, key, behavior });
            }
            Command::Answer { key, reply } => {
                let kind = OpKind::Answer { key: key.clone() };
                self.act(now_ms, kind, |op| FrontMsg::Answer { op, key, reply });
            }
            Command::Interrupt { session } => {
                let kind = OpKind::Interrupt {
                    session: session.clone(),
                };
                self.act(now_ms, kind, |op| FrontMsg::Interrupt { op, session });
            }
            Command::SendFile {
                session,
                name,
                bytes,
                caption,
            } => self.send_file(now_ms, session, name, bytes, caption),
            Command::WatchAttachments { session } => {
                let req = self.next_attachment_req();
                if let Some(frame) = self.attachments.select(&session, req, &self.fleet, now_ms) {
                    self.send(&frame);
                } else {
                    self.status.last_error = Some(ErrorCode::Unsupported);
                }
            }
            Command::UnwatchAttachments => {
                let req = self.next_attachment_req();
                if let Some(frame) = self.attachments.unwatch(req, &self.fleet, now_ms) {
                    self.send(&frame);
                }
            }
            Command::DownloadAttachment { session, id } => {
                let req = self.next_attachment_req();
                if let Some(frame) =
                    self.attachments
                        .start_download(&session, &id, req, &self.fleet, now_ms)
                {
                    self.send(&frame);
                }
            }
            Command::CancelAttachmentDownload => self.attachments.cancel_download(),
        }
        self.pump();
        self.rev += 1;
    }

    /// Queues one action and sends it; `true` when it was queued. Without
    /// the hub's `actions` capability the command is a local no-op
    /// (`Unsupported`): an old hub stays read-only. A full outbox of only
    /// unacked entries refuses too: evicting a `Sending` entry would orphan
    /// its echo and its late ack (TASK-112).
    fn act(&mut self, now_ms: u64, kind: OpKind, frame: impl FnOnce(u64) -> FrontMsg) -> bool {
        if !matches!(&self.phase, Phase::Attached { caps } if caps.iter().any(|cap| cap == CAP_ACTIONS))
        {
            self.status.last_error = Some(ErrorCode::Unsupported);
            return false;
        }
        if !self.make_outbox_room() {
            self.status.last_error = Some(ErrorCode::Unsupported);
            return false;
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
        true
    }

    /// Room for one more outbox entry: the oldest settled entries go first;
    /// a `Sending`/`Unknown`-deadline entry is never evicted (it still owes
    /// its timeout, its late ack and its echo). `false`: the outbox is all
    /// unsettled, the caller refuses the new action.
    fn make_outbox_room(&mut self) -> bool {
        while self.outbox.len() >= MAX_OUTBOX {
            let settled = self
                .outbox
                .iter()
                .position(|entry| matches!(entry.state, OpState::Acked(_)))
                .or_else(|| {
                    self.outbox
                        .iter()
                        .position(|entry| entry.state == OpState::Unknown)
                });
            match settled {
                Some(at) => {
                    self.outbox.remove(at);
                }
                None => return false,
            }
        }
        true
    }

    /// Books the echo of a queued submit (TASK-112), enforcing
    /// [`MAX_ECHOES`] per session. The overflow policy, explicitly:
    /// finished echoes leave oldest-first; when only unfinished ones are
    /// left, the oldest is MARKED `Unknown` (visible) — never dropped — and
    /// the book may run over the cap until a later push. A record the
    /// overflow marked is spared while it is the newest such mark: it
    /// survives the push that marked it and the next one, so two quick
    /// submits cannot make it vanish unseen.
    fn push_echo(&mut self, echo: Echo) {
        let session = echo.session.clone();
        self.echoes.push_back(echo);
        loop {
            let count = self
                .echoes
                .iter()
                .filter(|echo| echo.session == session)
                .count();
            if count <= MAX_ECHOES {
                break;
            }
            if let Some(at) = self.echoes.iter().position(|echo| {
                echo.session == session
                    && echo.finished()
                    && self
                        .echo_spared
                        .as_ref()
                        .is_none_or(|(of, token)| of != &echo.session || token != &echo.echo)
            }) {
                self.echoes.remove(at);
                continue;
            }
            // Nothing evictable: mark the oldest unfinished one and stop.
            // Further marks this push would buy nothing (the marked record
            // is spared), they would only hide more pending prompts.
            if let Some(oldest) = self
                .echoes
                .iter_mut()
                .find(|echo| echo.session == session && !echo.finished())
            {
                oldest.state = EchoState::Unknown;
                self.echo_spared = Some((oldest.session.clone(), oldest.echo.clone()));
            }
            break;
        }
    }

    /// Moves the echo `token` of `session` by the ack's outcome. A late ack
    /// never downgrades `Delivered`; a `Typed` ack is a command, which has
    /// no echo.
    fn settle_echo(&mut self, session: &str, token: &str, outcome: &ActionOutcome) {
        let Some(echo) = self
            .echoes
            .iter_mut()
            .find(|echo| echo.session == session && echo.echo == token)
        else {
            return;
        };
        match outcome {
            ActionOutcome::Accepted if echo.state != EchoState::Delivered => {
                echo.state = EchoState::Sent;
            }
            ActionOutcome::Refused { notice, .. } if echo.state != EchoState::Delivered => {
                echo.state = EchoState::Failed(notice.clone());
            }
            ActionOutcome::Unknown if echo.state != EchoState::Delivered => {
                echo.state = EchoState::Unknown;
            }
            ActionOutcome::Typed { .. } => {
                self.echoes
                    .retain(|echo| !(echo.session == session && echo.echo == token));
            }
            _ => {}
        }
    }

    /// A file upload (TASK-112): the `file_start` goes now, the chunks
    /// follow one `file_progress` at a time. Local refusals (no
    /// capability, another upload in flight, over [`MAX_FRONT_FILE`]) are
    /// `last_error`, never a frame.
    fn send_file(
        &mut self,
        now_ms: u64,
        session: String,
        name: String,
        bytes: Vec<u8>,
        caption: String,
    ) {
        let capable = matches!(&self.phase, Phase::Attached { caps } if caps.iter().any(|cap| cap == CAP_ACTIONS) && caps.iter().any(|cap| cap == CAP_FILES));
        if !capable
            || self.upload.is_some()
            || bytes.len() as u64 > proto::MAX_FRONT_FILE
            || !self.make_outbox_room()
        {
            self.status.last_error = Some(ErrorCode::Unsupported);
            return;
        }
        let op = self.next_op;
        self.next_op = self.next_op.wrapping_add(1);
        let size = bytes.len() as u64;
        let frame = FrontMsg::FileStart {
            op,
            session: session.clone(),
            name: name.clone(),
            size,
            text: caption,
        };
        self.send(&frame);
        self.outbox.push_back(PendingOp {
            op,
            kind: OpKind::File { session, name },
            frame,
            deadline: now_ms.saturating_add(self.config.action_timeout_ms),
            state: OpState::Sending,
        });
        // An upload is paced by the hub, not by the ack deadline: a big
        // file takes minutes. The deadline only covers the silence after
        // the last chunk; each progress pushes it forward.
        self.upload = Some(Upload { op, bytes });
    }

    /// The hub took the chunk at `next_offset`: send the next one
    /// (TASK-112). A progress of no open upload is ignored.
    fn on_file_progress(&mut self, op: u64, next_offset: u64, now_ms: u64) {
        let Some(upload) = &mut self.upload else {
            return;
        };
        if upload.op != op {
            return;
        }
        let start = usize::try_from(next_offset).unwrap_or(usize::MAX);
        if start >= upload.bytes.len() {
            return;
        }
        let end = (start + proto::FRONT_FILE_CHUNK).min(upload.bytes.len());
        let frame = proto::file_chunk_frame(op, next_offset, &upload.bytes[start..end]);
        self.send(&frame);
        if let Some(entry) = self.outbox.iter_mut().find(|entry| entry.op == op) {
            entry.deadline = now_ms.saturating_add(self.config.action_timeout_ms);
        }
    }

    /// The transcript mirror really took these tokens into a ROOT feed:
    /// their echoes are delivered, whatever the ack said or will say
    /// (TASK-112). The pairs come from the feeds AFTER a page was accepted
    /// ([`Feeds::read`]/[`Feeds::live`]): a rejected or child page never
    /// confirms, and the match is the exact `(root session, token)` — a
    /// token is 16 random hex digits generated per submit, so an exact
    /// match is proof; text is never compared.
    fn confirm_echoes(&mut self, confirmed: &[(String, String)]) {
        for (session, token) in confirmed {
            for echo in &mut self.echoes {
                if echo.session == *session
                    && echo.echo == *token
                    && matches!(
                        echo.state,
                        EchoState::Pending | EchoState::Sent | EchoState::Unknown
                    )
                {
                    echo.state = EchoState::Delivered;
                }
            }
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
                    // A disconnect between Resync and Snapshot left no
                    // resumable fleet. An empty replay cannot repair it.
                    since: self
                        .fleet
                        .cursor()
                        .filter(|_| !self.fleet.awaiting_snapshot),
                    caps: [
                        CAP_FLEET,
                        CAP_DEVICES,
                        CAP_ITEMS,
                        CAP_UNREAD,
                        proto::CAP_TELEGRAM_DELIVERY,
                        CAP_LIMIT_WINDOWS,
                        CAP_FILES,
                        CAP_ATTACHMENTS,
                    ]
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
                self.delivery = Default::default();
                self.unread.attach(proto::supports_unread(&caps));
                self.attachments.attached(&caps);
                if !self.unread.supported() {
                    self.feeds.forget_bindings();
                }
                self.phase = Phase::Attached { caps };
                self.status.frontend_id = frontend_id;
                self.status.display_name = display_name;
                self.status.last_error = None;
                self.attempt = 0;
                self.feeds.attached(&self.fleet);
                // An upload never survives its link (the hub aborted the
                // assembly with it): free its bytes whatever the outbox
                // still remembers; the loop below ends the op `Unknown`.
                self.upload = None;
                // At-least-once: unacked actions go again with the same op
                // id; the hub's dedup book makes them exactly-once.
                let timeout = self.config.action_timeout_ms;
                let mut again = Vec::new();
                for entry in &mut self.outbox {
                    if matches!(entry.state, OpState::Acked(_)) {
                        continue;
                    }
                    // No silent restart of an upload: the op ends `Unknown`
                    // and a retry is the user's (TASK-112).
                    if matches!(entry.kind, OpKind::File { .. }) {
                        entry.state = OpState::Acked(ActionOutcome::Unknown);
                        continue;
                    }
                    entry.state = OpState::Sending;
                    entry.deadline = now.saturating_add(timeout);
                    again.push(entry.frame.clone());
                }
                for frame in again {
                    self.send(&frame);
                }
                // A replay resumes the selected list; a snapshot follows
                // on resync and resumes it then too.
                if !self.fleet.awaiting_snapshot {
                    self.resume_attachments(now);
                }
            }
            HubFrontMsg::TelegramDelivery {
                epoch,
                revision,
                destinations,
            } if matches!(&self.phase, Phase::Attached { caps } if caps.iter().any(|c| c == proto::CAP_TELEGRAM_DELIVERY))
                && !self.fleet.awaiting_snapshot
                && self.fleet.cursor().is_some_and(|c| c.epoch == epoch) =>
            {
                self.delivery.receive(epoch, revision, destinations, now);
            }
            HubFrontMsg::Unread {
                cursor,
                revision,
                topics,
            } if matches!(self.phase, Phase::Attached { .. }) && self.unread.supported() => {
                self.unread.receive(&self.fleet, cursor, revision, topics);
            }
            HubFrontMsg::Snapshot { snapshot, devices } => {
                let previous = self.fleet.snapshot(snapshot, devices);
                self.unread.reconcile(&self.fleet);
                let frames = self.feeds.reconcile_snapshot(&previous, &self.fleet);
                self.send_many(frames);
                if let Some(req) = self.attachments.fleet_changed(&self.fleet) {
                    self.send(&FrontMsg::UnwatchAttachments { req });
                }
                self.resume_attachments(now);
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
                self.unread.reconcile(&self.fleet);
                if let Some(visible) = &visible {
                    let removed = if removes_session { id.as_deref() } else { None };
                    let frames = self.feeds.reconcile(&self.fleet, visible, false, removed);
                    self.send_many(frames);
                }
                if let Some(id) = id {
                    self.feeds.fleet_changed(&self.fleet, &[&id]);
                }
                if let Some(req) = self.attachments.fleet_changed(&self.fleet) {
                    self.send(&FrontMsg::UnwatchAttachments { req });
                }
            }
            HubFrontMsg::Resync { reason } => {
                self.fleet.awaiting_snapshot = true;
                self.feeds.cancel_preview();
                self.unread.suspend();
                self.delivery.rows.clear();
                self.attachments.resync();
                if reason == Resync::Restarted {
                    // The hub's dedup book died with its epoch: unacked
                    // actions show as unknown and are never re-sent.
                    for entry in &mut self.outbox {
                        if !matches!(entry.state, OpState::Acked(_)) {
                            entry.state = OpState::Acked(ActionOutcome::Unknown);
                        }
                    }
                    // Unconfirmed echoes lose their delivery proof; a
                    // delivered one stays delivered.
                    for echo in &mut self.echoes {
                        if matches!(echo.state, EchoState::Pending | EchoState::Sent) {
                            echo.state = EchoState::Unknown;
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
                if page.reset
                    && let Some(key) = self.feeds.read_key(req).cloned()
                {
                    self.reset_unread(&key);
                }
                let (frames, confirmed) = self.feeds.read(req, page, &self.fleet);
                self.send_many(frames);
                self.confirm_echoes(&confirmed);
            }
            HubFrontMsg::ItemsFailed { req, why } => self.feeds.failed(req, why, wake),
            HubFrontMsg::Live { session, page } => {
                if page.reset {
                    let key = FeedKey {
                        session: session.clone(),
                        agent: None,
                    };
                    if self.feeds.get(&key).is_some_and(|feed| feed.watching) {
                        if self.feeds.preview(&key).is_some() {
                            self.feeds.invalidate_preview();
                        }
                        self.reset_unread(&key);
                    }
                }
                let confirmed = self.feeds.live(session, page);
                self.confirm_echoes(&confirmed);
            }
            HubFrontMsg::WatchEnded { session, why } => self.feeds.watch_ended(session, why, wake),
            HubFrontMsg::FileProgress { op, next_offset } => {
                self.on_file_progress(op, next_offset, now);
            }
            HubFrontMsg::Attachments { .. } => {
                self.attachments.on_attachments(msg, &self.fleet, now);
            }
            HubFrontMsg::AttachmentChunk {
                req,
                session,
                id,
                offset,
                data,
            } => {
                if let Some(frame) = self.attachments.on_chunk(
                    req,
                    &session,
                    &id,
                    offset,
                    &data,
                    now,
                    &mut self.attachment_req,
                ) {
                    self.send(&frame);
                }
            }
            HubFrontMsg::AttachmentFailed { req, why } => {
                self.attachments.on_failed(req, why);
            }
            HubFrontMsg::ActionAck { op, outcome } => {
                // An ack for an op not in the outbox (evicted, or a
                // duplicate) is ignored; a late ack still settles a timed
                // out entry.
                if self.upload.as_ref().is_some_and(|upload| upload.op == op) {
                    self.upload = None;
                }
                if let Some(entry) = self.outbox.iter_mut().find(|entry| entry.op == op) {
                    entry.state = OpState::Acked(outcome.clone());
                    if let OpKind::Submit {
                        session,
                        echo: Some(token),
                    } = &entry.kind
                    {
                        let (session, token) = (session.clone(), token.clone());
                        self.settle_echo(&session, &token, &outcome);
                    }
                }
            }
            _ => return false,
        }
        true
    }

    fn next_attachment_req(&mut self) -> u64 {
        self.attachment_req = self.attachment_req.wrapping_add(1);
        self.attachment_req
    }

    fn resume_attachments(&mut self, now: u64) {
        let req = self.next_attachment_req();
        if let Some(frame) = self.attachments.resume(&self.fleet, req, now) {
            self.send(&frame);
        }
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
            let frames = self.feeds.bind(&self.fleet, &self.unread);
            self.send_many(frames);
            let frames = self.feeds.pump(&self.fleet);
            self.send_many(frames);
        }
    }

    fn stop(&mut self) {
        self.transport.close();
        self.feeds.disconnected();
        self.unread.suspend();
        self.delivery = Default::default();
        self.attachments.disconnected();
        // The hub aborted the link's upload assembly with the link; its
        // bytes are dead weight from here on (TASK-112).
        self.upload = None;
    }

    fn needs_link(&mut self, why: LinkFailure) {
        self.stop();
        self.unread.attach(false);
        self.feeds.forget_bindings();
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
                    self.needs_link(LinkFailure::Rejected);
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
        self.delivery = Default::default();
        self.unread.attach(false);
        self.attachments.clear_account();
        self.outbox.clear();
        self.upload = None;
        self.echoes.clear();
        self.echo_spared = None;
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
