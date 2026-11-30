//! The frontend link (TASK-101): a desktop or browser client of a hub owner
//! that sees the fleet (`hub::fleet`, TASK-099) live.
//!
//! A frontend secret (TASK-097) opens it after the agent `hello` on the
//! agent listener (`ingress`); the frames are those of
//! [`cctg_front::proto`]. The link must `attach_frontend` within the same
//! handshake deadline as an agent's `register`; the hub checks then that
//! the record's person is an owner (`CCTG_ALLOWED_USER_IDS`). Owners change
//! only with a hub restart, which ends every link (TASK-097 Q3). Every
//! viewer is [`Viewer::Owner`] for now.
//!
//! After `attached` comes a `snapshot` (with every enrolled record, as the
//! owner's devices tab shows them), the replay of the missed events, or a
//! `resync` and a `snapshot`; then the live events, `devices` on every
//! enrollment and revoke, and the heartbeat ([`Heartbeat`], 30/90 s like
//! agents). Revoking the frontend's record ends its link at once. None of
//! it goes through the Telegram `Scheduler` and none of it waits for
//! Telegram.
//!
//! Transcript (TASK-102, capability `items`, contract in
//! [`cctg_front::proto`]): `read_items` asks the slots actor for one page
//! (equal reads of several windows are one agent read there); `watch` keeps a
//! cursor of the link's own (never Telegram's) per session, applies the
//! pulse's live pages of watched sessions to it ([`items::apply`]) and reads
//! the holes from that cursor. A reset of the log or a replaced watch starts
//! a new epoch, so a catch-up asked before it changes nothing. Limits: at most
//! [`MAX_LINK_READS`] reads in flight per link (`items_failed{busy}`), at most
//! [`MAX_WATCHES`] watches (`watch_ended{too_many}`); a link that lags the live
//! pages catches every watch up. The hub never watches again by itself after
//! `watch_ended` (Resolved Q5).
//!
//! Actions (TASK-107, capability `actions`): `submit`, `decide` and `answer`
//! go to the slots actor as [`ActionAsk`]s; it dedups by (record id, op) and
//! answers each with `action_ack`. The link checks id shapes and text size
//! (`error{malformed}`), re-checks the record is active before forwarding,
//! and answers `unknown` when the hub does not take the ask. The cap
//! advertises the plane; it does not gate it.
//!
//! Nothing here logs names, secrets, codes or frame texts: log lines carry
//! the connection number, the peer, fixed text and a snapshot's size; never
//! items, request numbers or whole session ids.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{SystemTime, UNIX_EPOCH};

use cctg_front::proto::{
    self, ActionOutcome, Bye, CAP_ACTIONS, CAP_DEVICES, CAP_FLEET, CAP_ITEMS, CAP_PULSE,
    DeviceView, ErrorCode, FrameError, FrontMsg, HubFrontMsg, MAX_DOWN, MAX_UP, ReadError,
};
use futures_util::stream::{SplitSink, SplitStream};
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncWrite, AsyncWriteExt, BufReader, ReadHalf};
use tokio::sync::broadcast::error::RecvError as LiveError;
use tokio::sync::oneshot::error::RecvError;
use tokio::sync::{Semaphore, broadcast, mpsc, oneshot, watch};
use tokio::task::JoinSet;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::{Error as WsError, Message};
use tracing::{debug, info, warn};

use super::chat::PrivateChat;
use super::config::Allowlist;
use super::devices::{Devices, Who};
use super::fleet::{Attached, Feed, FeedItem, FeedStart, FleetAsk, Viewer, parse_key};
use super::ingress::WRITE_TIMEOUT;
use super::items::{
    self, Applied, ItemCounters, ItemsAsk, ItemsReply, LivePage, MAX_LINK_READS, MAX_WATCHES,
    Watch, Watches,
};
use super::people::NO_NAME;
use super::slots::{Action, ActionAsk, MAX_SUBMIT_TEXT};
use super::updates::Routed;
use crate::fleet::{Cursor, Snapshot};
use crate::tls::Stream;
use crate::wire::{self, Beat, Heartbeat, Liveness, WireError};

/// Frontend links at a time, over TCP and WebSocket together (TASK-101 Q7).
pub const MAX_FRONT_LINKS: usize = 64;

/// A snapshot over [`MAX_DOWN`] was logged at warn.
static TOO_LARGE_TOLD: AtomicBool = AtomicBool::new(false);

/// What a frontend link needs of the hub.
#[derive(Clone)]
pub struct Front {
    /// Attaches to the fleet events (`Slots::fleet_asks`).
    pub fleet: mpsc::Sender<FleetAsk>,
    pub devices: Devices,
    pub allowlist: Allowlist,
    pub names: Names,
    /// Frontend links attached now.
    pub links: Arc<AtomicUsize>,
    /// [`MAX_FRONT_LINKS`] places.
    pub cap: Arc<Semaphore>,
    pub heartbeat: Heartbeat,
    /// TASK-102: item pages (`Slots::item_asks`).
    pub items: mpsc::Sender<ItemsAsk>,
    /// TASK-107: frontend actions (`Slots::action_asks`).
    pub actions: mpsc::Sender<ActionAsk>,
    /// The sessions the links watch (`Slots::watches`).
    pub watches: Watches,
    /// The pulse pages of watched sessions (`Slots::live_pages`).
    pub live: broadcast::Sender<Arc<LivePage>>,
    pub counters: ItemCounters,
}

/// The owners' Telegram display names, as their last message or button
/// press showed them: the display name of their frontend links. `Debug`
/// prints only the count.
#[derive(Clone, Default)]
pub struct Names(Arc<Mutex<HashMap<PrivateChat, String>>>);

impl std::fmt::Debug for Names {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let count = self.0.lock().unwrap_or_else(PoisonError::into_inner).len();
        write!(f, "Names({count})")
    }
}

impl Names {
    /// `who` is called `name` now; `None` or blank keeps what was known.
    pub fn note(&self, who: PrivateChat, name: Option<&str>) {
        let Some(name) = name.map(str::trim).filter(|name| !name.is_empty()) else {
            return;
        };
        let mut names = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        if names.get(&who).map(String::as_str) != Some(name) {
            names.insert(who, name.to_owned());
        }
    }

    pub fn get(&self, who: PrivateChat) -> Option<String> {
        self.0
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .get(&who)
            .cloned()
    }
}

/// Notes the display name of an owner's message or button press. Never logs.
pub fn note_name(names: &Names, allowlist: &Allowlist, routed: &Routed) {
    let (sender, name) = match routed {
        Routed::Input(input) => (input.sender, input.display_name.as_deref()),
        Routed::Callback(input) => (input.sender, input.display_name.as_deref()),
        _ => return,
    };
    if allowlist.is_owner(sender.expose()) {
        names.note(sender, name);
    }
}

/// What the reader of a link hands on.
#[derive(Debug, PartialEq, Eq)]
pub enum Up {
    Frame(Vec<u8>),
    /// A WebSocket binary message.
    Binary,
    /// A frame over [`MAX_UP`]; the reader stopped.
    TooLong,
    /// The link ended; the reader stopped.
    Closed,
}

/// The writing half of a link.
pub enum Out {
    /// Newline-ended frames: the TLS link of the agent listener.
    Tcp(Box<dyn AsyncWrite + Send + Unpin>),
    /// One text message per frame: the WebSocket listener (`frontws`).
    Ws(SplitSink<WebSocketStream<Stream>, Message>),
}

impl Out {
    pub(super) async fn send(&mut self, mut frame: Vec<u8>) -> io::Result<()> {
        match self {
            Self::Tcp(write) => {
                frame.push(b'\n');
                write.write_all(&frame).await?;
                write.flush().await
            }
            Self::Ws(sink) => {
                // `proto::encode` writes JSON: always UTF-8.
                let text = String::from_utf8(frame).map_err(io::Error::other)?;
                sink.send(Message::text(text))
                    .await
                    .map_err(io::Error::other)
            }
        }
    }

    pub(super) async fn close(&mut self) {
        match self {
            Self::Tcp(write) => {
                let _ = tokio::time::timeout(WRITE_TIMEOUT, write.shutdown()).await;
            }
            Self::Ws(sink) => {
                let _ = tokio::time::timeout(WRITE_TIMEOUT, sink.close()).await;
            }
        }
    }
}

/// Reads newline-ended frames of the agent listener's link, each at most
/// [`MAX_UP`] bytes with its newline.
pub(super) async fn read_front_lines(
    mut reader: BufReader<ReadHalf<Stream>>,
    tx: mpsc::Sender<Up>,
) {
    let mut line = Vec::new();
    loop {
        let up = match wire::read_line_max(&mut reader, &mut line, MAX_UP).await {
            Ok(()) => Up::Frame(std::mem::take(&mut line)),
            Err(WireError::TooLong) => Up::TooLong,
            Err(_) => Up::Closed,
        };
        let last = !matches!(up, Up::Frame(_));
        if tx.send(up).await.is_err() || last {
            return;
        }
    }
}

/// Reads the messages of a WebSocket link: a text message is a frame, a
/// binary one is answered `error{malformed}`; one over [`MAX_UP`] (the
/// listener's limit) ends the link.
pub(super) async fn read_ws(
    mut stream: SplitStream<WebSocketStream<Stream>>,
    tx: mpsc::Sender<Up>,
) {
    loop {
        let up = match stream.next().await {
            Some(Ok(Message::Text(text))) => Up::Frame(text.as_bytes().to_vec()),
            Some(Ok(Message::Binary(_))) => Up::Binary,
            Some(Ok(Message::Ping(_) | Message::Pong(_) | Message::Frame(_))) => continue,
            Some(Err(WsError::Capacity(_))) => Up::TooLong,
            Some(Ok(Message::Close(_)) | Err(_)) | None => Up::Closed,
        };
        let last = matches!(up, Up::TooLong | Up::Closed);
        if tx.send(up).await.is_err() || last {
            return;
        }
    }
}

/// Counts an attached link while it lives.
struct LinkGuard(Arc<AtomicUsize>);

impl LinkGuard {
    fn new(links: &Arc<AtomicUsize>) -> Self {
        links.fetch_add(1, Ordering::Relaxed);
        Self(Arc::clone(links))
    }
}

impl Drop for LinkGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

/// The write side of a link and when it last read and wrote.
struct Link {
    conn: u64,
    out: Out,
    liveness: Liveness,
}

impl Link {
    /// `false`: the write failed or took longer than [`WRITE_TIMEOUT`]; the
    /// link is over.
    async fn send_bytes(&mut self, frame: Vec<u8>) -> bool {
        let sent = matches!(
            tokio::time::timeout(WRITE_TIMEOUT, self.out.send(frame)).await,
            Ok(Ok(()))
        );
        if sent {
            self.liveness.said();
        }
        sent
    }

    async fn send(&mut self, msg: &HubFrontMsg) -> bool {
        self.send_bytes(proto::encode(msg)).await
    }

    async fn error(&mut self, code: ErrorCode, about: Option<String>) -> bool {
        self.send(&HubFrontMsg::Error { code, about }).await
    }

    async fn bye(&mut self, reason: Bye) {
        self.send(&HubFrontMsg::Bye { reason }).await;
    }

    /// `false`: the link is over (a write failed, or the snapshot is over
    /// [`MAX_DOWN`] and `bye{too_large}` went out).
    async fn snapshot(&mut self, snapshot: Snapshot, devices: &Devices) -> bool {
        let frame = proto::encode(&HubFrontMsg::Snapshot {
            snapshot,
            devices: device_views(devices),
        });
        let bytes = frame.len();
        if bytes > MAX_DOWN {
            // Once per hub run (TASK-101 Q10): a client that comes back in a
            // loop must not fill the log; later ones are debug.
            if TOO_LARGE_TOLD.swap(true, Ordering::Relaxed) {
                debug!(
                    conn = self.conn,
                    bytes, "fleet snapshot over the frame limit"
                );
            } else {
                warn!(
                    conn = self.conn,
                    bytes, "fleet snapshot over the frame limit"
                );
            }
            self.bye(Bye::TooLarge).await;
            return false;
        }
        if !self.send_bytes(frame).await {
            return false;
        }
        info!(conn = self.conn, bytes, "fleet snapshot sent");
        true
    }

    /// Where a feed starts, as frames.
    async fn start(&mut self, start: FeedStart, devices: &Devices) -> bool {
        match start {
            FeedStart::Snapshot(snapshot) => self.snapshot(snapshot, devices).await,
            FeedStart::Replay(events) => {
                for (seq, event) in events {
                    if !self.send(&HubFrontMsg::Event { seq, event }).await {
                        return false;
                    }
                }
                true
            }
            FeedStart::Resync(reason, snapshot) => {
                self.send(&HubFrontMsg::Resync { reason }).await
                    && self.snapshot(snapshot, devices).await
            }
        }
    }
}

/// Asks the slots actor for a feed after `since`; `None`: the hub stops.
async fn attach(front: &Front, since: Option<Cursor>) -> Option<Attached> {
    let (reply, rx) = oneshot::channel();
    tokio::time::timeout(WRITE_TIMEOUT, front.fleet.send(FleetAsk { since, reply }))
        .await
        .ok()?
        .ok()?;
    rx.await.ok()
}

/// One frontend link after its `hello`, until it ends. `deadline` is the
/// handshake's: `attach_frontend` must come before it. The caller holds the
/// link's place among [`MAX_FRONT_LINKS`].
pub async fn run_link(
    conn: u64,
    peer: SocketAddr,
    who: Who,
    deadline: tokio::time::Instant,
    mut up: mpsc::Receiver<Up>,
    out: Out,
    front: Front,
) {
    let Who::Frontend { id, owner } = &who else {
        return;
    };
    // Before the check below: a revoke right after it is still seen.
    let mut changes = front.devices.subscribe();
    // Before the fleet ask: no live page after the attach is missed.
    let live = front.live.subscribe();
    // Before the fleet ask: the actor that wakes on it sees the link.
    let _links = LinkGuard::new(&front.links);
    let mut link = Link {
        conn,
        out,
        liveness: Liveness::new(Some(front.heartbeat)),
    };
    let since = match tokio::time::timeout_at(deadline, up.recv()).await {
        Ok(Some(Up::Frame(frame))) => match proto::decode_up(&frame) {
            Ok(FrontMsg::AttachFrontend { since, .. }) => since,
            Err(FrameError::Version) => {
                link.bye(Bye::Version).await;
                return link.out.close().await;
            }
            _ => {
                link.error(ErrorCode::NotAttached, None).await;
                return link.out.close().await;
            }
        },
        Ok(Some(Up::Binary)) => {
            link.error(ErrorCode::NotAttached, None).await;
            return link.out.close().await;
        }
        Ok(Some(Up::TooLong)) => {
            link.bye(Bye::TooLong).await;
            return link.out.close().await;
        }
        Ok(Some(Up::Closed) | None) | Err(_) => return,
    };
    link.liveness.heard();
    if !front.devices.is_active(&who) {
        link.bye(Bye::Revoked).await;
        return link.out.close().await;
    }
    if !front.allowlist.is_owner(owner.expose()) {
        info!(conn, "frontend of a person who is no owner; closed");
        link.bye(Bye::NotOwner).await;
        return link.out.close().await;
    }
    let Some(attached) = attach(&front, since).await else {
        link.bye(Bye::Stopping).await;
        return link.out.close().await;
    };
    let (start, feed) = Feed::start(attached, Viewer::Owner);
    let attached = HubFrontMsg::Attached {
        caps: vec![
            CAP_FLEET.into(),
            CAP_DEVICES.into(),
            CAP_PULSE.into(),
            CAP_ITEMS.into(),
            CAP_ACTIONS.into(),
        ],
        frontend_id: id.clone(),
        display_name: display_name(&front, id, *owner),
    };
    if !link.send(&attached).await || !link.start(start, &front.devices).await {
        return link.out.close().await;
    }
    info!(conn, %peer, "frontend attached");
    relay(&who, feed, live, &mut up, &mut link, &front, &mut changes).await;
    link.out.close().await;
    info!(conn, "frontend left");
}

/// Completes on the next change of the device records; never once the
/// records are gone.
async fn changed(changes: &mut watch::Receiver<u64>) {
    if changes.changed().await.is_err() {
        std::future::pending::<()>().await;
    }
}

/// The attached link: client frames, live events, the heartbeat, the
/// device records and the transcript reads and watches, until one of them
/// ends it.
async fn relay(
    who: &Who,
    mut feed: Feed,
    mut live: broadcast::Receiver<Arc<LivePage>>,
    up: &mut mpsc::Receiver<Up>,
    link: &mut Link,
    front: &Front,
    changes: &mut watch::Receiver<u64>,
) {
    let conn = link.conn;
    let mut items = Transcripts::default();
    let mut actions = Actions::default();
    let mut live_open = true;
    loop {
        let next_beat = link.liveness.next();
        let mut out = Vec::new();
        tokio::select! {
            frame = up.recv() => {
                link.liveness.heard();
                let sent = match frame {
                    Some(Up::Frame(frame)) => match proto::decode_up(&frame) {
                        Ok(FrontMsg::Ping) => link.send(&HubFrontMsg::Pong).await,
                        Ok(FrontMsg::Pong) => true,
                        Ok(FrontMsg::AttachFrontend { .. }) => {
                            link.error(ErrorCode::AlreadyAttached, None).await
                        }
                        Ok(FrontMsg::Redeem { .. }) => link.error(ErrorCode::Unsupported, None).await,
                        Ok(FrontMsg::ReadItems { req, session, agent, at }) => {
                            if well_named(&session, agent.as_deref()) {
                                items.read(front, req, session, agent, at, &mut out).await;
                                true
                            } else {
                                link.error(ErrorCode::Malformed, None).await
                            }
                        }
                        Ok(FrontMsg::Watch { session, from }) => {
                            if well_named(&session, None) {
                                items.watch(front, session, from, &mut out).await;
                                true
                            } else {
                                link.error(ErrorCode::Malformed, None).await
                            }
                        }
                        Ok(FrontMsg::Unwatch { session }) => {
                            items.watches.remove(&session);
                            true
                        }
                        // TASK-107: the action plane. Ids and sizes are
                        // checked here; the slots actor dedups by op and
                        // answers with `action_ack`.
                        Ok(FrontMsg::Submit { op, session, text }) => {
                            if items::plain_session_id(&session) && text.len() <= MAX_SUBMIT_TEXT {
                                actions
                                    .act(front, who, op, Action::Submit { session, text }, &mut out)
                                    .await;
                                true
                            } else {
                                link.error(ErrorCode::Malformed, None).await
                            }
                        }
                        Ok(FrontMsg::Decide { op, key, behavior }) => {
                            if parse_key(&key).is_some() {
                                actions
                                    .act(front, who, op, Action::Decide { key, behavior }, &mut out)
                                    .await;
                                true
                            } else {
                                link.error(ErrorCode::Malformed, None).await
                            }
                        }
                        Ok(FrontMsg::Answer { op, key, reply }) => {
                            if parse_key(&key).is_some() {
                                actions
                                    .act(front, who, op, Action::Answer { key, reply }, &mut out)
                                    .await;
                                true
                            } else {
                                link.error(ErrorCode::Malformed, None).await
                            }
                        }
                        Err(FrameError::UnknownType(kind)) => {
                            link.error(ErrorCode::UnknownType, Some(kind)).await
                        }
                        Err(FrameError::Malformed) => link.error(ErrorCode::Malformed, None).await,
                        Err(FrameError::Version) => return link.bye(Bye::Version).await,
                    },
                    Some(Up::Binary) => link.error(ErrorCode::Malformed, None).await,
                    Some(Up::TooLong) => return link.bye(Bye::TooLong).await,
                    Some(Up::Closed) | None => return,
                };
                if !sent {
                    return;
                }
            }
            item = feed.recv() => match item {
                FeedItem::Event { seq, event } => {
                    if !link.send(&HubFrontMsg::Event { seq, event }).await {
                        return;
                    }
                }
                FeedItem::Resync(reason) => {
                    if !link.send(&HubFrontMsg::Resync { reason }).await {
                        return;
                    }
                    let Some(attached) = attach(front, None).await else {
                        return link.bye(Bye::Stopping).await;
                    };
                    let (start, next) = Feed::start(attached, Viewer::Owner);
                    feed = next;
                    if !link.start(start, &front.devices).await {
                        return;
                    }
                }
                FeedItem::Closed => return link.bye(Bye::Stopping).await,
            },
            page = live.recv(), if live_open => match page {
                Ok(page) => items.on_live(front, &page, &mut out).await,
                Err(LiveError::Lagged(_)) => items.on_lagged(front, &mut out).await,
                Err(LiveError::Closed) => live_open = false,
            },
            Some(done) = items.pending.join_next(), if !items.pending.is_empty() => {
                // A task never panics; one aborted is of a link that ends.
                if let Ok((origin, reply)) = done {
                    items.on_answer(front, origin, reply, &mut out).await;
                }
            }
            Some(done) = actions.pending.join_next(), if !actions.pending.is_empty() => {
                // A dropped reply (the actor went away) is `Unknown`.
                if let Ok((op, reply)) = done {
                    out.push(HubFrontMsg::ActionAck {
                        op,
                        outcome: reply.unwrap_or(ActionOutcome::Unknown),
                    });
                }
            }
            beat = wire::beat(next_beat) => match beat {
                Beat::Ping => {
                    if !link.send(&HubFrontMsg::Ping).await {
                        return;
                    }
                }
                // A frame read meanwhile goes first.
                Beat::Dead if !up.is_empty() => {}
                Beat::Dead => {
                    info!(conn, "frontend silent past the heartbeat timeout");
                    return link.bye(Bye::Silent).await;
                }
            },
            () = changed(changes) => {
                if !front.devices.is_active(who) {
                    info!(conn, "frontend of a revoked record; link closed");
                    return link.bye(Bye::Revoked).await;
                }
                let devices = device_views(&front.devices);
                if !link.send(&HubFrontMsg::Devices { devices }).await {
                    return;
                }
            }
        }
        for msg in &out {
            if !link.send(msg).await {
                return;
            }
        }
    }
}

/// A session id and a subagent id the agent would accept.
fn well_named(session: &str, agent: Option<&str>) -> bool {
    items::plain_session_id(session) && agent.is_none_or(super::subagents::is_agent_id)
}

/// Whose answer a read in flight is.
enum Origin {
    /// A `read_items` of the client.
    Req(u64),
    /// A catch-up of the watch of a session, of an epoch.
    Watch(String, u64),
}

/// The transcript side of one link: its watches and its reads in flight.
/// Frames to send go to `out`.
#[derive(Default)]
struct Transcripts {
    watches: HashMap<String, Watch>,
    /// The last epoch given out on this link.
    epochs: u64,
    pending: JoinSet<(Origin, Result<ItemsReply, RecvError>)>,
}

impl Transcripts {
    fn next_epoch(&mut self) -> u64 {
        self.epochs += 1;
        self.epochs
    }

    /// Hands a read to the slots actor; `false`: the hub does not take it.
    async fn ask(
        &mut self,
        front: &Front,
        (session, agent, at): (&str, Option<String>, transcript::PageAt),
        watch: bool,
        origin: Origin,
    ) -> bool {
        let (reply, rx) = oneshot::channel();
        let ask = ItemsAsk {
            session: session.to_owned(),
            agent,
            at,
            viewer: Viewer::Owner,
            watch,
            reply,
        };
        let sent = matches!(
            tokio::time::timeout(WRITE_TIMEOUT, front.items.send(ask)).await,
            Ok(Ok(()))
        );
        if sent {
            self.pending.spawn(async move { (origin, rx.await) });
        }
        sent
    }

    async fn read(
        &mut self,
        front: &Front,
        req: u64,
        session: String,
        agent: Option<String>,
        at: transcript::PageAt,
        out: &mut Vec<HubFrontMsg>,
    ) {
        if self.pending.len() >= MAX_LINK_READS {
            ItemCounters::hit(&front.counters.link_busy);
            out.push(HubFrontMsg::ItemsFailed {
                req,
                why: ReadError::Busy,
            });
            return;
        }
        if !self
            .ask(front, (&session, agent, at), false, Origin::Req(req))
            .await
        {
            out.push(HubFrontMsg::ItemsFailed {
                req,
                why: ReadError::Unavailable,
            });
        }
    }

    /// A new watch of `session` from byte `from`, or the old one again from
    /// there.
    async fn watch(
        &mut self,
        front: &Front,
        session: String,
        from: u64,
        out: &mut Vec<HubFrontMsg>,
    ) {
        if !self.watches.contains_key(&session) && self.watches.len() >= MAX_WATCHES {
            ItemCounters::hit(&front.counters.watch_refused);
            out.push(HubFrontMsg::WatchEnded {
                session,
                why: ReadError::TooMany,
            });
            return;
        }
        // Counted before the first catch-up: the actor that wakes on it
        // reads the session as watched. The guard of a replaced watch goes
        // after this one is counted.
        let epoch = self.next_epoch();
        let watch = Watch::new(from, epoch, front.watches.watch(&session));
        self.watches.insert(session.clone(), watch);
        self.catch_up(front, &session, out).await;
    }

    /// Reads `session`'s watch on from its cursor when it has a gap, no
    /// read in flight and the link has room; else later.
    async fn catch_up(&mut self, front: &Front, session: &str, out: &mut Vec<HubFrontMsg>) {
        let room = self.pending.len() < MAX_LINK_READS;
        let Some(watch) = self.watches.get_mut(session) else {
            return;
        };
        if watch.reading || !watch.gap || !room {
            return;
        }
        watch.gap = false;
        watch.reading = true;
        let at = transcript::PageAt::From { from: watch.cursor };
        let origin = Origin::Watch(session.to_owned(), watch.epoch);
        if !self.ask(front, (session, None, at), true, origin).await {
            self.watches.remove(session);
            out.push(HubFrontMsg::WatchEnded {
                session: session.to_owned(),
                why: ReadError::Unavailable,
            });
        }
    }

    /// Every watch with a gap that can read now does.
    async fn catch_up_all(&mut self, front: &Front, out: &mut Vec<HubFrontMsg>) {
        let waiting: Vec<String> = self
            .watches
            .iter()
            .filter(|(_, watch)| watch.gap && !watch.reading)
            .map(|(session, _)| session.clone())
            .collect();
        for session in waiting {
            self.catch_up(front, &session, out).await;
        }
    }

    async fn deliver(
        &mut self,
        front: &Front,
        session: &str,
        applied: Applied,
        out: &mut Vec<HubFrontMsg>,
    ) {
        match applied {
            Applied::Skip => {}
            Applied::Forward(page) => out.push(HubFrontMsg::Live {
                session: session.to_owned(),
                page,
            }),
            Applied::Reset(page) => {
                // A catch-up asked before the reset brings the old log.
                let epoch = self.next_epoch();
                if let Some(watch) = self.watches.get_mut(session) {
                    watch.epoch = epoch;
                    watch.reading = false;
                }
                out.push(HubFrontMsg::Live {
                    session: session.to_owned(),
                    page,
                });
                self.catch_up(front, session, out).await;
            }
            Applied::Gap => self.catch_up(front, session, out).await,
        }
    }

    /// A pulse page of a watched session. A watch whose first catch-up is
    /// not back yet takes none: that read tells whether the link may see
    /// the session; it reads again after it instead.
    async fn on_live(&mut self, front: &Front, page: &LivePage, out: &mut Vec<HubFrontMsg>) {
        let Some(watch) = self.watches.get_mut(&page.session) else {
            return;
        };
        if !watch.confirmed {
            watch.gap = true;
            return;
        }
        let applied = items::apply(watch, &page.page);
        self.deliver(front, &page.session, applied, out).await;
    }

    /// Live pages were missed: every watch reads from its cursor.
    async fn on_lagged(&mut self, front: &Front, out: &mut Vec<HubFrontMsg>) {
        if self.watches.is_empty() {
            return;
        }
        ItemCounters::hit(&front.counters.lagged);
        for watch in self.watches.values_mut() {
            watch.gap = true;
        }
        self.catch_up_all(front, out).await;
    }

    async fn on_answer(
        &mut self,
        front: &Front,
        origin: Origin,
        reply: Result<ItemsReply, RecvError>,
        out: &mut Vec<HubFrontMsg>,
    ) {
        match origin {
            Origin::Req(req) => out.push(match reply {
                Ok(ItemsReply::Page(page)) => HubFrontMsg::Items {
                    req,
                    page: (*page).clone(),
                },
                Ok(ItemsReply::Failed(why)) => HubFrontMsg::ItemsFailed { req, why },
                Err(_) => HubFrontMsg::ItemsFailed {
                    req,
                    why: ReadError::Unavailable,
                },
            }),
            Origin::Watch(session, epoch) => {
                // An answer of a replaced watch or from before a reset.
                if let Some(watch) = self
                    .watches
                    .get_mut(&session)
                    .filter(|watch| watch.epoch == epoch)
                {
                    watch.reading = false;
                    match reply {
                        Ok(ItemsReply::Page(page)) => {
                            watch.confirmed = true;
                            let applied = items::apply(watch, &page);
                            if page.more {
                                watch.gap = true;
                            }
                            self.deliver(front, &session, applied, out).await;
                            self.catch_up(front, &session, out).await;
                        }
                        Ok(ItemsReply::Failed(why)) => {
                            self.watches.remove(&session);
                            out.push(HubFrontMsg::WatchEnded { session, why });
                        }
                        Err(_) => {
                            self.watches.remove(&session);
                            out.push(HubFrontMsg::WatchEnded {
                                session,
                                why: ReadError::Unavailable,
                            });
                        }
                    }
                }
            }
        }
        self.catch_up_all(front, out).await;
    }
}

/// The action side of one link (TASK-107): asks to the slots actor in
/// flight, each completing into an `action_ack` of its op.
#[derive(Default)]
struct Actions {
    pending: JoinSet<(u64, Result<ActionOutcome, RecvError>)>,
}

impl Actions {
    /// Hands an action to the slots actor; its ack completes from the
    /// pending set, or at once when the hub does not take the ask. A record
    /// revoked meanwhile acts never (the revoke watch ends the link).
    async fn act(
        &mut self,
        front: &Front,
        who: &Who,
        op: u64,
        action: Action,
        out: &mut Vec<HubFrontMsg>,
    ) {
        let Who::Frontend { id, owner } = who else {
            return;
        };
        if !front.devices.is_active(who) {
            out.push(HubFrontMsg::ActionAck {
                op,
                outcome: ActionOutcome::Unknown,
            });
            return;
        }
        // The sender's name rides the action in a team hub only, like
        // `from_name` of a topic message (TASK-036).
        let by = front
            .allowlist
            .is_team()
            .then(|| display_name(front, id, *owner));
        let (reply, rx) = oneshot::channel();
        let ask = ActionAsk {
            frontend: id.clone(),
            by,
            op,
            action,
            reply,
        };
        let sent = matches!(
            tokio::time::timeout(WRITE_TIMEOUT, front.actions.send(ask)).await,
            Ok(Ok(()))
        );
        if sent {
            self.pending.spawn(async move { (op, rx.await) });
        } else {
            out.push(HubFrontMsg::ActionAck {
                op,
                outcome: ActionOutcome::Unknown,
            });
        }
    }
}

/// Every enrolled record, as the owner's devices tab shows them (TASK-101
/// Q8); no owner ids.
fn device_views(devices: &Devices) -> Vec<DeviceView> {
    let unix = |at: SystemTime| at.duration_since(UNIX_EPOCH).ok().map(|d| d.as_secs());
    devices
        .list()
        .0
        .into_iter()
        .map(|listed| DeviceView {
            role: match listed.role {
                wire::Role::Agent => proto::Role::Agent,
                wire::Role::Frontend => proto::Role::Frontend,
            },
            joined: unix(listed.joined).unwrap_or(0),
            seen: listed.seen.and_then(unix),
            id: listed.id,
            name: listed.name,
        })
        .collect()
}

/// The owner's Telegram display name, else the name the frontend's code was
/// issued with, else [`NO_NAME`]. Never the Telegram id.
fn display_name(front: &Front, id: &str, owner: PrivateChat) -> String {
    front
        .names
        .get(owner)
        .or_else(|| front.devices.owner_name(id))
        .unwrap_or_else(|| NO_NAME.to_owned())
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::time::Duration;

    use tokio::time::Instant;

    use tokio::io::{AsyncBufReadExt, BufReader as TokioBufReader, DuplexStream, Lines};
    use tokio::sync::broadcast;

    use super::*;
    use crate::fleet::{Event, Resync, SlotPhase, SlotView};
    use crate::hub::fleet::{Bus, Envelope};
    use crate::hub::testdir::TempDir;

    const WAIT: Duration = Duration::from_secs(10);

    async fn next(lines: &mut Lines<TokioBufReader<DuplexStream>>) -> HubFrontMsg {
        let line = tokio::time::timeout(WAIT, lines.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        proto::decode_hub(line.as_bytes()).unwrap()
    }

    fn anna() -> PrivateChat {
        PrivateChat::of_user(7_319_402_518)
    }

    /// A [`Front`] over `devices` whose fleet asks are answered from `bus`.
    fn front(devices: &Devices, bus: Bus) -> Front {
        let (fleet, mut asks) = mpsc::channel::<FleetAsk>(4);
        tokio::spawn(async move {
            while let Some(ask) = asks.recv().await {
                let _ = ask.reply.send(bus.attach(ask.since));
            }
        });
        Front {
            fleet,
            devices: devices.clone(),
            allowlist: [anna().expose()].into_iter().collect(),
            names: Names::default(),
            links: Arc::default(),
            cap: Arc::new(Semaphore::new(MAX_FRONT_LINKS)),
            heartbeat: Heartbeat::default(),
            items: mpsc::channel(1).0,
            actions: mpsc::channel(1).0,
            watches: Watches::default(),
            live: broadcast::channel(1).0,
            counters: ItemCounters::default(),
        }
    }

    fn slot(n: u32) -> SlotView {
        SlotView {
            slot: n,
            host: "box".into(),
            folder: "/w".into(),
            ordinal: 1,
            current_session: None,
            state: SlotPhase::Dead,
        }
    }

    /// A slow frontend misses events: it gets `resync{lagged}` and a new
    /// snapshot, not a hole in `seq`.
    #[tokio::test]
    async fn a_slow_frontend_gets_resync_lagged() {
        let dir = TempDir::new("front-lagged");
        let devices = Devices::open(dir.path(), None).unwrap();
        let front = front(&devices, Bus::new(16, Instant::now()));
        let (tx, rx) = broadcast::channel(2);
        for seq in 1..=5 {
            tx.send(Arc::new(Envelope {
                seq,
                slot: Some(1),
                event: Event::SlotUpsert(slot(1)),
            }))
            .unwrap();
        }
        let feed = Feed::from_parts(Viewer::Owner, rx, 0);
        let (client, hub) = tokio::io::duplex(1 << 16);
        let mut link = Link {
            conn: 1,
            out: Out::Tcp(Box::new(hub)),
            liveness: Liveness::new(Some(Heartbeat::default())),
        };
        let (_up_tx, mut up) = mpsc::channel(4);
        let who = Who::Frontend {
            id: "0a1b2c3d".into(),
            owner: anna(),
        };
        let mut changes = devices.subscribe();
        let relay = tokio::spawn(async move {
            let live = front.live.subscribe();
            relay(&who, feed, live, &mut up, &mut link, &front, &mut changes).await;
        });
        let mut lines = TokioBufReader::new(client).lines();
        assert_eq!(
            next(&mut lines).await,
            HubFrontMsg::Resync {
                reason: Resync::Lagged
            }
        );
        assert!(matches!(
            next(&mut lines).await,
            HubFrontMsg::Snapshot { .. }
        ));
        relay.abort();
        drop(tx);
    }

    /// The link counts itself before its fleet ask: the actor that wakes on
    /// the ask must already see a frontend (its pulse starts on that wake).
    #[tokio::test]
    async fn the_link_counts_before_it_asks_for_the_feed() {
        let dir = TempDir::new("front-count");
        let devices = Devices::open(dir.path(), None).unwrap();
        let code = devices.mint_frontend_code(anna(), "Анна").unwrap();
        let joined = devices
            .join_as(&code, "desk", wire::Role::Frontend)
            .unwrap();
        let links = Arc::<AtomicUsize>::default();
        let (fleet, mut asks) = mpsc::channel::<FleetAsk>(4);
        let (seen_tx, seen) = oneshot::channel();
        let (bus, counted) = (Bus::new(4, Instant::now()), links.clone());
        tokio::spawn(async move {
            let ask = asks.recv().await.unwrap();
            let _ = seen_tx.send(counted.load(Ordering::Relaxed));
            let _ = ask.reply.send(bus.attach(ask.since));
            while asks.recv().await.is_some() {}
        });
        let front = Front {
            fleet,
            devices: devices.clone(),
            allowlist: [anna().expose()].into_iter().collect(),
            names: Names::default(),
            links: links.clone(),
            cap: Arc::new(Semaphore::new(MAX_FRONT_LINKS)),
            heartbeat: Heartbeat::default(),
            items: mpsc::channel(1).0,
            actions: mpsc::channel(1).0,
            watches: Watches::default(),
            live: broadcast::channel(1).0,
            counters: ItemCounters::default(),
        };
        let (up_tx, up) = mpsc::channel(4);
        let attach = FrontMsg::AttachFrontend {
            since: None,
            caps: Vec::new(),
            client: Default::default(),
        };
        up_tx.send(Up::Frame(proto::encode(&attach))).await.unwrap();
        let (client, hub) = tokio::io::duplex(1 << 16);
        let who = Who::Frontend {
            id: joined.id,
            owner: anna(),
        };
        let peer = SocketAddr::from(([127, 0, 0, 1], 1));
        let deadline = Instant::now() + WAIT;
        let link = tokio::spawn(run_link(
            1,
            peer,
            who,
            deadline,
            up,
            Out::Tcp(Box::new(hub)),
            front,
        ));
        let counted = tokio::time::timeout(WAIT, seen).await.unwrap().unwrap();
        assert_eq!(counted, 1, "links when the actor got the ask");
        let mut lines = TokioBufReader::new(client).lines();
        assert!(matches!(
            next(&mut lines).await,
            HubFrontMsg::Attached { .. }
        ));
        assert!(matches!(
            next(&mut lines).await,
            HubFrontMsg::Snapshot { .. }
        ));
        drop(up_tx);
        tokio::time::timeout(WAIT, link).await.unwrap().unwrap();
        assert_eq!(
            links.load(Ordering::Relaxed),
            0,
            "the link uncounted itself"
        );
    }

    /// The largest fleet the code's limits allow: every session a slot's
    /// current one with [`MAX_RUNNING`] calls and a subagent, and a full
    /// prompt book of fields at [`MAX_PERMISSION_FIELD`]. Lines and folders
    /// have no cap of their own; 256 and 64 characters stand for them.
    fn worst_snapshot() -> Snapshot {
        use crate::channel::MAX_PERMISSION_FIELD;
        use crate::fleet::{Body, Child, ChildKind, InteractionKey, InteractionState};
        use crate::fleet::{InteractionView, SessionKind, SessionView, ToolRun};
        use crate::hub::permissions::MAX_PROMPTS;
        use crate::hub::registry::{MAX_SESSIONS, MAX_TITLE};
        use crate::hub::status::MAX_RUNNING;

        let field = "x".repeat(MAX_PERMISSION_FIELD);
        let sessions = (0..MAX_SESSIONS as u32).map(|n| SessionView {
            id: format!("{n:08x}-0000-4000-8000-000000000000"),
            slot: n,
            host: "h".repeat(32),
            kind: SessionKind::TopLevel,
            title: Some("t".repeat(MAX_TITLE)),
            ended: false,
            channel: true,
            waiting: true,
            turn: true,
            interrupt_sent: false,
            running: (0..MAX_RUNNING)
                .map(|call| ToolRun {
                    id: format!("toolu_{call:020}"),
                    line: "l".repeat(256),
                })
                .collect(),
            compacting: None,
            metrics: None,
            children: vec![Child {
                id: format!("a{n:016x}"),
                kind: ChildKind::Subagent,
                label: "c".repeat(64),
                running: true,
            }],
        });
        let sessions: Vec<_> = sessions.collect();
        let slots = sessions
            .iter()
            .map(|session| SlotView {
                slot: session.slot,
                host: session.host.clone(),
                folder: "f".repeat(64),
                ordinal: 1,
                current_session: Some(session.id.clone()),
                state: SlotPhase::Waiting,
            })
            .collect();
        let interactions = (0..MAX_PROMPTS)
            .map(|n| InteractionView {
                key: InteractionKey(format!("p{n}.1")),
                session: sessions[n % sessions.len()].id.clone(),
                slot: sessions[n % sessions.len()].slot,
                body: Body::Permission {
                    tool: field.clone(),
                    description: field.clone(),
                    input_preview: field.clone(),
                    hook: false,
                },
                state: InteractionState::Open,
            })
            .collect();
        Snapshot {
            cursor: Cursor { epoch: 1, seq: 1 },
            slots,
            sessions,
            interactions,
        }
    }

    /// TASK-101 Q4/Q10 (T9): prints the size of the worst snapshot; one over
    /// [`MAX_DOWN`] is refused whole with `bye{too_large}`, never cut or hung.
    #[tokio::test]
    async fn the_worst_snapshot_is_measured_and_never_sent_over_the_limit() {
        let snapshot = worst_snapshot();
        let bytes = proto::encode(&HubFrontMsg::Snapshot {
            snapshot: snapshot.clone(),
            devices: Vec::new(),
        })
        .len();
        println!("worst-case fleet snapshot: {bytes} bytes (MAX_DOWN {MAX_DOWN})");
        assert!(
            bytes > 3 * crate::channel::MAX_PERMISSION_FIELD * crate::hub::permissions::MAX_PROMPTS
        );
        let dir = TempDir::new("front-worst");
        let devices = Devices::open(dir.path(), None).unwrap();
        let (client, hub) = tokio::io::duplex(1 << 16);
        let mut link = Link {
            conn: 1,
            out: Out::Tcp(Box::new(hub)),
            liveness: Liveness::new(Some(Heartbeat::default())),
        };
        let sent = tokio::spawn(async move { link.snapshot(snapshot, &devices).await });
        let mut lines = TokioBufReader::new(client).lines();
        let first = next(&mut lines).await;
        if bytes > MAX_DOWN {
            assert_eq!(
                first,
                HubFrontMsg::Bye {
                    reason: Bye::TooLarge
                }
            );
            assert!(!tokio::time::timeout(WAIT, sent).await.unwrap().unwrap());
        } else {
            assert!(matches!(first, HubFrontMsg::Snapshot { .. }));
            assert!(tokio::time::timeout(WAIT, sent).await.unwrap().unwrap());
        }
    }

    #[tokio::test]
    async fn display_name_falls_back_to_the_code_then_no_name() {
        let dir = TempDir::new("front-names");
        let devices = Devices::open(dir.path(), None).unwrap();
        let front = front(&devices, Bus::new(4, Instant::now()));
        let code = devices.mint_frontend_code(anna(), "Анна").unwrap();
        let joined = devices
            .join_as(&code, "desk", wire::Role::Frontend)
            .unwrap();
        assert_eq!(display_name(&front, &joined.id, anna()), "Анна");
        assert_eq!(display_name(&front, "ffffffff", anna()), NO_NAME);
        front.names.note(anna(), Some("Anna K"));
        front.names.note(anna(), Some("  "));
        front.names.note(anna(), None);
        assert_eq!(display_name(&front, &joined.id, anna()), "Anna K");
        assert_eq!(format!("{:?}", front.names), "Names(1)");
        let views = device_views(&devices);
        assert_eq!(views.len(), 1);
        assert_eq!(views[0].role, proto::Role::Frontend);
        assert!(views[0].joined > 0);
    }

    // TASK-102: transcript reads and watches of one link.

    use crate::hub::items::LIVE_PAGES;
    use transcript::{Item, ItemBody, ItemPage, PageAt};

    const S: &str = "0a16e2e0-0000-4000-8000-000000000101";

    /// A relay whose item asks come out on `asks` and whose live pages go in
    /// on `live`; frames in on `up`, out on `lines`.
    struct ItemsRig {
        asks: mpsc::Receiver<ItemsAsk>,
        live: broadcast::Sender<Arc<LivePage>>,
        up: mpsc::Sender<Up>,
        lines: Lines<TokioBufReader<DuplexStream>>,
        counters: ItemCounters,
        watches: Watches,
        _events: broadcast::Sender<Arc<Envelope>>,
        _dir: TempDir,
    }

    fn items_rig(name: &str, live_pages: usize) -> ItemsRig {
        let dir = TempDir::new(name);
        let devices = Devices::open(dir.path(), None).unwrap();
        let mut front = front(&devices, Bus::new(4, Instant::now()));
        let (items, asks) = mpsc::channel(64);
        let (live, _) = broadcast::channel(live_pages);
        front.items = items;
        front.live = live.clone();
        let (counters, watches) = (front.counters.clone(), front.watches.clone());
        let (events, rx) = broadcast::channel(4);
        let feed = Feed::from_parts(Viewer::Owner, rx, 0);
        let (client, hub) = tokio::io::duplex(1 << 20);
        let mut link = Link {
            conn: 1,
            out: Out::Tcp(Box::new(hub)),
            liveness: Liveness::new(Some(Heartbeat::default())),
        };
        let (up, mut up_rx) = mpsc::channel(16);
        let who = Who::Frontend {
            id: "0a1b2c3d".into(),
            owner: anna(),
        };
        let mut changes = devices.subscribe();
        let pages = live.subscribe();
        tokio::spawn(async move {
            relay(
                &who,
                feed,
                pages,
                &mut up_rx,
                &mut link,
                &front,
                &mut changes,
            )
            .await;
        });
        ItemsRig {
            asks,
            live,
            up,
            lines: TokioBufReader::new(client).lines(),
            counters,
            watches,
            _events: events,
            _dir: dir,
        }
    }

    impl ItemsRig {
        async fn send(&self, msg: FrontMsg) {
            self.up.send(Up::Frame(proto::encode(&msg))).await.unwrap();
        }

        async fn watch(&self, session: &str, from: u64) {
            self.send(FrontMsg::Watch {
                session: session.into(),
                from,
            })
            .await;
        }

        async fn ask(&mut self) -> ItemsAsk {
            tokio::time::timeout(WAIT, self.asks.recv())
                .await
                .unwrap()
                .unwrap()
        }

        async fn frame(&mut self) -> HubFrontMsg {
            next(&mut self.lines).await
        }

        /// No frame came before the answer to a `ping`.
        async fn quiet(&mut self) {
            self.send(FrontMsg::Ping).await;
            assert_eq!(self.frame().await, HubFrontMsg::Pong);
        }

        fn publish(&self, page: ItemPage) {
            let _ = self.live.send(Arc::new(LivePage {
                session: S.into(),
                page,
            }));
        }
    }

    fn text(offset: u64) -> Item {
        Item {
            offset,
            index: 0,
            at: None,
            body: ItemBody::AgentText {
                text: format!("at {offset}"),
                answer: None,
            },
        }
    }

    fn page(from: u64, to: u64, offsets: &[u64]) -> ItemPage {
        ItemPage {
            from,
            to,
            items: offsets.iter().copied().map(text).collect(),
            ..ItemPage::default()
        }
    }

    fn answer(ask: ItemsAsk, page: ItemPage) {
        let _ = ask.reply.send(ItemsReply::Page(Arc::new(page)));
    }

    fn catch_up_from(ask: &ItemsAsk) -> u64 {
        assert!(ask.watch && ask.agent.is_none());
        match ask.at {
            PageAt::From { from } => from,
            other => panic!("a read forward, not {other:?}"),
        }
    }

    fn live_of(frame: HubFrontMsg) -> ItemPage {
        match frame {
            HubFrontMsg::Live { session, page } if session == S => page,
            other => panic!("a live page, not {other:?}"),
        }
    }

    fn offsets(page: &ItemPage) -> Vec<u64> {
        page.items.iter().map(|item| item.offset).collect()
    }

    /// A watch from 0 whose first catch-up brought 0..100.
    async fn watching(rig: &mut ItemsRig) {
        rig.watch(S, 0).await;
        let ask = rig.ask().await;
        assert_eq!(catch_up_from(&ask), 0);
        answer(ask, page(0, 100, &[0, 50]));
        let first = live_of(rig.frame().await);
        assert_eq!(
            (first.from, first.to, offsets(&first)),
            (0, 100, vec![0, 50])
        );
    }

    #[tokio::test]
    async fn a_lagging_link_catches_up() {
        let mut rig = items_rig("front-items-lag", 2);
        watching(&mut rig).await;
        // Five pages before the relay runs: three are lost to it.
        for n in 1..=5 {
            rig.publish(page(n * 100, n * 100 + 100, &[n * 100]));
        }
        let ask = rig.ask().await;
        assert_eq!(catch_up_from(&ask), 100, "from the window's own cursor");
        answer(ask, page(100, 600, &[100, 200, 300, 400, 500]));
        let caught = live_of(rig.frame().await);
        assert_eq!((caught.from, caught.to), (100, 600));
        assert_eq!(offsets(&caught), [100, 200, 300, 400, 500]);
        rig.quiet().await;
        assert_eq!(rig.counters.view()[4], 1, "lagged once");
        // Live again, contiguous.
        rig.publish(page(600, 700, &[600]));
        let next = live_of(rig.frame().await);
        assert_eq!((next.from, next.to), (600, 700));
        assert_eq!(LIVE_PAGES, 16);
    }

    #[tokio::test]
    async fn a_replaced_watch_ignores_the_old_catch_up() {
        let mut rig = items_rig("front-items-replaced", 16);
        rig.watch(S, 0).await;
        let old = rig.ask().await;
        rig.watch(S, 300).await;
        let new = rig.ask().await;
        assert_eq!(catch_up_from(&new), 300);
        answer(old, page(0, 500, &[0, 100, 200, 300, 400]));
        rig.quiet().await;
        answer(new, page(300, 400, &[300]));
        let first = live_of(rig.frame().await);
        assert_eq!(
            (first.from, first.to, offsets(&first)),
            (300, 400, vec![300])
        );
        assert!(
            rig.watches.is_watched(S),
            "the old guard went, the new one stays"
        );
    }

    /// C2: a catch-up asked before a reset brings the old log; it is dropped.
    #[tokio::test]
    async fn a_reset_ignores_the_catch_up_before_it() {
        let mut rig = items_rig("front-items-reset", 16);
        watching(&mut rig).await;
        rig.publish(page(200, 300, &[200]));
        let before = rig.ask().await;
        assert_eq!(catch_up_from(&before), 100);
        rig.publish(ItemPage {
            reset: true,
            ..ItemPage::default()
        });
        let reset = live_of(rig.frame().await);
        assert!(reset.reset && reset.items.is_empty());
        let again = rig.ask().await;
        assert_eq!(catch_up_from(&again), 0, "the next catch-up is from 0");
        answer(before, page(100, 300, &[100, 200]));
        rig.quiet().await;
        answer(again, page(0, 50, &[0]));
        let fresh = live_of(rig.frame().await);
        assert_eq!((fresh.from, fresh.to, offsets(&fresh)), (0, 50, vec![0]));
    }

    /// C6: live pages wait for the first catch-up, which may refuse.
    #[tokio::test]
    async fn live_pages_wait_for_the_first_catch_up() {
        let mut rig = items_rig("front-items-confirm", 16);
        rig.watch(S, 0).await;
        let ask = rig.ask().await;
        rig.publish(page(0, 100, &[0]));
        rig.quiet().await;
        let _ = ask.reply.send(ItemsReply::Failed(ReadError::Unknown));
        assert_eq!(
            rig.frame().await,
            HubFrontMsg::WatchEnded {
                session: S.into(),
                why: ReadError::Unknown
            }
        );
        rig.quiet().await;
        assert!(!rig.watches.is_watched(S));

        // A page that came meanwhile is read after the first catch-up.
        rig.watch(S, 0).await;
        let ask = rig.ask().await;
        rig.publish(page(100, 200, &[100]));
        rig.quiet().await;
        answer(ask, page(0, 100, &[0]));
        assert_eq!(live_of(rig.frame().await).to, 100);
        let again = rig.ask().await;
        assert_eq!(catch_up_from(&again), 100);
    }

    #[tokio::test]
    async fn the_17th_watch_is_too_many_and_the_5th_read_is_busy() {
        let mut rig = items_rig("front-items-limits", 16);
        let session = |n: u64| format!("{n:08x}-0000-4000-8000-000000000000");
        for n in 0..MAX_WATCHES as u64 {
            rig.watch(&session(n), 0).await;
        }
        rig.watch(&session(99), 0).await;
        assert_eq!(
            rig.frame().await,
            HubFrontMsg::WatchEnded {
                session: session(99),
                why: ReadError::TooMany
            }
        );
        // The same session again is no new watch.
        rig.watch(&session(0), 10).await;
        rig.quiet().await;
        assert_eq!(rig.counters.view()[1], 1);

        // Four catch-ups are out: a read now is busy.
        let mut asks = Vec::new();
        for _ in 0..MAX_LINK_READS {
            asks.push(rig.ask().await);
        }
        rig.send(FrontMsg::ReadItems {
            req: 7,
            session: S.into(),
            agent: None,
            at: PageAt::Before { to: None },
        })
        .await;
        assert_eq!(
            rig.frame().await,
            HubFrontMsg::ItemsFailed {
                req: 7,
                why: ReadError::Busy
            }
        );
        assert_eq!(rig.counters.view()[0], 1);
        // Ids the agent would refuse never leave the link.
        for (session, agent) in [("../x", None), (S, Some("../y"))] {
            rig.send(FrontMsg::ReadItems {
                req: 8,
                session: session.into(),
                agent: agent.map(str::to_owned),
                at: PageAt::From { from: 0 },
            })
            .await;
            assert_eq!(
                rig.frame().await,
                HubFrontMsg::Error {
                    code: ErrorCode::Malformed,
                    about: None
                }
            );
        }
    }

    #[tokio::test]
    async fn a_read_goes_out_with_its_req() {
        let mut rig = items_rig("front-items-read", 16);
        rig.send(FrontMsg::ReadItems {
            req: 9,
            session: S.into(),
            agent: Some("a0000000000000002".into()),
            at: PageAt::From { from: 0 },
        })
        .await;
        let read = rig.ask().await;
        assert!(!read.watch);
        assert_eq!(read.agent.as_deref(), Some("a0000000000000002"));
        answer(read, page(0, 10, &[0]));
        let HubFrontMsg::Items { req: 9, page } = rig.frame().await else {
            panic!("items");
        };
        assert_eq!(offsets(&page), [0]);
        rig.send(FrontMsg::ReadItems {
            req: 10,
            session: S.into(),
            agent: None,
            at: PageAt::Before { to: None },
        })
        .await;
        let read = rig.ask().await;
        let _ = read.reply.send(ItemsReply::Failed(ReadError::NoAnswer));
        assert_eq!(
            rig.frame().await,
            HubFrontMsg::ItemsFailed {
                req: 10,
                why: ReadError::NoAnswer
            }
        );
        // The actor dropped the ask: unavailable.
        rig.send(FrontMsg::ReadItems {
            req: 11,
            session: S.into(),
            agent: None,
            at: PageAt::From { from: 0 },
        })
        .await;
        drop(rig.ask().await);
        assert_eq!(
            rig.frame().await,
            HubFrontMsg::ItemsFailed {
                req: 11,
                why: ReadError::Unavailable
            }
        );
    }

    // TASK-107: actions of one link.

    use cctg_front::fleet::{Behavior, InteractionKey};

    /// A relay whose action asks come out on `actions`; frames in on `up`,
    /// out on `lines`. The link's record is enrolled (and revocable).
    struct ActionsRig {
        actions: mpsc::Receiver<ActionAsk>,
        up: mpsc::Sender<Up>,
        lines: Lines<TokioBufReader<DuplexStream>>,
        devices: Devices,
        id: String,
        names: Names,
        _events: broadcast::Sender<Arc<Envelope>>,
        _dir: TempDir,
    }

    fn actions_rig(name: &str, team: bool) -> ActionsRig {
        let dir = TempDir::new(name);
        let devices = Devices::open(dir.path(), None).unwrap();
        let code = devices.mint_frontend_code(anna(), "Анна").unwrap();
        let joined = devices
            .join_as(&code, "desk", wire::Role::Frontend)
            .unwrap();
        let mut front = front(&devices, Bus::new(4, Instant::now()));
        if team {
            front.allowlist = [anna().expose(), 7_319_402_519].into_iter().collect();
        }
        let (actions, rx) = mpsc::channel(8);
        front.actions = actions;
        let names = front.names.clone();
        let (events, rx_events) = broadcast::channel(4);
        let feed = Feed::from_parts(Viewer::Owner, rx_events, 0);
        let (client, hub) = tokio::io::duplex(1 << 20);
        let mut link = Link {
            conn: 1,
            out: Out::Tcp(Box::new(hub)),
            liveness: Liveness::new(Some(Heartbeat::default())),
        };
        let (up, mut up_rx) = mpsc::channel(16);
        let who = Who::Frontend {
            id: joined.id.clone(),
            owner: anna(),
        };
        let mut changes = devices.subscribe();
        let pages = front.live.subscribe();
        tokio::spawn(async move {
            relay(
                &who,
                feed,
                pages,
                &mut up_rx,
                &mut link,
                &front,
                &mut changes,
            )
            .await;
        });
        ActionsRig {
            actions: rx,
            up,
            lines: TokioBufReader::new(client).lines(),
            devices,
            id: joined.id,
            names,
            _events: events,
            _dir: dir,
        }
    }

    impl ActionsRig {
        async fn send(&self, msg: FrontMsg) {
            self.up.send(Up::Frame(proto::encode(&msg))).await.unwrap();
        }

        async fn frame(&mut self) -> HubFrontMsg {
            next(&mut self.lines).await
        }

        async fn ask(&mut self) -> ActionAsk {
            tokio::time::timeout(WAIT, self.actions.recv())
                .await
                .unwrap()
                .unwrap()
        }
    }

    fn submit(op: u64) -> FrontMsg {
        FrontMsg::Submit {
            op,
            session: S.into(),
            text: "hi".into(),
        }
    }

    #[tokio::test]
    async fn an_action_is_forwarded_and_acked() {
        let mut rig = actions_rig("front-actions", false);
        rig.send(submit(7)).await;
        let ask = rig.ask().await;
        assert_eq!(ask.frontend, rig.id);
        assert_eq!(ask.by, None, "no name outside a team");
        assert_eq!(ask.op, 7);
        let Action::Submit { session, text } = ask.action else {
            panic!("a submit");
        };
        assert_eq!((session.as_str(), text.as_str()), (S, "hi"));
        let _ = ask.reply.send(ActionOutcome::Accepted);
        assert_eq!(
            rig.frame().await,
            HubFrontMsg::ActionAck {
                op: 7,
                outcome: ActionOutcome::Accepted
            }
        );
    }

    #[tokio::test]
    async fn a_team_action_carries_the_display_name() {
        let mut rig = actions_rig("front-actions-team", true);
        rig.names.note(anna(), Some("Anna K"));
        rig.send(submit(1)).await;
        let ask = rig.ask().await;
        assert_eq!(ask.by.as_deref(), Some("Anna K"));
    }

    #[tokio::test]
    async fn a_malformed_action_is_an_error_and_never_forwarded() {
        let mut rig = actions_rig("front-actions-bad", false);
        for msg in [
            FrontMsg::Submit {
                op: 1,
                session: "../x".into(),
                text: "hi".into(),
            },
            FrontMsg::Submit {
                op: 2,
                session: S.into(),
                text: "x".repeat(MAX_SUBMIT_TEXT + 1),
            },
            FrontMsg::Decide {
                op: 3,
                key: InteractionKey("nope".into()),
                behavior: Behavior::Allow,
            },
            FrontMsg::Answer {
                op: 4,
                key: InteractionKey("p1".into()),
                reply: proto::QuestionReply::Terminal,
            },
        ] {
            rig.send(msg).await;
            assert_eq!(
                rig.frame().await,
                HubFrontMsg::Error {
                    code: ErrorCode::Malformed,
                    about: None
                }
            );
        }
        assert!(rig.actions.try_recv().is_err(), "nothing forwarded");
    }

    #[tokio::test]
    async fn an_untaken_action_is_unknown() {
        let mut rig = actions_rig("front-actions-closed", false);
        // The actor is gone: the ask channel is closed.
        drop(std::mem::replace(&mut rig.actions, mpsc::channel(1).1));
        rig.send(submit(9)).await;
        assert_eq!(
            rig.frame().await,
            HubFrontMsg::ActionAck {
                op: 9,
                outcome: ActionOutcome::Unknown
            }
        );
    }

    #[tokio::test]
    async fn a_revoked_record_acts_never() {
        let mut rig = actions_rig("front-actions-revoked", false);
        assert!(rig.devices.revoke(&rig.id).is_some());
        rig.send(submit(3)).await;
        // The link answers `unknown` or is closed by the revoke watch; the
        // action never reaches the actor.
        match rig.frame().await {
            HubFrontMsg::ActionAck {
                op: 3,
                outcome: ActionOutcome::Unknown,
            }
            | HubFrontMsg::Bye {
                reason: Bye::Revoked,
            } => {}
            other => panic!("an ack or a bye, not {other:?}"),
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        assert!(rig.actions.try_recv().is_err(), "nothing forwarded");
    }
}
