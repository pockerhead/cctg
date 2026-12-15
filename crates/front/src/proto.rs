//! The frames of the frontend link (TASK-101): [`FrontMsg`] from a client,
//! [`HubFrontMsg`] from the hub. Every frame is one JSON object with `"v"`
//! ([`VERSION`]) and `"type"`.
//!
//! Transport:
//! - TCP (the agent listener, TLS with the hub's pin): after the agent
//!   `hello` (`"v":1` of the agent wire) every line is one frame plus `\n`;
//!   a refused `hello` is answered with the agent wire's
//!   `{"v":1,"type":"rejected","reason":..}`.
//! - WebSocket: one text message is one frame; a binary message is answered
//!   with `error{malformed}`.
//!
//! Then `attach_frontend{since, caps}`, `attached`, a `snapshot` (or the
//! missed `event`s, or `resync` and a `snapshot`), live `event`s, `devices`
//! on enroll and revoke, `ping`/`pong` both ways, `bye{reason}` before the
//! hub closes. A frame of an unknown type gets `error{unknown_type}` and the
//! link stays.
//!
//! Compatibility forward: new fields only with `#[serde(default)]`; a new
//! frame type, a new variant of [`fleet::Event`] or of an enum inside it goes
//! only to a client that announced the matching capability in
//! `attach_frontend.caps`. A client that cannot read a hub frame
//! ([`FrameError::Malformed`]) reconnects with `since: None`.
//!
//! Transcript (TASK-102, capability [`CAP_ITEMS`]): a client sends
//! `read_items`, `watch` and `unwatch` only when `attached.caps` holds
//! `items`; the hub sends `items`, `items_failed`, `live` and `watch_ended`
//! only in answer to them.
//! - `read_items{req, session, agent?, at}` gives one page forward
//!   (`at: {"dir":"from","from":N}`) or back (`{"dir":"before","to":N|null}`)
//!   of a session's main transcript or of its subagent `agent`: one `items`
//!   or one `items_failed` with the same `req`. Items inside a page are always
//!   in rising `(offset, index)` order, `before` pages too. A line whose items
//!   do not fit a page alone always gives the same prefix, both ways.
//! - `watch{session, from}` (top-level sessions only) streams `live` pages
//!   until `unwatch` or `watch_ended{why}`. Within one watch the pages are
//!   contiguous (`page.from` is the previous `to`; after a `reset` page they
//!   start again at 0) and every item comes exactly once. After a reconnect
//!   `watch{from: last to}` gives the rest with no repeats; from an older
//!   cursor repeats come, which the client drops by `(offset, index)`.
//! - A watch of an ended session reads what there is through an agent of its
//!   folder and stays silent until the session goes on (`claude --resume`).
//!   A watch no agent can read (an ended session with no running session in
//!   its folder, a live session without a channel or with its agent
//!   reconnecting) gets `watch_ended{unavailable}`, at its start or at a
//!   later catch-up; the client watches again after the next fleet event of
//!   that session. The end of a session is not told by the watch but by the
//!   fleet event; the rest after the last page is `read_items{from: last to}`.
//! - After `watch_ended{why}` the hub does not watch again by itself: on
//!   `no_answer`, `busy`, `failed` the client may `watch` again at once or
//!   after a pause; on `unavailable`, `unsupported` after the next fleet event
//!   of that session; on `unknown`, `not_live`, `too_many` never.
//!
//! Unread answers (TASK-126, [`CAP_UNREAD`]): both `attach_frontend` and
//! `attached` must include `items` and `unread`. Only then does the hub send
//! private `unread` replacements (also after an empty replay or resync) and
//! accept `viewed` for exact answers. The reader is the authenticated owner,
//! never a field of either frame. Neither frame is a fleet event or action.
//!
//! Actions (TASK-107, capability [`CAP_ACTIONS`]): a client sends `submit`
//! (a prompt or a harness `/`/`!` command; the hub classifies), `decide` (a
//! permission allow/deny) and `answer` (an `AskUserQuestion` reply or "to
//! the terminal"). Every action carries a client-generated op id and is
//! answered with one `action_ack{op, outcome}`; the hub dedups by
//! `(frontend record, op)` and replays the recorded outcome to a repeated
//! op, so sending is at-least-once and the effect exactly-once.
//! - `Accepted` means "handed to the agent link queue", never proof of
//!   delivery. `Typed` means a console command reached the session's
//!   terminal. `Refused` carries the exact notice the topic would get.
//!   `Unknown` means the outcome was lost (a hub restart, an expired ask).
//! - Retry: after a link reconnect resend unacked ops with the same op id;
//!   after `resync{restarted}` never resend (the dedup book died with the
//!   hub's epoch) — show the op as unknown.
//! - Mirror: the hub never posts a client prompt or command to the topic
//!   itself; the transcript stream renders the session's channel record as
//!   a `> prompt`, exactly once. A Telegram message always carries a
//!   `message_id`, a frontend one never does.
//! - The cap advertises, it does not gate: action frames are answered
//!   whether or not the client announced `actions` (as with `read_items`).
//!
//! A prompt reaches the agent as the agent wire's `inbound` with meta
//! `origin=frontend`, `frontend=<id>`, `from_name=<name>` in a team and no
//! `message_id`.
//!
//! Window-tagged limits (TASK-112, capability [`CAP_LIMIT_WINDOWS`]): a hub
//! that knows the tag of a session's second limit window
//! (`MetricsView.seven_day_window`, `limits_stale`) sends the cache-derived
//! windows and both tags only to a link that announced the capability; a
//! legacy link gets the windows and tags stripped, which is exactly the
//! pre-TASK-112 view. `VERSION` does not change: the fields are additive
//! with defaults, and the strip is hub-side policy, not schema.

use std::fmt;

use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::fleet;

/// Version of every frame (`"v"`); a frame of another version ends the link
/// with `bye{version}`.
pub const VERSION: u32 = 1;
/// Longest client frame after `hello`: a TCP line with its newline, or a
/// WebSocket message.
pub const MAX_UP: usize = 64 << 10;
/// Longest hub frame (TASK-101 Q4); a snapshot above it ends the link with
/// `bye{too_large}`.
pub const MAX_DOWN: usize = 16 << 20;
pub const CAP_FLEET: &str = "fleet";
pub const CAP_DEVICES: &str = "devices";
pub const CAP_PULSE: &str = "pulse";
pub const CAP_ITEMS: &str = "items";
/// Private full replacements, only when both sides announce this capability.
pub const CAP_TELEGRAM_DELIVERY: &str = "telegram_delivery";
pub const CAP_UNREAD: &str = "unread";
pub const CAP_ACTIONS: &str = "actions";
pub const CAP_LIMIT_WINDOWS: &str = "limit_windows";
pub const CAP_INTERRUPT: &str = "interrupt";
pub const CAP_ECHO: &str = "echo";
pub const CAP_FILES: &str = "files";
/// Private downloadable attachments of one selected session (TASK-128).
pub const CAP_ATTACHMENTS: &str = "attachments";
/// Largest file a frontend may upload (TASK-112); the hub refuses a
/// `file_start` above it at once.
pub const MAX_FRONT_FILE: u64 = 50 << 20;
/// Raw bytes of one `file_chunk` (TASK-112): base64 of it is
/// `4 * ceil(32768 / 3) = 43 692` bytes, well under [`MAX_UP`] (64 KiB)
/// with the frame around it; a 50 MiB file is 1600 chunks. One chunk is in
/// flight at a time: the hub answers each with `file_progress`.
pub const FRONT_FILE_CHUNK: usize = 32 << 10;

/// One `file_chunk` frame of `piece` at the absolute raw-byte `offset`
/// (TASK-112).
pub fn file_chunk_frame(op: u64, offset: u64, piece: &[u8]) -> FrontMsg {
    use base64::Engine;
    FrontMsg::FileChunk {
        op,
        offset,
        data: base64::engine::general_purpose::STANDARD.encode(piece),
    }
}

/// The `file_chunk` frames of one upload, [`FRONT_FILE_CHUNK`] raw bytes
/// each, standard base64 (TASK-112).
pub fn file_chunk_frames(op: u64, bytes: &[u8]) -> impl Iterator<Item = FrontMsg> + '_ {
    bytes
        .chunks(FRONT_FILE_CHUNK)
        .enumerate()
        .map(move |(n, piece)| file_chunk_frame(op, (n * FRONT_FILE_CHUNK) as u64, piece))
}

/// One `attachment_chunk` frame of raw bytes (TASK-128), standard base64.
pub fn attachment_chunk_frame(
    req: u64,
    session: &str,
    id: &str,
    offset: u64,
    data: &[u8],
) -> HubFrontMsg {
    use base64::Engine;
    HubFrontMsg::AttachmentChunk {
        req,
        session: session.to_owned(),
        id: id.to_owned(),
        offset,
        data: base64::engine::general_purpose::STANDARD.encode(data),
    }
}

/// The decoded bytes of a `file_chunk`'s `data` (TASK-112): `None` when it
/// is not base64, empty, or over [`FRONT_FILE_CHUNK`].
pub fn file_chunk_bytes(data: &str) -> Option<Vec<u8>> {
    use base64::Engine;
    let bytes = base64::engine::general_purpose::STANDARD
        .decode(data)
        .ok()?;
    (!bytes.is_empty() && bytes.len() <= FRONT_FILE_CHUNK).then_some(bytes)
}

/// An answer's item address within one generation of a root transcript.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
pub struct AnswerId {
    pub offset: u64,
    pub index: u32,
}

/// No Telegram ids, paths, topic names or request details on this plane.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TelegramDestination {
    pub key: String,
    pub label: String,
    pub state: DeliveryState,
    /// A relative duration at write time, never an absolute wall clock.
    #[serde(default)]
    pub remaining_ms: u64,
    #[serde(default)]
    pub backlog: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    Queued,
    Local,
    Telegram,
    Expired,
    Recovered,
    Verifying,
    #[serde(other)]
    Untrusted,
}

/// Only `Fresh` makes the count authoritative, including a zero.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UnreadState {
    Fresh,
    CatchingUp,
    Unavailable,
    #[serde(other)]
    Other,
}

/// One visible slot's current root. The endpoints are the remaining set's
/// extrema, not a contiguous range; both are absent for an empty set.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnreadTopic {
    pub slot: u32,
    pub session: String,
    /// Opaque file binding. Never apply a receipt from another generation.
    pub generation: u64,
    pub count: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub first: Option<AnswerId>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub last: Option<AnswerId>,
    pub state: UnreadState,
}

/// Required on each side of the handshake; `unread` alone is not enough.
pub fn supports_unread(caps: &[String]) -> bool {
    caps.iter().any(|cap| cap == CAP_ITEMS) && caps.iter().any(|cap| cap == CAP_UNREAD)
}

/// Split one sample into nonempty frames that fit even with the TCP newline.
/// `None` if the envelope and a single ID cannot fit; never return a prefix.
pub fn viewed_frames(
    epoch: u64,
    slot: u32,
    session: &str,
    generation: u64,
    ids: &[AnswerId],
) -> Option<Vec<FrontMsg>> {
    let frame = |ids| FrontMsg::Viewed {
        epoch,
        slot,
        session: session.to_owned(),
        generation,
        ids,
    };
    // The empty envelope includes both array brackets and the escaped
    // session. Only the encoded IDs and their separating commas are extra.
    let budget = MAX_UP.checked_sub(encode(&frame(Vec::new())).len() + 1)?;
    let mut frames = Vec::new();
    let mut batch = Vec::new();
    let mut used = 0;
    for id in ids {
        let len = serde_json::to_vec(id).ok()?.len();
        if len > budget {
            return None;
        }
        if used + usize::from(!batch.is_empty()) + len > budget {
            frames.push(frame(std::mem::take(&mut batch)));
            used = 0;
        }
        used += usize::from(!batch.is_empty()) + len;
        batch.push(*id);
    }
    if !batch.is_empty() {
        frames.push(frame(batch));
    }
    Some(frames)
}

/// One downloadable original file the hub kept for the owner of a selected
/// session (TASK-128). No source path, route, count or Bot API reason.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentEntry {
    /// Opaque hub-generated id; never authentication.
    pub id: String,
    /// Position in the offered call, from 0.
    pub index: u32,
    /// Album message group, when the offer was several files.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub group: Option<u32>,
    pub name: String,
    pub size: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub caption: Option<String>,
    pub kind: AttachmentKind,
    /// Lowercase hex SHA-256 of the exact bytes.
    pub sha256: String,
    /// Still downloadable now; expired or invalidated entries are omitted.
    pub available: bool,
    /// Milliseconds left before the 15-minute TTL ends.
    #[serde(default)]
    pub remaining_ms: u64,
    /// Aggregate of the Telegram copies from the hub's ledger.
    pub telegram: TelegramFileState,
}

impl fmt::Debug for AttachmentEntry {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("AttachmentEntry")
            .field("id_len", &self.id.len())
            .field("index", &self.index)
            .field("size", &self.size)
            .field("kind", &self.kind)
            .field("available", &self.available)
            .field("telegram", &self.telegram)
            .finish_non_exhaustive()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentKind {
    Photo,
    Document,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TelegramFileState {
    Confirmed,
    Partial,
    Pending,
    Unknown,
    Rejected,
    #[serde(other)]
    Other,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AttachmentFailure {
    Unavailable,
    Busy,
    Invalid,
    #[serde(other)]
    Other,
}

/// The longest type name an [`FrameError::UnknownType`] keeps, in bytes.
const TYPE_ECHO: usize = 64;
const UP_KINDS: [&str; 17] = [
    "attach_frontend",
    "ping",
    "pong",
    "redeem",
    "read_items",
    "watch",
    "unwatch",
    "viewed",
    "submit",
    "decide",
    "answer",
    "interrupt",
    "file_start",
    "file_chunk",
    "watch_attachments",
    "unwatch_attachments",
    "read_attachment",
];

/// A client frame. `Debug` never prints a join code.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum FrontMsg {
    AttachFrontend {
        /// The cursor of the last event the client saw.
        #[serde(default)]
        since: Option<fleet::Cursor>,
        #[serde(default)]
        caps: Vec<String>,
        #[serde(default)]
        client: ClientInfo,
    },
    Ping,
    /// The answer to the hub's `ping`.
    Pong,
    /// WebSocket only, as the first frame instead of `hello`: trade a
    /// frontend join code (TASK-097) for a secret.
    Redeem {
        code: String,
        name: String,
    },
    /// One page of a session's items, or of its subagent `agent`; answered
    /// by `items` or `items_failed` with the same `req`.
    ReadItems {
        req: u64,
        session: String,
        #[serde(default)]
        agent: Option<String>,
        at: crate::item::PageAt,
    },
    /// Live items of a top-level session from byte `from`: `live` pages,
    /// contiguous from `from`, until `unwatch` or `watch_ended`. Again for
    /// the same session restarts it at the new `from`.
    Watch {
        session: String,
        #[serde(default)]
        from: u64,
    },
    Unwatch {
        session: String,
    },
    /// A nonempty sample of answers actually viewed. Only the intersection
    /// with the current unread set is removed; there is no action ack.
    Viewed {
        epoch: u64,
        slot: u32,
        session: String,
        generation: u64,
        ids: Vec<AnswerId>,
    },
    /// A prompt or a harness `/`/`!` command for the current session of a
    /// slot (capability [`CAP_ACTIONS`]); the hub classifies. Answered with
    /// `action_ack` of the same `op`.
    Submit {
        op: u64,
        session: String,
        text: String,
        /// An opaque correlation id (capability [`CAP_ECHO`], TASK-112):
        /// `[a-z0-9]{1,32}`, echoed back as the `echo_id` meta of the
        /// channel message, so the client can mark its local echo
        /// "delivered" when the transcript shows the session consumed it.
        /// Never compared by text, never logged, never an authentication.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        echo: Option<String>,
    },
    /// Allow or deny a permission prompt; `key` is the interaction key of
    /// the fleet view.
    Decide {
        op: u64,
        key: fleet::InteractionKey,
        behavior: fleet::Behavior,
    },
    /// Answer an `AskUserQuestion`, or pass it to the terminal dialog.
    Answer {
        op: u64,
        key: fleet::InteractionKey,
        reply: QuestionReply,
    },
    /// Write Esc into the session's console (capability [`CAP_INTERRUPT`]),
    /// interrupting a running turn. Answered with `action_ack` of the same
    /// `op`; no double-press confirm, one explicit press is the intent.
    Interrupt {
        op: u64,
        session: String,
    },
    /// The start of a file upload for the session (capability
    /// [`CAP_FILES`], TASK-112): `size` raw bytes follow as `file_chunk`s
    /// of the same `op`, one in flight, each sent after the hub's
    /// `file_progress`. `text` is the caption (at most 4 KiB). The one
    /// final `action_ack` of `op` is the only outcome; `file_start` itself
    /// is refused at once (oversize, a bad name, a busy or over-budget
    /// hub).
    FileStart {
        op: u64,
        session: String,
        name: String,
        size: u64,
        #[serde(default)]
        text: String,
    },
    /// The next [`FRONT_FILE_CHUNK`] of an open upload, base64, `offset`
    /// counting raw bytes from the start (continuity is checked).
    FileChunk {
        op: u64,
        offset: u64,
        data: String,
    },
    /// Select one session for private attachment replacements
    /// (capability [`CAP_ATTACHMENTS`], TASK-128). Replaces the previous
    /// subscription; `req` identifies this watch for later cancels.
    WatchAttachments {
        req: u64,
        session: String,
    },
    /// Drop the subscription of `req`; ignored if a newer watch replaced it.
    UnwatchAttachments {
        req: u64,
    },
    /// Read one block at `offset` of attachment `id` in `session`, under
    /// the current `watch_req` subscription. One block in flight per link.
    ReadAttachment {
        req: u64,
        session: String,
        id: String,
        offset: u64,
        watch_req: u64,
    },
}

impl fmt::Debug for FrontMsg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::AttachFrontend {
                since,
                caps,
                client,
            } => f
                .debug_struct("AttachFrontend")
                .field("since", since)
                .field("caps", caps)
                .field("client", client)
                .finish(),
            Self::Ping => f.write_str("Ping"),
            Self::Pong => f.write_str("Pong"),
            Self::Redeem { name, .. } => f
                .debug_struct("Redeem")
                .field("name", name)
                .finish_non_exhaustive(),
            Self::ReadItems {
                req,
                session,
                agent,
                at,
            } => f
                .debug_struct("ReadItems")
                .field("req", req)
                .field("session", session)
                .field("agent", agent)
                .field("at", at)
                .finish(),
            Self::Watch { session, from } => f
                .debug_struct("Watch")
                .field("session", session)
                .field("from", from)
                .finish(),
            Self::Unwatch { session } => {
                f.debug_struct("Unwatch").field("session", session).finish()
            }
            Self::Viewed { ids, .. } => f.debug_struct("Viewed").field("ids", &ids.len()).finish(),
            Self::Submit { op, session, .. } => f
                .debug_struct("Submit")
                .field("op", op)
                .field("session", session)
                .finish_non_exhaustive(),
            Self::Decide { op, key, behavior } => f
                .debug_struct("Decide")
                .field("op", op)
                .field("key", key)
                .field("behavior", behavior)
                .finish(),
            Self::Answer { op, key, .. } => f
                .debug_struct("Answer")
                .field("op", op)
                .field("key", key)
                .finish_non_exhaustive(),
            Self::Interrupt { op, session } => f
                .debug_struct("Interrupt")
                .field("op", op)
                .field("session", session)
                .finish(),
            Self::FileStart {
                op, session, size, ..
            } => f
                .debug_struct("FileStart")
                .field("op", op)
                .field("session", session)
                .field("size", size)
                .finish_non_exhaustive(),
            Self::FileChunk { op, offset, .. } => f
                .debug_struct("FileChunk")
                .field("op", op)
                .field("offset", offset)
                .finish_non_exhaustive(),
            Self::WatchAttachments { req, .. } => f
                .debug_struct("WatchAttachments")
                .field("req", req)
                .finish_non_exhaustive(),
            Self::UnwatchAttachments { req } => f
                .debug_struct("UnwatchAttachments")
                .field("req", req)
                .finish(),
            Self::ReadAttachment { req, offset, .. } => f
                .debug_struct("ReadAttachment")
                .field("req", req)
                .field("offset", offset)
                .finish_non_exhaustive(),
        }
    }
}

/// What the client says it is; for logs of the client, never checked.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClientInfo {
    #[serde(default)]
    pub name: String,
    #[serde(default)]
    pub build: String,
}

/// The answer to an `AskUserQuestion` from a frontend.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QuestionReply {
    /// Picked options and/or own text, one answer per question.
    Answers(Vec<fleet::Answer>),
    /// No decision: the terminal dialog opens.
    Terminal,
}

/// What the hub did with a `submit`, `decide` or `answer`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ActionOutcome {
    /// Handed to the agent link queue (never proof of delivery).
    Accepted,
    /// A console command was typed into the session's terminal; `panel`
    /// names the statusline panel when the terminal showed one.
    Typed {
        #[serde(default)]
        panel: Option<String>,
    },
    /// Not done; `notice` is the exact notice the topic would get.
    Refused { kind: RefusalKind, notice: String },
    /// The outcome was lost (a hub restart, an expired ask); never resent.
    Unknown,
}

/// `panel` shows as presence only.
impl fmt::Debug for ActionOutcome {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Accepted => f.write_str("Accepted"),
            Self::Typed { panel } => f
                .debug_struct("Typed")
                .field("panel", &panel.is_some())
                .finish(),
            Self::Refused { kind, notice } => f
                .debug_struct("Refused")
                .field("kind", kind)
                .field("notice", notice)
                .finish(),
            Self::Unknown => f.write_str("Unknown"),
        }
    }
}

/// Why an action was refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalKind {
    /// No live agent for the session.
    Offline,
    /// The slot's current session is another one (a successor took it), or
    /// the interaction key's epoch is gone.
    Stale,
    /// Somebody answered first.
    Decided,
    /// The prompt or question is no longer open.
    Expired,
    /// The session waits on a permission or question.
    Waiting,
    /// A buffer or the dedup book is full.
    Busy,
    /// The session's agent has no console capability.
    NoConsole,
    /// Malformed text, key or answers.
    Invalid,
    /// A hub command (`/brief`, ...): type it in Telegram.
    HubCommand,
    /// The hub or the agent cannot do this.
    Unsupported,
    /// The terminal refused or the hand-off failed.
    Failed,
    #[serde(other)]
    Other,
}

/// A hub frame. `Debug` never prints a secret.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum HubFrontMsg {
    Attached {
        caps: Vec<String>,
        frontend_id: String,
        display_name: String,
    },
    Snapshot {
        snapshot: fleet::Snapshot,
        devices: Vec<DeviceView>,
    },
    Event {
        seq: u64,
        event: fleet::Event,
    },
    /// A complete private replacement, not a delta. Apply only once the
    /// fleet has reached `cursor`; revisions increase per owner and epoch.
    Unread {
        cursor: fleet::Cursor,
        revision: u64,
        topics: Vec<UnreadTopic>,
    },
    /// Separate from the fleet ring. Revisions increase within a subscription;
    /// a new link receives a full replacement even on an empty fleet replay.
    TelegramDelivery {
        epoch: u64,
        revision: u64,
        destinations: Vec<TelegramDestination>,
    },
    /// A `snapshot` follows at once.
    Resync {
        reason: fleet::Resync,
    },
    Devices {
        devices: Vec<DeviceView>,
    },
    Ping,
    /// The answer to the client's `ping`.
    Pong,
    Error {
        code: ErrorCode,
        #[serde(default)]
        about: Option<String>,
    },
    Redeemed {
        frontend_id: String,
        name: String,
        secret: String,
        display_name: String,
    },
    Bye {
        reason: Bye,
    },
    Items {
        req: u64,
        page: crate::item::ItemPage,
    },
    ItemsFailed {
        req: u64,
        why: ReadError,
    },
    /// The next page of a watch: `page.from` is where the previous one ended
    /// (or the watch's `from`); `page.reset`: the log was replaced, drop the
    /// session's items, pages start again at 0.
    Live {
        session: String,
        page: crate::item::ItemPage,
    },
    /// The watch is over; see the module doc for when to `watch` again.
    WatchEnded {
        session: String,
        why: ReadError,
    },
    /// The outcome of a `submit`, `decide` or `answer` with this op id.
    ActionAck {
        op: u64,
        outcome: ActionOutcome,
    },
    /// The upload `op` may send its next chunk at `next_offset`
    /// (capability [`CAP_FILES`], TASK-112): sent only to the link whose
    /// upload it is. The final outcome is the one `action_ack` of `op`.
    FileProgress {
        op: u64,
        next_offset: u64,
    },
    /// Full private replacement of the downloadable attachments of one
    /// watched session (TASK-128). Apply only when the fleet reached
    /// `cursor`; revisions increase per subscription.
    Attachments {
        req: u64,
        cursor: fleet::Cursor,
        revision: u64,
        session: String,
        entries: Vec<AttachmentEntry>,
    },
    /// One block of `id` at `offset`, standard base64, at most
    /// `FRONT_FILE_CHUNK` raw bytes; the end is the exact file size.
    AttachmentChunk {
        req: u64,
        session: String,
        id: String,
        offset: u64,
        data: String,
    },
    /// The read of `req` failed (no metadata or reason detail).
    AttachmentFailed {
        req: u64,
        why: AttachmentFailure,
    },
    /// Decoding only: a type this build does not know. The hub never sends it.
    #[serde(other)]
    Unknown,
}

impl fmt::Debug for HubFrontMsg {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Attached {
                caps,
                frontend_id,
                display_name,
            } => f
                .debug_struct("Attached")
                .field("caps", caps)
                .field("frontend_id", frontend_id)
                .field("display_name", display_name)
                .finish(),
            Self::Snapshot { snapshot, devices } => f
                .debug_struct("Snapshot")
                .field("snapshot", snapshot)
                .field("devices", devices)
                .finish(),
            Self::Event { seq, event } => f
                .debug_struct("Event")
                .field("seq", seq)
                .field("event", event)
                .finish(),
            Self::TelegramDelivery { destinations, .. } => f
                .debug_struct("TelegramDelivery")
                .field("destinations", &destinations.len())
                .finish(),
            Self::Unread { topics, .. } => f
                .debug_struct("Unread")
                .field("topics", &topics.len())
                .finish(),
            Self::Resync { reason } => f.debug_struct("Resync").field("reason", reason).finish(),
            Self::Devices { devices } => {
                f.debug_struct("Devices").field("devices", devices).finish()
            }
            Self::Ping => f.write_str("Ping"),
            Self::Pong => f.write_str("Pong"),
            Self::Error { code, about } => f
                .debug_struct("Error")
                .field("code", code)
                .field("about", about)
                .finish(),
            Self::Redeemed {
                frontend_id, name, ..
            } => f
                .debug_struct("Redeemed")
                .field("frontend_id", frontend_id)
                .field("name", name)
                .finish_non_exhaustive(),
            Self::Bye { reason } => f.debug_struct("Bye").field("reason", reason).finish(),
            Self::Items { req, page } => f
                .debug_struct("Items")
                .field("req", req)
                .field("page", &PageDebug(page))
                .finish(),
            Self::ItemsFailed { req, why } => f
                .debug_struct("ItemsFailed")
                .field("req", req)
                .field("why", why)
                .finish(),
            Self::Live { session, page } => f
                .debug_struct("Live")
                .field("session", session)
                .field("page", &PageDebug(page))
                .finish(),
            Self::WatchEnded { session, why } => f
                .debug_struct("WatchEnded")
                .field("session", session)
                .field("why", why)
                .finish(),
            Self::ActionAck { op, outcome } => f
                .debug_struct("ActionAck")
                .field("op", op)
                .field("outcome", outcome)
                .finish(),
            Self::FileProgress { op, next_offset } => f
                .debug_struct("FileProgress")
                .field("op", op)
                .field("next_offset", next_offset)
                .finish(),
            Self::Attachments {
                req,
                revision,
                entries,
                ..
            } => f
                .debug_struct("Attachments")
                .field("req", req)
                .field("revision", revision)
                .field("entries", &entries.len())
                .finish(),
            Self::AttachmentChunk { req, offset, .. } => f
                .debug_struct("AttachmentChunk")
                .field("req", req)
                .field("offset", offset)
                .finish_non_exhaustive(),
            Self::AttachmentFailed { req, why } => f
                .debug_struct("AttachmentFailed")
                .field("req", req)
                .field("why", why)
                .finish(),
            Self::Unknown => f.write_str("Unknown"),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ErrorCode {
    UnknownType,
    Malformed,
    Unsupported,
    AlreadyAttached,
    NotAttached,
    Refused,
    #[serde(other)]
    Other,
}

/// A page without its items' texts.
struct PageDebug<'a>(&'a crate::item::ItemPage);

impl fmt::Debug for PageDebug<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let page = self.0;
        f.debug_struct("ItemPage")
            .field("from", &page.from)
            .field("to", &page.to)
            .field("items", &page.items.len())
            .field("more", &page.more)
            .field("reset", &page.reset)
            .field("missing", &page.missing)
            .finish()
    }
}

/// Why a `read_items` or a `watch` failed (TASK-102).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReadError {
    /// No such session for this frontend (unknown or not visible: one
    /// answer).
    Unknown,
    /// Nobody can read it now: ended with no running session of its folder,
    /// no agent, agent link lost.
    Unavailable,
    /// Its agent is older than this read.
    Unsupported,
    /// Too many reads of this link at once, or the hub's read queue is full.
    Busy,
    /// The agent did not answer in time.
    NoAnswer,
    /// Too many watches on this link.
    TooMany,
    /// Not watchable: a nested run or a subagent; read it with `read_items`.
    NotLive,
    Failed,
    #[serde(other)]
    Other,
}

/// Why the hub closes the link.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Bye {
    /// The frontend's record was revoked.
    Revoked,
    /// The record's person is no hub owner.
    NotOwner,
    /// A client frame over [`MAX_UP`].
    TooLong,
    /// A snapshot over [`MAX_DOWN`].
    TooLarge,
    /// A frame of another [`VERSION`].
    Version,
    /// Nothing came for the heartbeat timeout.
    Silent,
    /// The hub stops.
    Stopping,
    /// Too many frontend links.
    Busy,
    #[serde(other)]
    Other,
}

/// An enrolled record as the owner's devices tab shows it.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeviceView {
    pub id: String,
    pub name: String,
    pub role: Role,
    /// Unix seconds.
    pub joined: u64,
    /// Unix seconds: the last time its secret was taken since the hub
    /// started.
    #[serde(default)]
    pub seen: Option<u64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Role {
    Agent,
    Frontend,
    #[serde(other)]
    Other,
}

/// Who typed hub-originated input (roadmap step 8; no frame carries it yet).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct InputOrigin {
    pub frontend: String,
    #[serde(default)]
    pub by: Option<String>,
}

/// A frame that cannot be read. Never carries the input, only a type name.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FrameError {
    Malformed,
    Version,
    /// Only the type, cut to 64 bytes on a char boundary.
    UnknownType(String),
}

/// `{"v":VERSION, ..msg}`, no newline (the TCP side appends it).
pub fn encode<T: Serialize>(msg: &T) -> Vec<u8> {
    #[derive(Serialize)]
    struct Framed<'a, T> {
        v: u32,
        #[serde(flatten)]
        msg: &'a T,
    }
    serde_json::to_vec(&Framed { v: VERSION, msg })
        .expect("frames have string keys and always serialize")
}

/// Hub side: JSON, then `v`, then `type` against the known client types,
/// then the fields.
pub fn decode_up(bytes: &[u8]) -> Result<FrontMsg, FrameError> {
    if bytes.len() > MAX_UP {
        return Err(FrameError::Malformed);
    }
    let value = versioned(bytes)?;
    match value.get("type").and_then(Value::as_str) {
        Some(kind) if UP_KINDS.contains(&kind) => {}
        Some(kind) => return Err(FrameError::UnknownType(cut(kind, TYPE_ECHO).to_owned())),
        None => return Err(FrameError::Malformed),
    }
    match fields(value)? {
        FrontMsg::Viewed { ids, .. } if ids.is_empty() => Err(FrameError::Malformed),
        msg => Ok(msg),
    }
}

/// Client side: JSON, then `v`, then the fields; an unknown `type` is
/// [`HubFrontMsg::Unknown`].
pub fn decode_hub(bytes: &[u8]) -> Result<HubFrontMsg, FrameError> {
    fields(versioned(bytes)?)
}

fn versioned(bytes: &[u8]) -> Result<Value, FrameError> {
    // No serde error text: it could quote the frame.
    let value: Value = serde_json::from_slice(bytes).map_err(|_| FrameError::Malformed)?;
    match value.get("v").and_then(Value::as_u64) {
        Some(v) if v == u64::from(VERSION) => Ok(value),
        _ => Err(FrameError::Version),
    }
}

fn fields<T: DeserializeOwned>(value: Value) -> Result<T, FrameError> {
    serde_json::from_value(value).map_err(|_| FrameError::Malformed)
}

/// The longest prefix of `text` of at most `max` bytes.
fn cut(text: &str, max: usize) -> &str {
    if text.len() <= max {
        return text;
    }
    let mut end = max;
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}
