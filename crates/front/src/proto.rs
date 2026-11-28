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
//! Roadmap step 8 (no code yet): input from a frontend goes to the agent as
//! the agent wire's `inbound` with meta `origin=frontend`,
//! `frontend=<id>`, `from_name=<name>` and no `message_id`; the Telegram
//! stream shows such a channel tag as a `> prompt` with its author in a
//! shared topic. [`fleet::Via::Frontend`] and [`InputOrigin`] are in the
//! frames already.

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

/// The longest type name an [`FrameError::UnknownType`] keeps, in bytes.
const TYPE_ECHO: usize = 64;
const UP_KINDS: [&str; 7] = [
    "attach_frontend",
    "ping",
    "pong",
    "redeem",
    "read_items",
    "watch",
    "unwatch",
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
    let value = versioned(bytes)?;
    match value.get("type").and_then(Value::as_str) {
        Some(kind) if UP_KINDS.contains(&kind) => {}
        Some(kind) => return Err(FrameError::UnknownType(cut(kind, TYPE_ECHO).to_owned())),
        None => return Err(FrameError::Malformed),
    }
    fields(value)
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
